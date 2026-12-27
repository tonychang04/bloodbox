//! The HTTP API.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::rejection::{BytesRejection, PathRejection, QueryRejection};
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bloodbox_agent::protocol::{FileEntry, MAX_FILE_BYTES};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

use crate::orchestrator::Orchestrator;
use crate::sandboxes::{CommandResult, Error, NewCommand, NewSandbox, Sandboxes, ServerInfo};
use crate::store::Sandbox;

const MIN_KEY_LEN: usize = 32;
const MAX_JSON_BYTES: usize = 256 * 1024;

/// The admin key. It has no `Debug` or `Display`, so it can't end up in a log by accident.
#[derive(Clone)]
pub struct ApiKey(Arc<str>);

impl ApiKey {
    /// Returns `None` if the key is too short or can't be sent in a Bearer header.
    #[must_use]
    pub fn new(key: &str) -> Option<Self> {
        let usable = key.len() >= MIN_KEY_LEN && key.bytes().all(|byte| byte.is_ascii_graphic());
        usable.then(|| Self(key.into()))
    }

    #[must_use]
    pub fn matches(&self, given: &str) -> bool {
        self.0.as_bytes().ct_eq(given.as_bytes()).into()
    }
}

type Service<O> = State<Sandboxes<O>>;
type Id = Result<Path<String>, PathRejection>;
type FilePath = Result<Query<PathQuery>, QueryRejection>;
type Body = Result<Bytes, BytesRejection>;

/// Builds the API. Only `/healthz` works without the key.
pub fn router<O: Orchestrator>(sandboxes: Sandboxes<O>, key: ApiKey) -> Router {
    let files = get(read_file::<O>)
        .put(write_file::<O>)
        .layer(DefaultBodyLimit::max(MAX_FILE_BYTES));
    Router::new()
        .route("/v1/server", get(info::<O>))
        .route("/v1/sandboxes", get(list::<O>).post(create::<O>))
        .route("/v1/sandboxes/{id}", get(show::<O>).delete(delete::<O>))
        .route("/v1/sandboxes/{id}/extend", post(extend::<O>))
        .route("/v1/sandboxes/{id}/exec", post(exec::<O>))
        .route("/v1/sandboxes/{id}/files", files)
        .route("/v1/sandboxes/{id}/files/list", get(list_files::<O>))
        .route_layer(middleware::from_fn_with_state(key, require_key))
        .route("/healthz", get(|| async { "ok\n" }))
        .method_not_allowed_fallback(|| async { ApiError::MethodNotAllowed })
        .fallback(|| async { ApiError::from(Error::NotFound("route not found".into())) })
        .layer(DefaultBodyLimit::max(MAX_JSON_BYTES))
        .with_state(sandboxes)
}

async fn require_key(State(key): State<ApiKey>, request: Request, next: Next) -> Response {
    match bearer(request.headers()) {
        Some(given) if key.matches(given) => next.run(request).await,
        _ => ApiError::Unauthorized.into_response(),
    }
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| token.trim_matches(' '))
}

/// Reads a JSON object. Serde would also accept an array, as fields in order.
fn parse<T: DeserializeOwned>(body: &[u8]) -> Result<T, ApiError> {
    let invalid = |message: String| {
        ApiError::from(Error::Invalid {
            code: "invalid_json",
            message,
        })
    };
    if body.trim_ascii_start().first() != Some(&b'{') {
        return Err(invalid("the body must be a JSON object".into()));
    }
    serde_json::from_slice(body).map_err(|error| invalid(error.to_string()))
}

async fn info<O: Orchestrator>(State(api): Service<O>) -> Result<Json<ServerInfo>, ApiError> {
    Ok(Json(api.info().await?))
}

async fn list<O: Orchestrator>(State(api): Service<O>) -> Result<Json<Vec<Sandbox>>, ApiError> {
    Ok(Json(api.list().await?))
}

async fn show<O: Orchestrator>(State(api): Service<O>, id: Id) -> Result<Json<Sandbox>, ApiError> {
    let Path(id) = id?;
    Ok(Json(api.get(&id).await?))
}

async fn create<O: Orchestrator>(
    State(api): Service<O>,
    body: Body,
) -> Result<(StatusCode, Json<Sandbox>), ApiError> {
    let body = body?;
    let new = if body.is_empty() {
        NewSandbox::default()
    } else {
        parse(&body)?
    };
    Ok((StatusCode::CREATED, Json(api.create(new).await?)))
}

