//! The website: a public landing page and a control panel for the admin.
//!
//! Pages are made on the server. Only the terminal needs JavaScript.

mod pages;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::rejection::{FormRejection, PathRejection, QueryRejection};
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::{DefaultBodyLimit, Form, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use bloodbox_agent::protocol::Size;
use maud::Html;
use serde::Deserialize;

use crate::api::ApiKey;
use crate::live::NewProcess;
use crate::orchestrator::Orchestrator;
use crate::preview;
use crate::public_url::PublicUrl;
use crate::sandboxes::{Error, Fork, NewCommand, NewSandbox, NewSnapshot, Sandboxes, random_hex};
use crate::store::{Port, Sandbox, State as SandboxState};

use pages::Inside;

const COOKIE: &str = "bloodbox_session";
const SESSION: Duration = Duration::from_hours(12);
const MAX_SESSIONS: usize = 100;
/// Browsers send most special characters as three, so this is larger than the limit for JSON.
const MAX_FORM_BYTES: usize = 1024 * 1024;
const STYLE: &str = include_str!("style.css");
const TERMINAL: &str = include_str!("assets/terminal.js");
const XTERM: &str = include_str!("assets/xterm.js");
const XTERM_FIT: &str = include_str!("assets/addon-fit.js");
const XTERM_STYLE: &str = include_str!("assets/xterm.css");
/// Pages load nothing but their own stylesheet and can't be framed.
const POLICY: &str = "default-src 'none'; style-src 'self'; img-src 'self' data:; form-action 'self'; \
                      base-uri 'none'; frame-ancestors 'none'";

/// Only the terminal page runs scripts. xterm.js sets styles from its script.
const TERMINAL_POLICY: &str = "default-src 'none'; script-src 'self'; connect-src 'self'; \
                               style-src 'self' 'unsafe-inline'; img-src 'self'; \
                               form-action 'self'; base-uri 'none'; frame-ancestors 'none'";

/// Decides which `Host` headers are accepted. Without this, another website could point its own name
/// at this server and use the panel through the admin's browser.
#[derive(Clone)]
struct Hosts(Option<PublicUrl>);

impl Hosts {
    fn accept(&self, host: &str) -> bool {
        self.is_public(host) || is_this_machine(host)
    }

    fn is_public(&self, host: &str) -> bool {
        self.0
            .as_ref()
            .is_some_and(|url| url.host.eq_ignore_ascii_case(host))
    }

    fn uses_https(&self, host: &str) -> bool {
        self.is_public(host) && self.0.as_ref().is_some_and(|url| url.https)
    }
}

/// Any port is fine, because an SSH tunnel can use another one.
fn is_this_machine(host: &str) -> bool {
    let name = host.rsplit_once(':').map_or(host, |(name, _)| name);
    name == "127.0.0.1"
        || host == "[::1]"
        || name == "[::1]"
        || name.eq_ignore_ascii_case("localhost")
}

/// Signed-in browsers. Restarting the server signs everyone out.
#[derive(Clone, Default)]
struct Sessions(Arc<Mutex<HashMap<String, Instant>>>);

impl Sessions {
    fn open(&self) -> std::sync::MutexGuard<'_, HashMap<String, Instant>> {
        let mut sessions = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        sessions.retain(|_, expires| *expires > Instant::now());
        sessions
    }

    fn start(&self) -> Result<String, Error> {
        let token = random_hex()? + &random_hex()?;
        let mut sessions = self.open();
        if sessions.len() >= MAX_SESSIONS {
            let oldest = sessions.iter().min_by_key(|(_, expires)| **expires);
            if let Some(oldest) = oldest.map(|(token, _)| token.clone()) {
                sessions.remove(&oldest);
            }
        }
        sessions.insert(token.clone(), Instant::now() + SESSION);
        Ok(token)
    }

    fn contains(&self, headers: &HeaderMap) -> bool {
        let open = self.open();
        session_tokens(headers).any(|token| open.contains_key(token))
    }

    fn end(&self, headers: &HeaderMap) {
        let mut open = self.open();
        for token in session_tokens(headers) {
            open.remove(token);
        }
    }
}

