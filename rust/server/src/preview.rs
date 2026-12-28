//! Shows web servers that run in sandboxes, each on an address of its own.
//!
//! The first part of the address is a secret token, so only people who got the link can open it. These
//! pages are made by code that isn't trusted. They never share an address with the control panel, so a
//! browser keeps them apart.

use std::collections::HashMap;
use std::future::ready;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::{self, HeaderMap, HeaderValue};
use axum::http::{StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use futures_util::{StreamExt, stream};
use hyper::body::Body as _;
use hyper::client::conn::http1;
use hyper::upgrade;
use hyper_util::rt::TokioIo;
use tokio::io::copy_bidirectional;
use tokio::time::{sleep, timeout};

use crate::http::remove_hop_by_hop;
use crate::orchestrator::Orchestrator;
use crate::public_url::PublicUrl;
use crate::sandboxes::{Error, Sandboxes};

/// Each link can be used by this many connections at once, so one visitor can't use up the server.
const MAX_CONNECTIONS: usize = 64;
/// How long a program may take to start answering.
const ANSWER_TIMEOUT: Duration = Duration::from_mins(2);
/// The same, if the request has a body that has to arrive first.
const UPLOAD_TIMEOUT: Duration = Duration::from_mins(30);
/// How often an open connection checks that its link still exists.
const CHECK_LINK: Duration = Duration::from_secs(5);

struct Previews<O> {
    sandboxes: Sandboxes<O>,
    url: PublicUrl,
    open: Arc<Mutex<HashMap<String, usize>>>,
}

/// Counts one connection of a link until it's dropped.
struct Open {
    all: Arc<Mutex<HashMap<String, usize>>>,
    token: String,
}

impl Open {
    /// Returns `None` if the link has too many.
    fn new(all: &Arc<Mutex<HashMap<String, usize>>>, token: &str) -> Option<Self> {
        let mut counts = all.lock().unwrap_or_else(PoisonError::into_inner);
        let count = counts.entry(token.to_owned()).or_default();
        if *count == MAX_CONNECTIONS {
            return None;
        }
        *count += 1;
        Some(Self {
            all: Arc::clone(all),
            token: token.to_owned(),
        })
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        let mut counts = self.all.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = counts.get_mut(&self.token) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.token);
            }
        }
    }
}

impl<O> Clone for Previews<O> {
    fn clone(&self) -> Self {
        Self {
            sandboxes: self.sandboxes.clone(),
            url: self.url.clone(),
            open: Arc::clone(&self.open),
        }
    }
}

/// Answers requests for preview addresses, and passes all others on to `app`.
pub fn attach<O: Orchestrator>(app: Router, sandboxes: Sandboxes<O>, url: PublicUrl) -> Router {
    let previews = Previews {
        sandboxes,
        url,
        open: Arc::default(),
    };
    app.layer(middleware::from_fn_with_state(previews, choose))
}

/// The link for a token.
#[must_use]
pub fn link(url: &PublicUrl, token: &str) -> String {
    let scheme = if url.https { "https" } else { "http" };
    format!("{scheme}://{token}.{}", url.host)
}

async fn choose<O: Orchestrator>(
    State(previews): State<Previews<O>>,
    request: Request,
    next: Next,
) -> Response {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let Some(token) = token(&host, &previews.url.host) else {
        return next.run(request).await;
    };
    match show(&previews, token, &host, request).await {
        Ok(response) => response,
        Err((status, message)) => (status, message + "\n").into_response(),
    }
}

/// Returns `None` if this isn't a preview address. The port doesn't matter, because an SSH tunnel can use
/// another one.
fn token<'a>(host: &'a str, preview_host: &str) -> Option<&'a str> {
    let name = |host: &'a str| host.split(':').next().unwrap_or(host);
    let domain = preview_host.split(':').next()?;
    let host = name(host);
    let at = host.len().checked_sub(domain.len())?;
    let (token, end) = host.split_at_checked(at)?;
    if !end.eq_ignore_ascii_case(domain) {
        return None;
    }
    // Without a token, it's the domain itself, which has nothing to show.
    if token.is_empty() {
        return Some("");
    }
    token.strip_suffix('.')
}