async fn delete<O: Orchestrator>(State(api): Service<O>, id: Id) -> Result<StatusCode, ApiError> {
    let Path(id) = id?;
    api.delete(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExtendRequest {
    timeout_minutes: u32,
}

async fn extend<O: Orchestrator>(
    State(api): Service<O>,
    id: Id,
    body: Body,
) -> Result<Json<Sandbox>, ApiError> {
    let Path(id) = id?;
    let ExtendRequest { timeout_minutes } = parse(&body?)?;
    Ok(Json(api.extend(&id, timeout_minutes).await?))
}

async fn exec<O: Orchestrator>(
    State(api): Service<O>,
    id: Id,
    body: Body,
) -> Result<Json<CommandResult>, ApiError> {
    let Path(id) = id?;
    let command: NewCommand = parse(&body?)?;
    Ok(Json(api.exec(&id, command).await?))
}

#[derive(Deserialize)]
struct PathQuery {
    path: String,
}

async fn read_file<O: Orchestrator>(
    State(api): Service<O>,
    id: Id,
    query: FilePath,
) -> Result<Response, ApiError> {
    let (Path(id), Query(PathQuery { path })) = (id?, query?);
    let body = api.read_file(&id, &path).await?;
    // The file comes from untrusted code, so a browser must never open it as a page.
    let headers = [
        (header::CONTENT_TYPE, "application/octet-stream"),
        (header::CONTENT_DISPOSITION, "attachment"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    Ok((headers, body).into_response())
}

async fn write_file<O: Orchestrator>(
    State(api): Service<O>,
    id: Id,
    query: FilePath,
    body: Body,
) -> Result<StatusCode, ApiError> {
    let (Path(id), Query(PathQuery { path })) = (id?, query?);
    api.write_file(&id, &path, &body?).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_files<O: Orchestrator>(
    State(api): Service<O>,
    id: Id,
    query: FilePath,
) -> Result<Json<Vec<FileEntry>>, ApiError> {
    let (Path(id), Query(PathQuery { path })) = (id?, query?);
    Ok(Json(api.list_files(&id, &path).await?))
}

enum ApiError {
    Unauthorized,
    MethodNotAllowed,
    BodyUnreadable(StatusCode),
    Sandbox(Error),
}

impl From<Error> for ApiError {
    fn from(error: Error) -> Self {
        Self::Sandbox(error)
    }
}

impl From<BytesRejection> for ApiError {
    fn from(rejection: BytesRejection) -> Self {
        Self::BodyUnreadable(rejection.status())
    }
}

impl From<PathRejection> for ApiError {
    fn from(_: PathRejection) -> Self {
        let message = "the sandbox ID isn't valid".into();
        Self::Sandbox(Error::Invalid {
            code: "invalid_id",
            message,
        })
    }
}

impl From<QueryRejection> for ApiError {
    fn from(_: QueryRejection) -> Self {
        let message = "add ?path=/an/absolute/path".into();
        Self::Sandbox(Error::Invalid {
            code: "invalid_path",
            message,
        })
    }
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    code: &'a str,
    message: &'a str,
}

fn answer(status: StatusCode, code: &str, message: &str) -> Response {
    (status, Json(ErrorBody { code, message })).into_response()
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let error = match self {
            Self::Unauthorized => {
                let message = "send Authorization: Bearer <key>";
                let answer = answer(StatusCode::UNAUTHORIZED, "unauthorized", message);
                return ([(header::WWW_AUTHENTICATE, "Bearer")], answer).into_response();
            }
            Self::MethodNotAllowed => {
                let message = "this route doesn't support that method";
                return answer(
                    StatusCode::METHOD_NOT_ALLOWED,
                    "method_not_allowed",
                    message,
                );
            }
            Self::BodyUnreadable(status) => {
                return answer(status, "invalid_body", "the request body couldn't be read");
            }
            Self::Sandbox(error) => error,
        };
        let (status, code) = match &error {
            Error::Invalid { code, .. } => (StatusCode::BAD_REQUEST, *code),
            Error::NotFound(_) => (StatusCode::NOT_FOUND, "not_found"),
            Error::LimitReached(_) => (StatusCode::CONFLICT, "limit_reached"),
            Error::NoCapacity(_) => (StatusCode::CONFLICT, "no_capacity"),
            Error::Conflict { code, .. } => (StatusCode::CONFLICT, *code),
            Error::StartFailed { .. } => (StatusCode::BAD_GATEWAY, "start_failed"),
            Error::StopFailed { .. } => (StatusCode::BAD_GATEWAY, "stop_failed"),
            Error::Backend(_) => (StatusCode::BAD_GATEWAY, "backend_failed"),
            // The cause is logged, but kept out of the answer.
            Error::Internal(cause) => {
                eprintln!("bloodbox: {cause}");
                let status = StatusCode::INTERNAL_SERVER_ERROR;
                return answer(status, "internal", "something went wrong");
            }
        };
        answer(status, code, &error.to_string())
    }
}
