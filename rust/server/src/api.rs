//! The HTTP API.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::rejection::{BytesRejection, PathRejection, QueryRejection};
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Extension, Json, Router};
use bloodbox_agent::protocol::{FileEntry, MAX_FILE_BYTES, Process, Size};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

use crate::live::{NewProcess, Output};
use crate::orchestrator::Orchestrator;
use crate::preview;
use crate::public_url::PublicUrl;
use crate::sandboxes::{
    CommandResult, Error, Fork, NewCommand, NewSandbox, NewSnapshot, Sandboxes, ServerInfo,
};
use crate::store::{Port, Sandbox, Snapshot};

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

impl Error {
    pub(crate) fn status(&self) -> StatusCode {
        match self {
            Self::Invalid { .. } => StatusCode::BAD_REQUEST,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::LimitReached(_)
            | Self::SaveLimitReached(_)
            | Self::NoCapacity(_)
            | Self::Conflict { .. } => StatusCode::CONFLICT,
            Self::NotSupported(_) => StatusCode::NOT_IMPLEMENTED,
            Self::StartFailed { .. } | Self::StopFailed { .. } | Self::Backend(_) => {
                StatusCode::BAD_GATEWAY
            }
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn code(&self) -> &'static str {
        match self {
            Self::Invalid { code, .. } | Self::Conflict { code, .. } => code,
            Self::NotFound(_) => "not_found",
            Self::LimitReached(_) => "limit_reached",
            Self::SaveLimitReached(_) => "save_limit_reached",
            Self::NotSupported(_) => "not_supported",
            Self::NoCapacity(_) => "no_capacity",
            Self::StartFailed { .. } => "start_failed",
            Self::StopFailed { .. } => "stop_failed",
            Self::Backend(_) => "backend_failed",
            Self::Internal(_) => "internal",
        }
    }

    /// Hides the cause of internal errors.
    pub(crate) fn public_message(&self) -> String {
        match self {
            Self::Internal(_) => "something went wrong".into(),
            error => error.to_string(),
        }
    }
}

/// Builds the API. Only `/healthz` works without the key.
pub fn router<O: Orchestrator>(
    sandboxes: Sandboxes<O>,
    key: ApiKey,
    previews: PublicUrl,
) -> Router {
    let files = get(read_file::<O>)
        .put(write_file::<O>)
        .layer(DefaultBodyLimit::max(MAX_FILE_BYTES));
    Router::new()
        .route("/v1/server", get(info::<O>))
        .route("/v1/sandboxes", get(list::<O>).post(create::<O>))
        .route("/v1/sandboxes/{id}", get(show::<O>).delete(remove::<O>))
        .route("/v1/sandboxes/{id}/extend", post(extend::<O>))
        .route("/v1/sandboxes/{id}/pause", post(pause::<O>))
        .route("/v1/sandboxes/{id}/resume", post(resume::<O>))
        .route("/v1/sandboxes/{id}/fork", post(fork::<O>))
        .route("/v1/sandboxes/{id}/snapshot", post(snapshot::<O>))
        .route("/v1/snapshots", get(list_snapshots::<O>))
        .route(
            "/v1/snapshots/{id}",
            get(show_snapshot::<O>).delete(delete_snapshot::<O>),
        )
        .route(
            "/v1/sandboxes/{id}/processes",
            get(list_processes::<O>).post(start_process::<O>),
        )
        .route(
            "/v1/sandboxes/{id}/processes/{process}",
            get(read_process::<O>).delete(stop_process::<O>),
        )
        .route(
            "/v1/sandboxes/{id}/processes/{process}/follow",
            get(follow_process::<O>),
        )
        .route("/v1/sandboxes/{id}/terminal", get(terminal::<O>))
        .route(
            "/v1/sandboxes/{id}/ports",
            get(list_ports::<O>).post(share_port::<O>),
        )
        .route("/v1/sandboxes/{id}/ports/{port}", delete(unshare_port::<O>))
        .route("/v1/sandboxes/{id}/exec", post(exec::<O>))
        .route("/v1/sandboxes/{id}/files", files)
        .route("/v1/sandboxes/{id}/files/list", get(list_files::<O>))
        .route_layer(middleware::from_fn_with_state(key, require_key))
        .route("/healthz", get(|| async { "ok\n" }))
        .method_not_allowed_fallback(|| async { ApiError::MethodNotAllowed })
        .fallback(|| async { ApiError::from(Error::NotFound("route not found".into())) })
        .layer(DefaultBodyLimit::max(MAX_JSON_BYTES))
        .layer(Extension(previews))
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

/// Like [`parse`], but no body means all defaults.
fn parse_optional<T: DeserializeOwned + Default>(body: &[u8]) -> Result<T, ApiError> {
    if body.is_empty() {
        Ok(T::default())
    } else {
        parse(body)
    }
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
    let new: NewSandbox = parse_optional(&body?)?;
    Ok((StatusCode::CREATED, Json(api.create(new).await?)))
}

async fn remove<O: Orchestrator>(State(api): Service<O>, id: Id) -> Result<StatusCode, ApiError> {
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

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct ResumeRequest {
    timeout_minutes: Option<u32>,
}

async fn pause<O: Orchestrator>(State(api): Service<O>, id: Id) -> Result<Json<Sandbox>, ApiError> {
    let Path(id) = id?;
    Ok(Json(api.pause(&id).await?))
}

async fn resume<O: Orchestrator>(
    State(api): Service<O>,
    id: Id,
    body: Body,
) -> Result<Json<Sandbox>, ApiError> {
    let Path(id) = id?;
    let ResumeRequest { timeout_minutes } = parse_optional(&body?)?;
    Ok(Json(api.resume(&id, timeout_minutes).await?))
}

async fn fork<O: Orchestrator>(
    State(api): Service<O>,
    id: Id,
    body: Body,
) -> Result<(StatusCode, Json<Vec<Sandbox>>), ApiError> {
    let Path(id) = id?;
    let fork: Fork = parse_optional(&body?)?;
    Ok((StatusCode::CREATED, Json(api.fork(&id, fork).await?)))
}

async fn snapshot<O: Orchestrator>(
    State(api): Service<O>,
    id: Id,
    body: Body,
) -> Result<(StatusCode, Json<Snapshot>), ApiError> {
    let Path(id) = id?;
    let new: NewSnapshot = parse_optional(&body?)?;
    Ok((StatusCode::CREATED, Json(api.snapshot(&id, new).await?)))
}

async fn list_snapshots<O: Orchestrator>(
    State(api): Service<O>,
) -> Result<Json<Vec<Snapshot>>, ApiError> {
    Ok(Json(api.snapshots().await?))
}

async fn show_snapshot<O: Orchestrator>(
    State(api): Service<O>,
    id: Id,
) -> Result<Json<Snapshot>, ApiError> {
    let Path(id) = id?;
    Ok(Json(api.get_snapshot(&id).await?))
}

async fn delete_snapshot<O: Orchestrator>(
    State(api): Service<O>,
    id: Id,
) -> Result<StatusCode, ApiError> {
    let Path(id) = id?;
    api.delete_snapshot(&id).await?;
    Ok(StatusCode::NO_CONTENT)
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

type ProcessPath = Result<Path<(String, u32)>, PathRejection>;

async fn start_process<O: Orchestrator>(
    State(api): Service<O>,
    id: Id,
    body: Body,
) -> Result<(StatusCode, Json<Process>), ApiError> {
    let Path(id) = id?;
    let new: NewProcess = parse(&body?)?;
    let started = api.start_process(&id, new).await?;
    Ok((StatusCode::CREATED, Json(started)))
}

async fn list_processes<O: Orchestrator>(
    State(api): Service<O>,
    id: Id,
) -> Result<Json<Vec<Process>>, ApiError> {
    let Path(id) = id?;
    Ok(Json(api.processes(&id).await?))
}

#[derive(Deserialize)]
struct OutputQuery {
    #[serde(default)]
    offset: u64,
    #[serde(default)]
    wait_seconds: u32,
}

async fn read_process<O: Orchestrator>(
    State(api): Service<O>,
    path: ProcessPath,
    query: Result<Query<OutputQuery>, QueryRejection>,
) -> Result<Json<Output>, ApiError> {
    let Path((id, process)) = path?;
    let Query(OutputQuery {
        offset,
        wait_seconds,
    }) = query.map_err(|_| bad_query("offset and wait_seconds must be whole numbers"))?;
    let output = api.read_process(&id, process, offset, wait_seconds).await?;
    Ok(Json(output))
}

async fn follow_process<O: Orchestrator>(
    State(api): Service<O>,
    path: ProcessPath,
) -> Result<Response, ApiError> {
    let Path((id, process)) = path?;
    let output = api.follow_process(&id, process).await?;
    let headers = [
        (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    Ok((headers, axum::body::Body::from_stream(output)).into_response())
}

async fn stop_process<O: Orchestrator>(
    State(api): Service<O>,
    path: ProcessPath,
) -> Result<Json<Process>, ApiError> {
    let Path((id, process)) = path?;
    Ok(Json(api.stop_process(&id, process).await?))
}

async fn terminal<O: Orchestrator>(
    State(api): Service<O>,
    id: Id,
    size: Result<Query<Size>, QueryRejection>,
    socket: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Result<Response, ApiError> {
    let Path(id) = id?;
    let Query(size) = size.map_err(|_| bad_query("add ?cols=80&rows=24"))?;
    let socket = socket.map_err(|_| bad_query("this route needs a WebSocket"))?;
    Ok(crate::terminal::upgrade(socket, &api, &id, size).await?)
}

#[derive(Serialize)]
struct SharedPort {
    port: u16,
    url: String,
}

impl SharedPort {
    fn new(shared: &Port, previews: &PublicUrl) -> Self {
        Self {
            port: shared.port,
            url: preview::link(previews, &shared.token),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShareRequest {
    port: u16,
}

async fn share_port<O: Orchestrator>(
    State(api): Service<O>,
    Extension(previews): Extension<PublicUrl>,
    id: Id,
    body: Body,
) -> Result<(StatusCode, Json<SharedPort>), ApiError> {
    let Path(id) = id?;
    let ShareRequest { port } = parse(&body?)?;
    let shared = api.share_port(&id, port).await?;
    Ok((
        StatusCode::CREATED,
        Json(SharedPort::new(&shared, &previews)),
    ))
}

async fn list_ports<O: Orchestrator>(
    State(api): Service<O>,
    Extension(previews): Extension<PublicUrl>,
    id: Id,
) -> Result<Json<Vec<SharedPort>>, ApiError> {
    let Path(id) = id?;
    let shared = api.ports(&id).await?;
    let ports = shared.iter().map(|port| SharedPort::new(port, &previews));
    Ok(Json(ports.collect()))
}

async fn unshare_port<O: Orchestrator>(
    State(api): Service<O>,
    path: Result<Path<(String, u16)>, PathRejection>,
) -> Result<StatusCode, ApiError> {
    let Path((id, port)) = path?;
    api.unshare_port(&id, port).await?;
    Ok(StatusCode::NO_CONTENT)
}

fn bad_query(message: &str) -> ApiError {
    let message = message.to_owned();
    ApiError::Sandbox(Error::Invalid {
        code: "invalid_request",
        message,
    })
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
        let message = "an ID or number in the address isn't valid".into();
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
        if let Error::Internal(cause) = &error {
            eprintln!("bloodbox: {cause}");
        }
        answer(error.status(), error.code(), &error.public_message())
    }
}