/// There can be several, because other websites on the same domain can add their own.
fn session_tokens(headers: &HeaderMap) -> impl Iterator<Item = &str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|cookie| cookie.trim().strip_prefix(COOKIE)?.strip_prefix('='))
}

struct Web<O> {
    sandboxes: Sandboxes<O>,
    key: ApiKey,
    sessions: Sessions,
    hosts: Hosts,
    previews: PublicUrl,
}

impl<O> Clone for Web<O> {
    fn clone(&self) -> Self {
        Self {
            sandboxes: self.sandboxes.clone(),
            key: self.key.clone(),
            sessions: self.sessions.clone(),
            hosts: self.hosts.clone(),
            previews: self.previews.clone(),
        }
    }
}

type Site<O> = State<Web<O>>;
type Id = Result<Path<String>, PathRejection>;

/// Builds the website. It answers on this machine's own names and on `public_url`.
pub fn router<O: Orchestrator>(
    sandboxes: Sandboxes<O>,
    key: ApiKey,
    public_url: Option<PublicUrl>,
    previews: PublicUrl,
) -> Router {
    let web = Web {
        sandboxes,
        key,
        sessions: Sessions::default(),
        hosts: Hosts(public_url),
        previews,
    };
    Router::new()
        .route("/app", get(overview::<O>).post(create::<O>))
        .route("/app/sandboxes/{id}", get(sandbox::<O>).post(run::<O>))
        .route("/app/sandboxes/{id}/extend", post(extend::<O>))
        .route("/app/sandboxes/{id}/terminal", get(terminal_page::<O>))
        .route(
            "/app/sandboxes/{id}/terminal/socket",
            get(terminal_socket::<O>),
        )
        .route("/app/sandboxes/{id}/processes", post(start_process::<O>))
        .route("/app/sandboxes/{id}/processes/{process}", get(process::<O>))
        .route(
            "/app/sandboxes/{id}/processes/{process}/stop",
            post(stop_process::<O>),
        )
        .route("/app/sandboxes/{id}/ports", post(share_port::<O>))
        .route(
            "/app/sandboxes/{id}/ports/{port}/delete",
            post(unshare_port::<O>),
        )
        .route("/app/sandboxes/{id}/pause", post(pause::<O>))
        .route("/app/sandboxes/{id}/resume", post(resume::<O>))
        .route("/app/sandboxes/{id}/fork", post(fork::<O>))
        .route("/app/sandboxes/{id}/snapshot", post(snapshot::<O>))
        .route("/app/snapshots/{id}/start", post(start_snapshot::<O>))
        .route("/app/snapshots/{id}/delete", post(delete_snapshot::<O>))
        .route("/app/sandboxes/{id}/delete", post(delete::<O>))
        .route("/app/sandboxes/{id}/file", get(download::<O>))
        .route_layer(middleware::from_fn_with_state(
            web.sessions.clone(),
            require_session,
        ))
        .route("/", get(|| async { pages::landing() }))
        .route("/login", get(login_page).post(login::<O>))
        .route("/logout", post(logout::<O>))
        .route("/style.css", get(|| async { asset("text/css", STYLE) }))
        .route(
            "/xterm.css",
            get(|| async { asset("text/css", XTERM_STYLE) }),
        )
        .route(
            "/xterm.js",
            get(|| async { asset("text/javascript", XTERM) }),
        )
        .route(
            "/addon-fit.js",
            get(|| async { asset("text/javascript", XTERM_FIT) }),
        )
        .route(
            "/terminal.js",
            get(|| async { asset("text/javascript", TERMINAL) }),
        )
        .layer(DefaultBodyLimit::max(MAX_FORM_BYTES))
        .layer(middleware::from_fn_with_state(web.hosts.clone(), protect))
        .with_state(web)
}

