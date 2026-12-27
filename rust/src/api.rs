//! The HTTP API.

use std::fmt;
use std::future::Future;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::rejection::{BytesRejection, PathRejection};
use axum::extract::{DefaultBodyLimit, Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio_util::task::TaskTracker;

use crate::orchestrator::{Orchestrator, VmError};
use crate::store::{BeginStop, Sandbox, Store, StoreError};

const MIN_KEY_LEN: usize = 32;
const MAX_NAME_LEN: usize = 40;
const MAX_BODY_BYTES: usize = 1024 * 1024;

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

    fn matches(&self, given: &str) -> bool {
        self.0.as_bytes().ct_eq(given.as_bytes()).into()
    }
}

struct App<O> {
    store: Store,
    orchestrator: Arc<O>,
    work: TaskTracker,
}

impl<O> Clone for App<O> {
    fn clone(&self) -> Self {
        Self {
            store: self.store.clone(),
            orchestrator: Arc::clone(&self.orchestrator),
            work: self.work.clone(),
        }
    }
}

/// Builds the API. Only `/healthz` works without the key.
///
/// Creates and deletes run in `work`, so wait for it before exiting.
pub fn router<O: Orchestrator>(
    store: Store,
    orchestrator: O,
    key: ApiKey,
    work: TaskTracker,
) -> Router {
    let app = App {
        store,
        orchestrator: Arc::new(orchestrator),
        work,
    };
    Router::new()
        .route("/v1/sandboxes", get(list::<O>).post(create::<O>))
        .route("/v1/sandboxes/{id}", get(show::<O>).delete(delete::<O>))
        .route_layer(middleware::from_fn_with_state(key, require_key))
        .route("/healthz", get(|| async { "ok\n" }))
        .method_not_allowed_fallback(|| async { ApiError::MethodNotAllowed })
        .fallback(|| async { ApiError::NotFound("route not found") })
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(app)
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

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateRequest {
    #[serde(default)]
    name: String,
}

/// Empty means no name. Otherwise 1 to 40 lowercase letters, digits or hyphens.
fn valid_name(name: &str) -> bool {
    name.len() <= MAX_NAME_LEN
        && name
            .bytes()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

async fn list<O: Orchestrator>(State(app): State<App<O>>) -> Result<Json<Vec<Sandbox>>, ApiError> {
    Ok(Json(app.store.list().await?))
}

async fn show<O: Orchestrator>(
    State(app): State<App<O>>,
    id: Result<Path<String>, PathRejection>,
) -> Result<Json<Sandbox>, ApiError> {
    let Path(id) = id?;
    let found = app.store.get(id).await?;
    found
        .map(Json)
        .ok_or(ApiError::NotFound("sandbox not found"))
}

async fn create<O: Orchestrator>(
    State(app): State<App<O>>,
    body: Result<Bytes, BytesRejection>,
) -> Result<(StatusCode, Json<Sandbox>), ApiError> {
    let body = body?;
    let input: CreateRequest = if body.is_empty() {
        CreateRequest::default()
    } else {
        // Going through a map refuses arrays, which serde would otherwise read as fields in order.
        serde_json::from_slice::<serde_json::Map<_, _>>(&body)
            .and_then(|fields| serde_json::from_value(fields.into()))
            .map_err(|error| ApiError::InvalidJson(error.to_string()))?
    };
    if !valid_name(&input.name) {
        return Err(ApiError::InvalidName);
    }
    let id = new_id()?;
    let created_at = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .map_err(|error| ApiError::Internal(format!("clock: {error}")))?;
    let work = app.work.clone();
    let made = finish_even_if_disconnected(&work, async move {
        if !app.store.insert(id.clone(), input.name, created_at).await? {
            return Err(ApiError::LimitReached);
        }
        let started = app.orchestrator.start(&id).await;
        let outcome = started.clone().map_err(|VmError(reason)| reason);
        let saved = app.store.finish_start(id.clone(), outcome).await;
        if let Err(VmError(reason)) = started {
            saved?;
            return Err(ApiError::StartFailed { id, reason });
        }
        let cause = match saved {
            Ok(Some(made)) => return Ok(made),
            Ok(None) => format!("sandbox {id} changed while starting"),
            Err(error) => error.to_string(),
        };
        // The VM is running, but its record doesn't say so. Don't leave it behind.
        if let Err(VmError(reason)) = app.orchestrator.stop(&id).await {
            eprintln!("bloodbox: could not stop sandbox {id}: {reason}");
        }
        Err(ApiError::Internal(cause))
    })
    .await?;
    Ok((StatusCode::CREATED, Json(made)))
}

async fn delete<O: Orchestrator>(
    State(app): State<App<O>>,
    id: Result<Path<String>, PathRejection>,
) -> Result<StatusCode, ApiError> {
    let Path(id) = id?;
    let work = app.work.clone();
    finish_even_if_disconnected(&work, async move {
        match app.store.begin_stop(id.clone()).await? {
            BeginStop::Missing => return Ok(StatusCode::NO_CONTENT),
            BeginStop::StillStarting => return Err(ApiError::StillStarting { id }),
            BeginStop::Stopping => {}
        }
        if let Err(VmError(reason)) = app.orchestrator.stop(&id).await {
            app.store
                .record_stop_failure(id.clone(), reason.clone())
                .await?;
            return Err(ApiError::StopFailed { id, reason });
        }
        app.store.remove(id).await?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// Axum drops a handler when its client disconnects. Running the work in its own task means a
/// sandbox can't be left half started or half stopped. The tracker lets shutdown wait for it.
async fn finish_even_if_disconnected<T: Send + 'static>(
    tracker: &TaskTracker,
    work: impl Future<Output = Result<T, ApiError>> + Send + 'static,
) -> Result<T, ApiError> {
    tracker
        .spawn(work)
        .await
        .map_err(|error| ApiError::Internal(format!("task: {error}")))?
}

fn new_id() -> Result<String, ApiError> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes)
        .map_err(|error| ApiError::Internal(format!("random bytes: {error}")))?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}

enum ApiError {
    InvalidJson(String),
    InvalidName,
    InvalidId,
    BodyUnreadable(StatusCode),
    Unauthorized,
    NotFound(&'static str),
    MethodNotAllowed,
    LimitReached,
    StillStarting { id: String },
    StartFailed { id: String, reason: String },
    StopFailed { id: String, reason: String },
    Internal(String),
}

impl From<StoreError> for ApiError {
    fn from(error: StoreError) -> Self {
        Self::Internal(error.to_string())
    }
}

impl From<BytesRejection> for ApiError {
    fn from(rejection: BytesRejection) -> Self {
        Self::BodyUnreadable(rejection.status())
    }
}

impl From<PathRejection> for ApiError {
    fn from(_: PathRejection) -> Self {
        Self::InvalidId
    }
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    code: &'a str,
    message: &'a str,
}

fn error(status: StatusCode, code: &str, message: impl fmt::Display) -> Response {
    let message = message.to_string();
    let body = ErrorBody {
        code,
        message: &message,
    };
    (status, Json(body)).into_response()
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            Self::InvalidJson(cause) => error(StatusCode::BAD_REQUEST, "invalid_json", cause),
            Self::InvalidName => error(
                StatusCode::BAD_REQUEST,
                "invalid_name",
                "name must be 1 to 40 lowercase letters, digits or hyphens",
            ),
            Self::InvalidId => error(
                StatusCode::BAD_REQUEST,
                "invalid_id",
                "the sandbox ID isn't valid",
            ),
            Self::BodyUnreadable(status) => {
                error(status, "invalid_body", "the request body couldn't be read")
            }
            Self::Unauthorized => (
                [(header::WWW_AUTHENTICATE, "Bearer")],
                error(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized",
                    "send Authorization: Bearer <key>",
                ),
            )
                .into_response(),
            Self::NotFound(message) => error(StatusCode::NOT_FOUND, "not_found", message),
            Self::MethodNotAllowed => error(
                StatusCode::METHOD_NOT_ALLOWED,
                "method_not_allowed",
                "this route doesn't support that method",
            ),
            Self::LimitReached => error(
                StatusCode::CONFLICT,
                "limit_reached",
                "delete a sandbox before creating another",
            ),
            Self::StillStarting { id } => error(
                StatusCode::CONFLICT,
                "still_starting",
                format_args!("sandbox {id} is still starting, try again"),
            ),
            Self::StartFailed { id, reason } => error(
                StatusCode::BAD_GATEWAY,
                "start_failed",
                format_args!("sandbox {id} could not start: {reason}"),
            ),
            Self::StopFailed { id, reason } => error(
                StatusCode::BAD_GATEWAY,
                "stop_failed",
                format_args!("sandbox {id} could not be stopped, try again: {reason}"),
            ),
            // The cause is logged, but kept out of the answer.
            Self::Internal(cause) => {
                eprintln!("bloodbox: {cause}");
                error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    "something went wrong",
                )
            }
        }
    }
}
