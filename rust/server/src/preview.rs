//! Shows web servers that run in sandboxes, each on an address of its own.
//!
//! The first part of the address is a secret token, so only people who got the link can open it. These
//! pages are made by code that isn't trusted. They never share an address with the control panel, so a
//! browser keeps them apart.

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::http::{StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use hyper::client::conn::http1;
use hyper::upgrade;
use hyper_util::rt::TokioIo;
use tokio::io::copy_bidirectional;

use crate::orchestrator::Orchestrator;
use crate::sandboxes::{Error, Sandboxes};
use crate::web::PublicUrl;

/// These only concern one connection, so a proxy must not pass them on.
const HOP_BY_HOP: [HeaderName; 7] = [
    header::CONNECTION,
    header::PROXY_AUTHENTICATE,
    header::PROXY_AUTHORIZATION,
    header::TE,
    header::TRAILER,
    header::TRANSFER_ENCODING,
    header::UPGRADE,
];

struct Previews<O> {
    sandboxes: Sandboxes<O>,
    url: PublicUrl,
}

impl<O> Clone for Previews<O> {
    fn clone(&self) -> Self {
        Self {
            sandboxes: self.sandboxes.clone(),
            url: self.url.clone(),
        }
    }
}

/// Answers requests for preview addresses, and passes all others on to `app`.
pub fn attach<O: Orchestrator>(app: Router, sandboxes: Sandboxes<O>, url: PublicUrl) -> Router {
    let previews = Previews { sandboxes, url };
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
    let mut response = program.send_request(request).await.map_err(unreachable)?;
    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        let program = upgrade::on(&mut response);
        tokio::spawn(async move {
            if let (Ok(client), Ok(program)) = tokio::join!(client, program) {
                let (mut client, mut program) = (TokioIo::new(client), TokioIo::new(program));
                let _ = copy_bidirectional(&mut client, &mut program).await;
            }
        });
    } else {
        remove_hop_by_hop(response.headers_mut());
    }
    // The address is a secret, so it shouldn't reach the websites that this page links to.
    response
        .headers_mut()
        .entry(header::REFERRER_POLICY)
        .or_insert(HeaderValue::from_static("same-origin"));
    Ok(response.map(Body::new))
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

fn remove_hop_by_hop(headers: &mut HeaderMap) {
    // `Connection` can name more of them.
    let named: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| name.trim().parse().ok())
        .collect();
    for name in HOP_BY_HOP.iter().chain(&named) {
        headers.remove(name);
    }
    headers.remove("keep-alive");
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