async fn show<O: Orchestrator>(
    previews: &Previews<O>,
    token: &str,
    host: &str,
    mut request: Request,
) -> Result<Response, (StatusCode, String)> {
    let shared = previews
        .sandboxes
        .find_port(token)
        .await
        .map_err(|error| problem(&error))?;
    let port = shared.port;
    let open = Open::new(&previews.open, token).ok_or_else(|| {
        let message = "Too many people are using this link right now. Try again soon.".to_owned();
        (StatusCode::SERVICE_UNAVAILABLE, message)
    })?;
    let stream = previews
        .sandboxes
        .connect_port(&shared.sandbox_id, port)
        .await
        .map_err(|error| match error {
            Error::Invalid { .. } => {
                let message = format!("Nothing is listening on port {port} in this sandbox yet.");
                (StatusCode::BAD_GATEWAY, message)
            }
            error => problem(&error),
        })?;
    let unreachable = |error: hyper::Error| {
        let message = format!("The program on port {port} didn't answer correctly: {error}");
        (StatusCode::BAD_GATEWAY, message)
    };
    let (mut program, connection) = http1::handshake::<_, Body>(TokioIo::new(stream))
        .await
        .map_err(unreachable)?;
    tokio::spawn(connection.with_upgrades());

    let client = upgrade::on(&mut request);
    prepare(&mut request, port, host, previews.url.https)?;
    let limit = if request.body().is_end_stream() {
        ANSWER_TIMEOUT
    } else {
        UPLOAD_TIMEOUT
    };
    let mut response = timeout(limit, program.send_request(request))
        .await
        .map_err(|_| {
            let message = format!("The program on port {port} took too long to answer.");
            (StatusCode::GATEWAY_TIMEOUT, message)
        })?
        .map_err(unreachable)?;
    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        let program = upgrade::on(&mut response);
        let (sandboxes, token) = (previews.sandboxes.clone(), token.to_owned());
        tokio::spawn(async move {
            if let (Ok(client), Ok(program)) = tokio::join!(client, program) {
                let (mut client, mut program) = (TokioIo::new(client), TokioIo::new(program));
                tokio::select! {
                    _ = copy_bidirectional(&mut client, &mut program) => {}
                    () = removed(&sandboxes, &token) => {}
                }
            }
            drop(open);
        });
        return Ok(response.map(Body::new));
    }
    remove_hop_by_hop(response.headers_mut());
    correct_location(response.headers_mut(), port, &link(&previews.url, token));
    // The address is a secret, so it shouldn't reach the websites that this page links to.
    response
        .headers_mut()
        .entry(header::REFERRER_POLICY)
        .or_insert(HeaderValue::from_static("same-origin"));
    let (sandboxes, token) = (previews.sandboxes.clone(), token.to_owned());
    let was_removed = Arc::new(AtomicBool::new(false));
    let removed = {
        let was_removed = Arc::clone(&was_removed);
        async move {
            removed(&sandboxes, &token).await;
            was_removed.store(true, Ordering::Relaxed);
        }
    };
    // Half a download must not look like a whole one.
    let end = stream::once(async move {
        let error = || Err(axum::Error::new(io::Error::other("the link was removed")));
        was_removed.load(Ordering::Relaxed).then(error)
    })
    .filter_map(ready);
    // The connection counts until the whole answer was sent.
    Ok(response.map(|body| {
        let parts = Body::new(body).into_data_stream().map(move |part| {
            let _still_open = &open;
            part
        });
        Body::from_stream(parts.take_until(removed).chain(end))
    }))
}

/// Returns once the link doesn't exist anymore.
async fn removed<O: Orchestrator>(sandboxes: &Sandboxes<O>, token: &str) {
    loop {
        sleep(CHECK_LINK).await;
        if matches!(sandboxes.find_port(token).await, Err(Error::NotFound(_))) {
            return;
        }
    }
}

