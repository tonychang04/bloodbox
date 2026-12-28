//! The website: a public landing page and a control panel for the admin.
//!
//! Pages are made on the server. Only the terminal needs JavaScript.

use std::collections::HashMap;
use std::str::FromStr;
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
use bloodbox_agent::protocol::{Process, Size};
use maud::{DOCTYPE, Html, html};
use serde::Deserialize;

use crate::api::ApiKey;
use crate::live::NewProcess;
use crate::orchestrator::Orchestrator;
use crate::preview;
use crate::sandboxes::{
    CommandResult, DEFAULT_TIMEOUT_MINUTES, Error, Fork, MAX_TIMEOUT_MINUTES, NewCommand,
    NewSandbox, NewSnapshot, Sandboxes, ServerInfo, random_hex,
};
use crate::store::{Port, Sandbox, Snapshot, State as SandboxState};

const COOKIE: &str = "bloodbox_session";
const SESSION: Duration = Duration::from_hours(12);
const MAX_SESSIONS: usize = 100;
/// Browsers send most special characters as three, so this is larger than the limit for JSON.
const MAX_FORM_BYTES: usize = 1024 * 1024;
const REPOSITORY: &str = "https://github.com/tonychang04/bloodbox";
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

/// The address people use to open the website, such as `https://sandboxes.example.com`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicUrl {
    pub(crate) https: bool,
    pub(crate) host: String,
}

impl PublicUrl {
    /// Whether nobody on the way can read what's sent there.
    pub(crate) fn is_private(&self) -> bool {
        let name = self.host.split(':').next().unwrap_or_default();
        self.https || name == "localhost" || name.ends_with(".localhost") || name == "127.0.0.1"
    }

    /// Whether this is `other` or one of its subdomains.
    pub(crate) fn is_below(&self, other: &Self) -> bool {
        let name = |url: &Self| url.host.split(':').next().unwrap_or_default().to_owned();
        format!(".{}", name(self)).ends_with(&format!(".{}", name(other)))
    }
}

impl FromStr for PublicUrl {
    type Err = &'static str;

    fn from_str(url: &str) -> Result<Self, Self::Err> {
        let problem = "must look like https://sandboxes.example.com";
        let (scheme, host) = url.split_once("://").ok_or(problem)?;
        let host = host.trim_end_matches('/').to_ascii_lowercase();
        // Browsers leave out the usual port.
        let usual_port = if scheme == "https" { ":443" } else { ":80" };
        let host = host.strip_suffix(usual_port).unwrap_or(&host).to_owned();
        let allowed = |byte: u8| byte.is_ascii_alphanumeric() || b".-:".contains(&byte);
        if !matches!(scheme, "http" | "https") || host.is_empty() || !host.bytes().all(allowed) {
            return Err(problem);
        }
        let (name, port) = host.split_once(':').unwrap_or((&host, "1"));
        if name.is_empty() || !port.parse::<u16>().is_ok_and(|port| port > 0) {
            return Err(problem);
        }
        Ok(Self {
            https: scheme == "https",
            host,
        })
    }
}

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
        .route("/", get(landing))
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

fn page(title: &str, signed_in: bool, body: &Html) -> Html {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                meta name="color-scheme" content="light dark";
                title { (title) }
                link rel="stylesheet" href="/style.css";
            }
            body {
                header.top {
                    a.logo href="/" { "bloodbox" }
                    nav {
                        a href=(REPOSITORY) { "GitHub" }
                        @if signed_in {
                            a href="/app" { "Sandboxes" }
                            form method="post" action="/logout" { button.link { "Sign out" } }
                        } @else {
                            a href="/app" { "Control panel" }
                        }
                    }
                }
                main { (body) }
            }
        }
    }
}