/// Refuses unknown names and forms sent by other websites, and adds security headers to every page.
async fn protect(State(hosts): State<Hosts>, request: Request, next: Next) -> Response {
    let safe = matches!(*request.method(), Method::GET | Method::HEAD);
    let mut response = if !host(request.headers()).is_some_and(|host| hosts.accept(host)) {
        let message = "This server doesn't know this address. Set BLOODBOX_PUBLIC_URL to it.";
        error_page(StatusCode::MISDIRECTED_REQUEST, message)
    } else if safe || is_same_site(request.headers()) {
        next.run(request).await
    } else {
        let message = "This form was sent from another website.";
        error_page(StatusCode::FORBIDDEN, message)
    };
    let headers = response.headers_mut();
    headers
        .entry(header::CONTENT_SECURITY_POLICY)
        .or_insert(HeaderValue::from_static(POLICY));
    for (name, value) in [
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "same-origin"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    response
}

fn host(headers: &HeaderMap) -> Option<&str> {
    headers.get(header::HOST)?.to_str().ok()
}

/// Browsers send `Origin` with every form, and scripts can't change it.
fn is_same_site(headers: &HeaderMap) -> bool {
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok());
    let (Some(origin), Some(host)) = (origin, host(headers)) else {
        return false;
    };
    origin
        .split_once("://")
        .is_some_and(|(_, origin_host)| origin_host.eq_ignore_ascii_case(host))
}

async fn require_session(
    State(sessions): State<Sessions>,
    request: Request,
    next: Next,
) -> Response {
    if sessions.contains(request.headers()) {
        next.run(request).await
    } else {
        Redirect::to("/login").into_response()
    }
}

fn asset(kind: &str, content: &'static str) -> impl IntoResponse {
    let headers = [
        (header::CONTENT_TYPE, format!("{kind}; charset=utf-8")),
        (header::CACHE_CONTROL, "public, max-age=300".to_owned()),
    ];
    (headers, content)
}

fn error_page(status: StatusCode, message: &str) -> Response {
    (status, pages::error(message)).into_response()
}

struct WebError(Error);

impl From<Error> for WebError {
    fn from(error: Error) -> Self {
        Self(error)
    }
}

/// The page's own forms never cause these.
macro_rules! bad_request {
    ($($rejection:ty),*) => {$(
        impl From<$rejection> for WebError {
            fn from(rejection: $rejection) -> Self {
                Self(Error::Invalid { code: "invalid_form", message: rejection.body_text() })
            }
        }
    )*};
}
bad_request!(
    FormRejection,
    PathRejection,
    QueryRejection,
    WebSocketUpgradeRejection
);

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        if let Error::Internal(cause) = &self.0 {
            eprintln!("bloodbox: {cause}");
        }
        error_page(self.0.status(), &self.0.public_message())
    }
}

async fn login_page() -> Html {
    pages::login(None)
}

#[derive(Deserialize)]
struct Login {
    key: String,
}

async fn login<O: Orchestrator>(
    State(web): Site<O>,
    headers: HeaderMap,
    form: Result<Form<Login>, FormRejection>,
) -> Result<Response, WebError> {
    let Form(Login { key }) = form?;
    if !web.key.matches(key.trim()) {
        let form = pages::login(Some("That key isn't right."));
        return Ok((StatusCode::UNAUTHORIZED, form).into_response());
    }
    let token = web.sessions.start()?;
    // Over plain HTTP on this machine, some browsers would refuse a Secure cookie.
    let https = host(&headers).is_some_and(|host| web.hosts.uses_https(host));
    let secure = if https { "; Secure" } else { "" };
    let cookie = format!(
        "{COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}{secure}",
        SESSION.as_secs()
    );
    Ok(([(header::SET_COOKIE, cookie)], Redirect::to("/app")).into_response())
}