/// Programs think that they are on `localhost`, so they may send the browser there.
fn correct_location(headers: &mut HeaderMap, port: u16, link: &str) {
    let Some(location) = headers
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
    else {
        return;
    };
    for local in ["localhost", "127.0.0.1"] {
        let rest = location.strip_prefix(&format!("http://{local}:{port}"));
        if let Some(rest) = rest.filter(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#']))
            && let Ok(corrected) = HeaderValue::from_str(&format!("{link}{rest}"))
        {
            headers.insert(header::LOCATION, corrected);
            return;
        }
    }
}

/// Makes the request look like it comes from inside the sandbox. Many development servers refuse other
/// host names.
fn prepare(
    request: &mut Request,
    port: u16,
    host: &str,
    https: bool,
) -> Result<(), (StatusCode, String)> {
    let bad = || {
        (
            StatusCode::BAD_REQUEST,
            "This request isn't valid.".to_owned(),
        )
    };
    let path = request
        .uri()
        .path_and_query()
        .map_or("/", |path| path.as_str());
    *request.uri_mut() = path.parse::<Uri>().map_err(|_| bad())?;
    let headers = request.headers_mut();
    let upgrade = headers.get(header::UPGRADE).cloned();
    remove_hop_by_hop(headers);
    if let Some(upgrade) = upgrade {
        headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        headers.insert(header::UPGRADE, upgrade);
    }
    let local = format!("localhost:{port}");
    for (name, value) in [
        ("host", local.as_str()),
        ("x-forwarded-host", host),
        ("x-forwarded-proto", if https { "https" } else { "http" }),
    ] {
        headers.insert(name, HeaderValue::from_str(value).map_err(|_| bad())?);
    }
    Ok(())
}

fn problem(error: &Error) -> (StatusCode, String) {
    if let Error::Internal(cause) = error {
        eprintln!("bloodbox: {cause}");
    }
    let status = match error {
        // Nobody can fix this by changing the request.
        Error::Conflict { .. } => StatusCode::SERVICE_UNAVAILABLE,
        _ => error.status(),
    };
    (status, error.public_message())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_so_many_connections_per_link() {
        let all = Arc::default();
        let mut open: Vec<_> = (0..MAX_CONNECTIONS).map(|_| Open::new(&all, "a")).collect();
        assert!(open.iter().all(Option::is_some));
        assert!(Open::new(&all, "a").is_none());
        assert!(Open::new(&all, "b").is_some());
        open.pop();
        assert!(Open::new(&all, "a").is_some());
        open.clear();
        assert!(all.lock().is_ok_and(|counts| counts.is_empty()));
    }

    #[test]
    fn redirects_to_localhost_lead_back_to_the_link() {
        for (from, to) in [
            ("http://localhost:8000/login?a", "https://t.test/login?a"),
            ("http://127.0.0.1:8000", "https://t.test"),
            ("http://localhost:80001/", "http://localhost:80001/"),
            ("http://localhost:9000/", "http://localhost:9000/"),
            ("/login", "/login"),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header::LOCATION, HeaderValue::from_static(from));
            correct_location(&mut headers, 8000, "https://t.test");
            assert_eq!(headers[header::LOCATION], to);
        }
    }

    #[test]
    fn only_preview_addresses_have_a_token() {
        let domain = "preview.example.com";
        for (host, wanted) in [
            ("abc.preview.example.com", Some("abc")),
            ("abc.PREVIEW.example.com:8443", Some("abc")),
            ("preview.example.com", Some("")),
            ("example.com", None),
            ("panel.example.com", None),
            ("evilpreview.example.com", None),
            ("abc.preview.example.com.evil.test", None),
            ("é.com", None),
            ("", None),
        ] {
            assert_eq!(token(host, domain), wanted, "{host}");
        }
        assert_eq!(
            token("abc.preview.localhost:9", "preview.localhost:8080"),
            Some("abc")
        );
    }
}