fn error_page(status: StatusCode, message: &str) -> Response {
    let body = html! {
        h1 { "That didn't work" }
        p.notice role="alert" { (message) }
        p { a href="/app" { "Back to your sandboxes" } }
    };
    (status, page("Error · bloodbox", false, &body)).into_response()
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

async fn landing() -> Html {
    let example = r#"curl -X POST https://your-server/v1/sandboxes \
  -H "Authorization: Bearer $BLOODBOX_API_KEY" -d '{"name":"demo"}'

curl -X POST https://your-server/v1/sandboxes/$ID/exec \
  -H "Authorization: Bearer $BLOODBOX_API_KEY" \
  -d '{"command":"python3 -c \"print(6 * 7)\""}'"#;
    let body = html! {
        section.hero {
            h1 { "Run code you don't trust on a server you own" }
            p.lead {
                "bloodbox gives each AI agent its own Linux microVM. Start one, run commands in it, "
                "then throw it away."
            }
            p.actions {
                a.button href=(REPOSITORY) { "Get it on GitHub" }
                a href="/app" { "Open the control panel" }
            }
        }
        pre.example { code { (example) } }
        section.features {
            div {
                h2 { "Its own kernel" }
                p { "On a server with KVM, every sandbox is a Firecracker microVM, not a container on a shared kernel." }
            }
            div {
                h2 { "A closed network" }
                p { "Sandboxes never reach your server, each other or your private network. You can limit them to a few websites, too." }
            }
            div {
                h2 { "See it running" }
                p { "Open a terminal in your browser, or share a web server from a sandbox with a link." }
            }
            div {
                h2 { "Pause, save and fork" }
                p { "On a server with KVM, save a sandbox with its running programs, continue it later, or start copies." }
            }
            div {
                h2 { "More from one server" }
                p { "Idle sandboxes use little memory, so bloodbox can promise more than the server has." }
            }
        }
        p.small { "bloodbox is an experiment. Don't use it for anything that matters yet." }
    };
    page(
        "bloodbox: self-hosted sandboxes for AI agents",
        false,
        &body,
    )
}

fn login_form(problem: Option<&str>) -> Html {
    let body = html! {
        section.narrow {
            h1 { "Sign in" }
            @if let Some(problem) = problem { p.notice role="alert" { (problem) } }
            form.stack method="post" action="/login" {
                label for="key" { "API key" }
                input #key type="password" name="key" required autofocus autocomplete="current-password";
                p.small { "The value of " code { "BLOODBOX_API_KEY" } " on your server." }
                button { "Sign in" }
            }
        }
    };
    page("Sign in · bloodbox", false, &body)
}

async fn login_page() -> Html {
    login_form(None)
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
        let form = login_form(Some("That key isn't right."));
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

fn badge(state: SandboxState) -> Html {
    let state = state.as_str();
    html! { span class={ "badge " (state) } { (state) } }
}

fn display_name(sandbox: &Sandbox) -> &str {
    name_or_id(&sandbox.name, &sandbox.id)
}

fn name_or_id<'a>(name: &'a str, id: &'a str) -> &'a str {
    if name.is_empty() {
        &id[..id.len().min(8)]
    } else {
        name
    }
}

/// `2026-12-28T09:30:00Z` as `2026-12-28 09:30 UTC`.
fn time(timestamp: &str) -> Html {
    let short = timestamp.get(..16).unwrap_or(timestamp).replace('T', " ");
    html! {
        @if timestamp.is_empty() { "never" } @else { time datetime=(timestamp) { (short) " UTC" } }
    }
}

fn usage(info: &ServerInfo) -> Html {
    let (used, limits) = (&info.used, &info.limits);
    let rows = [
        ("Sandboxes", used.sandboxes, limits.max_sandboxes, ""),
        ("CPUs promised", used.cpus, limits.cpus, ""),
        ("Memory promised", used.memory_mb, limits.memory_mb, " MB"),
        ("Paused and saved", used.saved, limits.max_saved, ""),
    ];
    let shown = if info.can_save { 4 } else { 3 };
    html! {
        section.usage aria-label="Server use" {
            @for (label, used, limit, unit) in rows.into_iter().take(shown) {
                div {
                    span { (label) }
                    strong { (used) " of " (limit) (unit) }
                    progress max=(limit) value=(used) aria-label=(label) {}
                }
            }
        }
    }
}

async fn overview<O: Orchestrator>(State(web): Site<O>) -> Result<Html, WebError> {
    let info = web.sandboxes.info().await?;
    let all = web.sandboxes.list().await?;
    let snapshots = web.sandboxes.snapshots().await?;
    let body = html! {
        h1 { "Sandboxes" }
        (usage(&info))
        @if all.is_empty() {
            p.empty { "No sandboxes yet. Create the first one below." }
        } @else {
            div.scroll { table {
                thead { tr { th { "Name" } th { "State" } th { "Size" } th { "Image" } th { "Expires" } } }
                tbody {
                    @for found in &all {
                        tr {
                            td { a href={ "/app/sandboxes/" (found.id) } { (display_name(found)) } }
                            td { (badge(found.state)) }
                            td { (found.cpus) " CPU, " (found.memory_mb) " MB" }
                            td { (found.image) }
                            td { (time(&found.expires_at)) }
                        }
                    }
                }
            } }
        }
        @if !snapshots.is_empty() { (snapshot_list(&snapshots)) }
        section.card {
            h2 { "New sandbox" }
            form.grid method="post" action="/app" {
                label { "Name (optional)"
                    input name="name" maxlength="40" pattern="[a-z0-9\\-]*" placeholder="my-agent"
                        title="Lowercase letters, digits and hyphens";
                }
                label { "Image"
                    select name="image" {
                        @for image in &info.images { option selected[image == "default"] { (image) } }
                    }
                }
                label { "CPUs" input type="number" name="cpus" value="1" min="1" max="8" required; }
                label { "Memory in MB"
                    input type="number" name="memory_mb" value="512" min="128" max="16384" required;
                }
                label { "Minutes until it's deleted"
                    input type="number" name="timeout_minutes" value=(DEFAULT_TIMEOUT_MINUTES)
                        min="1" max=(MAX_TIMEOUT_MINUTES) required;
                }
                label { "Internet access"
                    select name="internet" {
                        option value="on" { "Everything" }
                        @if info.can_filter { option value="some" { "Only the hosts below" } }
                        option value="off" { "None" }
                    }
                }
                @if info.can_filter {
                    label { "Hosts, one per line"
                        textarea name="allow_hosts" rows="2" placeholder="*.pypi.org" spellcheck="false" {}
                    }
                }
                button { "Create sandbox" }
            }
        }
    };
    Ok(page("Sandboxes · bloodbox", true, &body))
}

fn snapshot_list(all: &[Snapshot]) -> Html {
    html! {
        h2 { "Snapshots" }
        div.scroll { table {
            thead { tr { th { "Name" } th { "Size" } th { "Image" } th { "Saved" } th { "" } } }
            tbody {
                @for found in all {
                    @let name = name_or_id(&found.name, &found.id);
                    @let path = format!("/app/snapshots/{}", found.id);
                    tr {
                        td { (name) }
                        td { (found.cpus) " CPU, " (found.memory_mb) " MB" }
                        td { (found.image) }
                        td { (time(&found.created_at)) }
                        td.buttons {
                            form method="post" action={ (path) "/start" } {
                                button.quiet aria-label={ "Start a sandbox from " (name) } { "Start" }
                            }
                            form method="post" action={ (path) "/delete" } {
                                button.danger aria-label={ "Delete snapshot " (name) } { "Delete" }
                            }
                        }
                    }
                }
            }
        } }
    }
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
    };
    let made = web.sandboxes.create(new).await?;
    Ok(Redirect::to(&format!("/app/sandboxes/{}", made.id)))
}

/// Pausing, saving and forking a running sandbox.
fn save_card(path: &str) -> Html {
    html! {
        section.card {
            h2 { "Pause, save or copy" }
            form.row method="post" action={ (path) "/pause" } {
                button.quiet { "Pause" }
                span.small { "Frees its CPUs and memory. Its programs continue when you resume it." }
            }
            form.row method="post" action={ (path) "/snapshot" } {
                label for="snapshot-name" { "Snapshot name" }
                input #snapshot-name name="name" maxlength="40" pattern="[a-z0-9\\-]*"
                    placeholder="ready-to-work" title="Lowercase letters, digits and hyphens";
                button.quiet { "Save snapshot" }
            }
            form.row method="post" action={ (path) "/fork" } {
                label for="count" { "Copies" }
                input #count type="number" name="count" value="1" min="1" required;
                button.quiet { "Fork" }
            }
        }
    }
}

/// What the page of a running sandbox shows about its inside.
#[derive(Default)]
struct Inside {
    processes: Vec<Process>,
    /// Port numbers and their links.
    ports: Vec<(u16, String)>,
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

fn process_card(path: &str, all: &[Process]) -> Html {
    html! {
        section.card {
            h2 { "Background programs" }
            @if !all.is_empty() {
                ul.plain {
                    @for program in all {
                        li {
                            a href={ (path) "/processes/" (program.id) } { code { (program.command) } }
                            " " (process_state(program))
                        }
                    }
                }
            }
            form.row method="post" action={ (path) "/processes" } {
                label for="program" { "Start one" }
                input #program name="command" required placeholder="python3 -m http.server 8000";
                button.quiet { "Start" }
            }
        }
    }
}

fn process_state(program: &Process) -> Html {
    html! {
        @if program.running { span.badge.running { "running" } }
        @else if let Some(code) = program.exit_code { span.badge { "ended with exit code " (code) } }
        @else { span.badge { "killed" } }
    }
}

fn port_card(path: &str, ports: &[(u16, String)]) -> Html {
    html! {
        section.card {
            h2 { "Share a web server" }
            p.small { "Anyone with the link can open it, until you remove it." }
            @if !ports.is_empty() {
                ul.plain {
                    @for (port, url) in ports {
                        li.row {
                            "Port " (port) ": "
                            a href=(url) target="_blank" rel="noopener noreferrer" { (url) }
                            form method="post" action={ (path) "/ports/" (port) "/delete" } {
                                button.quiet aria-label={ "Remove the link to port " (port) } { "Remove" }
                            }
                        }
                    }
                }
            }
            form.row method="post" action={ (path) "/ports" } {
                label for="port" { "Port" }
                input #port type="number" name="port" min="1" max="65535" required placeholder="8000";
                button.quiet { "Make a link" }
            }
        }
    }
}

fn sandbox_page(
    found: &Sandbox,
    inside: &Inside,
    can_save: bool,
    command: &str,
    result: Option<&CommandResult>,
) -> Html {
    let path = format!("/app/sandboxes/{}", found.id);
    let body = html! {
        p { a href="/app" { "← All sandboxes" } }
        div.title { h1 { (display_name(found)) } (badge(found.state)) }
        @if !found.reason.is_empty() { p.notice { (found.reason) } }
        dl {
            dt { "ID" } dd { code { (found.id) } }
            dt { "Size" } dd { (found.cpus) " CPU, " (found.memory_mb) " MB" }
            dt { "Image" } dd { (found.image) }
            dt { "Internet" } dd {
                @if found.internet { "Everything" }
                @else if found.allow_hosts.is_empty() { "None" }
                @else { "Only " (found.allow_hosts.join(", ")) }
            }
            @if !found.secrets.is_empty() {
                dt { "Secrets for" }
                dd { @for secret in &found.secrets { (secret.host) " (" (secret.header) ") " } }
            }
            dt { "Created" } dd { (time(&found.created_at)) }
            dt { "Expires" } dd { (time(&found.expires_at)) }
        }
        // Shown even if the sandbox expired while the command finished.
        @if let Some(result) = result {
            section.card { h2 { "Result" } (output(result)) }
        }
        @if found.state == SandboxState::Running {
            section.card {
                h2 { "Run a command" }
                form.stack method="post" action=(path) {
                    label for="command" { "Command" }
                    textarea #command name="command" rows="3" required spellcheck="false" { (command) }
                    button { "Run" }
                }
                p { a href={ (path) "/terminal" } { "Open a terminal" } }
            }
            (process_card(&path, &inside.processes))
            (port_card(&path, &inside.ports))
            section.card {
                h2 { "Download a file" }
                form.row method="get" action={ (path) "/file" } {
                    label for="path" { "Path" }
                    input #path name="path" required pattern="/.*" placeholder="/work/result.txt"
                        title="Starts with /";
                    button.quiet { "Download" }
                }
            }
            section.card {
                h2 { "Keep it at least" }
                form.row method="post" action={ (path) "/extend" } {
                    label for="minutes" { "Minutes from now" }
                    input #minutes type="number" name="timeout_minutes" value=(DEFAULT_TIMEOUT_MINUTES)
                        min="1" max=(MAX_TIMEOUT_MINUTES) required;
                    button.quiet { "Extend" }
                }
            }
            @if can_save { (save_card(&path)) }
        }
        @if found.state == SandboxState::Paused {
            section.card {
                h2 { "Paused" }
                p { "Everything is saved, and its programs continue when you resume it." }
                form.row method="post" action={ (path) "/resume" } {
                    label for="minutes" { "Minutes until it's deleted" }
                    input #minutes type="number" name="timeout_minutes" value=(DEFAULT_TIMEOUT_MINUTES)
                        min="1" max=(MAX_TIMEOUT_MINUTES) required;
                    button { "Resume" }
                }
            }
        }
        form method="post" action={ (path) "/delete" } {
            button.danger { "Delete sandbox" }
            p.small { "This deletes its files too, and can't be undone." }
        }
    };
    page(&format!("{} · bloodbox", display_name(found)), true, &body)
}

fn output(result: &CommandResult) -> Html {
    html! {
        div.output role="status" {
            p {
                @if result.timed_out { "Stopped: it took too long." }
                @else if let Some(code) = result.exit_code { "Exit code " (code) }
                @else { "The command was killed." }
                @if result.truncated { " Some output was cut off." }
            }
            @if !result.stdout.is_empty() { pre { (result.stdout) } }
            @if !result.stderr.is_empty() { h3 { "Errors" } pre { (result.stderr) } }
            @if result.stdout.is_empty() && result.stderr.is_empty() { p.small { "No output." } }
        }
    }
}

async fn sandbox<O: Orchestrator>(State(web): Site<O>, id: Id) -> Result<Html, WebError> {
    let Path(id) = id?;
    let found = web.sandboxes.get(&id).await?;
    let inside = web.inside(&found).await?;
    let can_save = web.sandboxes.can_save();
    Ok(sandbox_page(&found, &inside, can_save, "", None))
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
    Ok(sandbox_page(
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
    let body = html! {
        p { a href={ "/app/sandboxes/" (id) } { "← " (display_name(&found)) } }
        div #terminal {}
        noscript { p.notice { "The terminal needs JavaScript." } }
        link rel="stylesheet" href="/xterm.css";
        script src="/xterm.js" {}
        script src="/addon-fit.js" {}
        script src="/terminal.js" {}
    };
    let title = format!("Terminal of {} · bloodbox", display_name(&found));
    let policy = [(header::CONTENT_SECURITY_POLICY, TERMINAL_POLICY)];
    Ok((policy, page(&title, true, &body)).into_response())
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
    let body = html! {
        p { a href={ "/app/sandboxes/" (id) } { "← " (display_name(&found)) } }
        h1 { code { (shown.process.command) } }
        p { (process_state(&shown.process)) }
        div.output { @if shown.output.is_empty() { p.small { "No output yet." } } @else { pre { (shown.output) } } }
        p.row {
            a.button.quiet href="" { "Show new output" }
        }
        @if shown.process.running {
            form method="post" action={ "/app/sandboxes/" (id) "/processes/" (process) "/stop" } {
                button.danger { "Stop" }
            }
        }
    };
    Ok(page("Background program · bloodbox", true, &body))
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
        for (url, host) in [
            ("https://box.test:443", "box.test"),
            ("http://box.test:80", "box.test"),
            ("https://box.test:8443", "box.test:8443"),
        ] {
            let parsed = url.parse::<PublicUrl>().map(|url| url.host);
            assert_eq!(parsed.as_deref(), Ok(host));
        }
        for bad in [
            "box.example.com",
            "ftp://box",
            "https://",
            "https://a/b",
            "https://a@b",
            "https://a:b",
            "https://a:0",
            "https://:443",
            "https://a:99999",
        ] {
            assert!(bad.parse::<PublicUrl>().is_err(), "{bad}");
        }
    }
}