async fn logout<O: Orchestrator>(State(web): Site<O>, headers: HeaderMap) -> impl IntoResponse {
    web.sessions.end(&headers);
    let cookie = format!("{COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0");
    ([(header::SET_COOKIE, cookie)], Redirect::to("/"))
}

async fn overview<O: Orchestrator>(State(web): Site<O>) -> Result<Html, WebError> {
    let info = web.sandboxes.info().await?;
    let all = web.sandboxes.list().await?;
    let snapshots = web.sandboxes.snapshots().await?;
    Ok(pages::overview(&info, &all, &snapshots))
}

#[derive(Deserialize)]
struct CreateForm {
    name: String,
    image: String,
    cpus: u32,
    memory_mb: u32,
    timeout_minutes: u32,
    internet: String,
    #[serde(default)]
    allow_hosts: String,
    #[serde(default)]
    when_over: String,
}

async fn create<O: Orchestrator>(
    State(web): Site<O>,
    form: Result<Form<CreateForm>, FormRejection>,
) -> Result<Redirect, WebError> {
    let Form(form) = form?;
    let new = NewSandbox {
        name: form.name,
        image: Some(form.image),
        cpus: Some(form.cpus),
        memory_mb: Some(form.memory_mb),
        timeout_minutes: Some(form.timeout_minutes),
        internet: Some(form.internet == "on"),
        snapshot: None,
        allow_hosts: (form.internet == "some").then(|| {
            form.allow_hosts
                .split_whitespace()
                .map(str::to_owned)
                .collect()
        }),
        secrets: Vec::new(),
        pause_on_timeout: Some(form.when_over == "pause"),
    };
    let made = web.sandboxes.create(new).await?;
    Ok(Redirect::to(&format!("/app/sandboxes/{}", made.id)))
}

impl<O: Orchestrator> Web<O> {
    async fn inside(&self, found: &Sandbox) -> Result<Inside, Error> {
        let processes = if found.state == SandboxState::Running {
            // The page should still open if the sandbox doesn't answer, so that it can be deleted.
            self.sandboxes
                .processes(&found.id)
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let ports = self.sandboxes.ports(&found.id).await?;
        let link = |port: Port| (port.port, preview::link(&self.previews, &port.token));
        Ok(Inside {
            processes,
            ports: ports.into_iter().map(link).collect(),
        })
    }
}

async fn sandbox<O: Orchestrator>(State(web): Site<O>, id: Id) -> Result<Html, WebError> {
    let Path(id) = id?;
    let found = web.sandboxes.get(&id).await?;
    let inside = web.inside(&found).await?;
    let can_save = web.sandboxes.can_save();
    Ok(pages::sandbox(&found, &inside, can_save, "", None))
}

#[derive(Deserialize)]
struct CommandForm {
    command: String,
}

async fn run<O: Orchestrator>(
    State(web): Site<O>,
    id: Id,
    form: Result<Form<CommandForm>, FormRejection>,
) -> Result<Html, WebError> {
    let (Path(id), Form(CommandForm { command })) = (id?, form?);
    let new = NewCommand {
        // Browsers send line breaks as CR LF, which a shell doesn't understand.
        command: command.replace("\r\n", "\n"),
        env: std::collections::BTreeMap::new(),
        cwd: None,
        timeout_seconds: None,
    };
    let result = web.sandboxes.exec(&id, new).await?;
    let found = web.sandboxes.get(&id).await?;
    let inside = web.inside(&found).await?;
    let can_save = web.sandboxes.can_save();
    Ok(pages::sandbox(
        &found,
        &inside,
        can_save,
        &command,
        Some(&result),
    ))
}

#[derive(Deserialize)]
struct ExtendForm {
    timeout_minutes: u32,
}

async fn extend<O: Orchestrator>(
    State(web): Site<O>,
    id: Id,
    form: Result<Form<ExtendForm>, FormRejection>,
) -> Result<Redirect, WebError> {
    let (Path(id), Form(ExtendForm { timeout_minutes })) = (id?, form?);
    let found = web.sandboxes.extend(&id, timeout_minutes).await?;
    Ok(Redirect::to(&format!("/app/sandboxes/{}", found.id)))
}

async fn terminal_page<O: Orchestrator>(State(web): Site<O>, id: Id) -> Result<Response, WebError> {
    let Path(id) = id?;
    let found = web.sandboxes.get(&id).await?;
    let policy = [(header::CONTENT_SECURITY_POLICY, TERMINAL_POLICY)];
    Ok((policy, pages::terminal(&found)).into_response())
}

/// Browsers don't stop other websites from opening a WebSocket, so this checks where it comes from.
async fn terminal_socket<O: Orchestrator>(
    State(web): Site<O>,
    headers: HeaderMap,
    id: Id,
    size: Result<Query<Size>, QueryRejection>,
    socket: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Result<Response, WebError> {
    let (Path(id), Query(size), socket) = (id?, size?, socket?);
    if !is_same_site(&headers) {
        let message = "This connection comes from another website.";
        return Ok(error_page(StatusCode::FORBIDDEN, message));
    }
    Ok(crate::terminal::upgrade(socket, &web.sandboxes, &id, size).await?)
}

async fn start_process<O: Orchestrator>(
    State(web): Site<O>,
    id: Id,
    form: Result<Form<CommandForm>, FormRejection>,
) -> Result<Redirect, WebError> {
    let (Path(id), Form(CommandForm { command })) = (id?, form?);
    let new = NewProcess {
        command,
        env: std::collections::BTreeMap::new(),
        cwd: None,
    };
    let started = web.sandboxes.start_process(&id, new).await?;
    let path = format!("/app/sandboxes/{id}/processes/{}", started.id);
    Ok(Redirect::to(&path))
}

/// The end of a long output matters most.
const MAX_SHOWN: usize = 262_144;

type ProcessPath = Result<Path<(String, u32)>, PathRejection>;

async fn process<O: Orchestrator>(
    State(web): Site<O>,
    path: ProcessPath,
) -> Result<Html, WebError> {
    let Path((id, process)) = path?;
    let found = web.sandboxes.get(&id).await?;
    // The newest output matters most, so read on until there is no more.
    let mut shown = web.sandboxes.read_process(&id, process, 0, 0).await?;
    // A program could print faster than this reads.
    for _ in 0..16 {
        let next = shown.next_offset;
        let more = web.sandboxes.read_process(&id, process, next, 0).await?;
        if more.output.is_empty() {
            shown.process = more.process;
            break;
        }
        let output = shown.output + &more.output;
        shown = more;
        let start = output.floor_char_boundary(output.len().saturating_sub(MAX_SHOWN));
        output[start..].clone_into(&mut shown.output);
    }
    Ok(pages::process(&found, &shown))
}

async fn stop_process<O: Orchestrator>(
    State(web): Site<O>,
    path: ProcessPath,
) -> Result<Redirect, WebError> {
    let Path((id, process)) = path?;
    web.sandboxes.stop_process(&id, process).await?;
    Ok(Redirect::to(&format!(
        "/app/sandboxes/{id}/processes/{process}"
    )))
}

#[derive(Deserialize)]
struct PortForm {
    port: u16,
}

async fn share_port<O: Orchestrator>(
    State(web): Site<O>,
    id: Id,
    form: Result<Form<PortForm>, FormRejection>,
) -> Result<Redirect, WebError> {
    let (Path(id), Form(PortForm { port })) = (id?, form?);
    web.sandboxes.share_port(&id, port).await?;
    Ok(Redirect::to(&format!("/app/sandboxes/{id}")))
}

async fn unshare_port<O: Orchestrator>(
    State(web): Site<O>,
    path: Result<Path<(String, u16)>, PathRejection>,
) -> Result<Redirect, WebError> {
    let Path((id, port)) = path?;
    web.sandboxes.unshare_port(&id, port).await?;
    Ok(Redirect::to(&format!("/app/sandboxes/{id}")))
}

async fn pause<O: Orchestrator>(State(web): Site<O>, id: Id) -> Result<Redirect, WebError> {
    let Path(id) = id?;
    let found = web.sandboxes.pause(&id).await?;
    Ok(Redirect::to(&format!("/app/sandboxes/{}", found.id)))
}

async fn resume<O: Orchestrator>(
    State(web): Site<O>,
    id: Id,
    form: Result<Form<ExtendForm>, FormRejection>,
) -> Result<Redirect, WebError> {
    let (Path(id), Form(ExtendForm { timeout_minutes })) = (id?, form?);
    let found = web.sandboxes.resume(&id, Some(timeout_minutes)).await?;
    Ok(Redirect::to(&format!("/app/sandboxes/{}", found.id)))
}

#[derive(Deserialize)]
struct ForkForm {
    count: u32,
}

async fn fork<O: Orchestrator>(
    State(web): Site<O>,
    id: Id,
    form: Result<Form<ForkForm>, FormRejection>,
) -> Result<Redirect, WebError> {
    let (Path(id), Form(ForkForm { count })) = (id?, form?);
    let copies = Fork {
        count: Some(count),
        ..Fork::default()
    };
    web.sandboxes.fork(&id, copies).await?;
    Ok(Redirect::to("/app"))
}

async fn snapshot<O: Orchestrator>(
    State(web): Site<O>,
    id: Id,
    form: Result<Form<NewSnapshot>, FormRejection>,
) -> Result<Redirect, WebError> {
    let (Path(id), Form(new)) = (id?, form?);
    web.sandboxes.snapshot(&id, new).await?;
    Ok(Redirect::to("/app"))
}

async fn start_snapshot<O: Orchestrator>(
    State(web): Site<O>,
    id: Id,
) -> Result<Redirect, WebError> {
    let Path(id) = id?;
    let new = NewSandbox {
        snapshot: Some(id),
        ..NewSandbox::default()
    };
    let made = web.sandboxes.create(new).await?;
    Ok(Redirect::to(&format!("/app/sandboxes/{}", made.id)))
}

async fn delete_snapshot<O: Orchestrator>(
    State(web): Site<O>,
    id: Id,
) -> Result<Redirect, WebError> {
    let Path(id) = id?;
    web.sandboxes.delete_snapshot(&id).await?;
    Ok(Redirect::to("/app"))
}

async fn delete<O: Orchestrator>(State(web): Site<O>, id: Id) -> Result<Redirect, WebError> {
    let Path(id) = id?;
    web.sandboxes.delete(&id).await?;
    Ok(Redirect::to("/app"))
}

#[derive(Deserialize)]
struct FileQuery {
    path: String,
}

async fn download<O: Orchestrator>(
    State(web): Site<O>,
    id: Id,
    query: Result<Query<FileQuery>, QueryRejection>,
) -> Result<Response, WebError> {
    let (Path(id), Query(FileQuery { path })) = (id?, query?);
    let body = web.sandboxes.read_file(&id, &path).await?;
    // Only safe characters can go into the header.
    let name: String = path
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let headers = [
        (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
        (
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{name}\""),
        ),
    ];
    Ok((headers, body).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_addresses_are_accepted() {
        let url: PublicUrl = "https://Box.example.com/".parse().unwrap_or(PublicUrl {
            https: false,
            host: String::new(),
        });
        let hosts = Hosts(Some(url));
        for good in [
            "box.example.com",
            "BOX.example.com",
            "127.0.0.1:8080",
            "localhost:9000",
            "localhost",
        ] {
            assert!(hosts.accept(good), "{good}");
        }
        for bad in [
            "evil.test",
            "box.example.com:8080",
            "box.example.com.evil.test",
            "localhost.evil.test",
            "",
        ] {
            assert!(!hosts.accept(bad), "{bad}");
        }
        assert!(hosts.uses_https("box.example.com"));
        assert!(!hosts.uses_https("127.0.0.1:8080"));
    }
}
