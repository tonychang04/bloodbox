//! The only way out for a sandbox whose internet access is limited to some hosts.
//!
//! Such a sandbox has no network device. Its programs use a proxy on `127.0.0.1:3128` in the sandbox,
//! which the agent connects to this one, outside. It also adds secrets to requests, so programs can use an
//! API without ever seeing the key: `http://127.0.0.1:3128/api.example.com/v1/x` becomes
//! `https://api.example.com/v1/x` with the secret header.

use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use axum::body::Body;
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::http::{Method, Request, Response, StatusCode, Uri};
use hyper::body::Incoming;
use hyper::client::conn::http1 as client;
use hyper::server::conn::http1 as server;
use hyper::service::service_fn;
use hyper::upgrade;
use hyper_util::rt::{TokioIo, TokioTimer};
use rustls::pki_types::ServerName;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf, copy_bidirectional};
use tokio::net::{TcpSocket, TcpStream, UnixListener, lookup_host};
use tokio::sync::Semaphore;
use tokio::time::{Instant, Sleep, sleep, timeout};
use tokio_rustls::TlsConnector;
use tokio_util::sync::CancellationToken;

use crate::http::remove_hop_by_hop;
use crate::sandboxes::{Error, invalid};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a program may take to send the start of a request.
const HEADER_TIMEOUT: Duration = Duration::from_secs(30);
/// For each sandbox.
const MAX_CONNECTIONS: usize = 128;
/// Both ways together. The same as one direction of a network device.
const BYTES_PER_SECOND: u64 = 50 * 1024 * 1024;
const BURST: Duration = Duration::from_secs(1);
/// For all sandboxes together. A lookup keeps one of Tokio's threads busy until it ends, even if nobody waits
/// for it anymore, and the database needs those threads too.
static LOOKUPS: Semaphore = Semaphore::const_new(32);
const MAX_HOSTS: usize = 100;
const MAX_SECRETS: usize = 20;
const MAX_VALUE_LEN: usize = 8 * 1024;
/// The same ports that the firewall blocks for other sandboxes.
const MAIL_PORTS: [u16; 3] = [25, 465, 587];

/// A header that is added to requests for one host. The value never leaves the server.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Secret {
    pub host: String,
    pub header: String,
    #[serde(skip_serializing, default)]
    pub value: String,
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Secret({}: {})", self.host, self.header)
    }
}

/// What a sandbox may reach through the proxy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rules {
    /// Names like `example.com`, or `*.example.com` for everything below it.
    pub allow_hosts: Vec<String>,
    pub secrets: Vec<Secret>,
}

impl Rules {
    /// # Errors
    /// Fails if a host, header or value can't be used, or if there are too many.
    pub fn validate(&self) -> Result<(), Error> {
        if self.allow_hosts.len() > MAX_HOSTS {
            let message = format!("allow_hosts can have at most {MAX_HOSTS} hosts");
            return Err(invalid("invalid_host", message));
        }
        for host in &self.allow_hosts {
            check_name(host.strip_prefix("*.").unwrap_or(host))?;
        }
        if self.secrets.len() > MAX_SECRETS {
            let message = format!("there can be at most {MAX_SECRETS} secrets");
            return Err(invalid("invalid_secret", message));
        }
        for secret in &self.secrets {
            check_name(&secret.host)?;
            let header: Result<HeaderName, _> = secret.header.parse();
            // These would change what the request means.
            let reserved = [
                "host",
                "content-length",
                "transfer-encoding",
                "connection",
                "upgrade",
                "te",
                "trailer",
                "expect",
            ];
            let usable = header.is_ok_and(|header| !reserved.contains(&header.as_str()))
                && !secret.value.is_empty()
                && secret.value.len() <= MAX_VALUE_LEN
                && HeaderValue::from_str(&secret.value).is_ok();
            if !usable {
                let message = format!(
                    "the secret for {} needs a header name and a value that fits in a header",
                    secret.host
                );
                return Err(invalid("invalid_secret", message));
            }
        }
        Ok(())
    }

    fn allows(&self, host: &str) -> bool {
        self.allow_hosts.iter().any(|allowed| {
            allowed.strip_prefix('*').map_or_else(
                || host == allowed,
                // What's left starts with a dot, so `*.a.com` doesn't match `evila.com` or `a.com`.
                |end| host.len() > end.len() && host.ends_with(end),
            )
        })
    }
}

fn check_name(host: &str) -> Result<(), Error> {
    let good_part = |part: &str| {
        (1..=63).contains(&part.len())
            && !part.starts_with('-')
            && !part.ends_with('-')
            && part
                .bytes()
                .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
    };
    // The last part of an IP address is a number, and that of a name never is.
    let last = host.rsplit('.').next().unwrap_or_default();
    let is_name = host.len() <= 253
        && host.contains('.')
        && host.split('.').all(good_part)
        && last.bytes().any(|byte| byte.is_ascii_lowercase());
    if is_name {
        Ok(())
    } else {
        let message =
            format!("{host:?} isn't a lowercase host name like example.com or *.example.com");
        Err(invalid("invalid_host", message))
    }
}

/// Answers the connections of one sandbox. Dropping this ends all of them.
pub(crate) async fn serve(listener: UnixListener, rules: Rules) {
    let ending = CancellationToken::new();
    let _end_all = ending.clone().drop_guard();
    let sandbox = Arc::new(Sandbox {
        rules,
        ending: ending.clone(),
        budget: Arc::default(),
    });
    let free = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let Ok(permit) = free.clone().acquire_owned().await else {
            return;
        };
        let Ok((stream, _)) = listener.accept().await else {
            // Usually too many open files. Trying again at once would keep a CPU busy.
            sleep(Duration::from_millis(100)).await;
            continue;
        };
        let (sandbox, ending) = (sandbox.clone(), ending.clone());
        tokio::spawn(async move {
            // Kept until a tunnel ends, too.
            let permit = Arc::new(permit);
            let answer = service_fn(|request| {
                let (sandbox, permit) = (sandbox.clone(), permit.clone());
                async move {
                    let response = answer(&sandbox, request, permit).await;
                    Ok::<_, std::convert::Infallible>(
                        response.unwrap_or_else(Refusal::into_response),
                    )
                }
            });
            let serving = server::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(HEADER_TIMEOUT)
                .serve_connection(TokioIo::new(stream), answer)
                .with_upgrades();
            let _ = ending.run_until_cancelled(serving).await;
        });
    }
}

/// What all connections of one sandbox share.
struct Sandbox {
    rules: Rules,
    ending: CancellationToken,
    budget: Arc<Budget>,
}

/// Limits how much a sandbox can send and receive, like the network device of other sandboxes.
#[derive(Default)]
struct Budget(Mutex<Option<Instant>>);

impl Budget {
    /// Counts bytes that were moved, and returns when the next ones may follow.
    fn spend(&self, bytes: usize) -> Instant {
        let now = Instant::now();
        let cost = Duration::from_nanos(bytes as u64 * 1_000_000_000 / BYTES_PER_SECOND);
        let mut paid = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // Unused time adds up to one second, so short bursts are fast.
        let start = paid.map_or(now, |paid| paid.max(now));
        *paid = Some(start + cost);
        (start + cost).checked_sub(BURST).unwrap_or(now)
    }
}

/// A connection to the outside that keeps to the budget.
struct Limited<S> {
    inner: S,
    budget: Arc<Budget>,
    wait: Pin<Box<Sleep>>,
}

impl<S> Limited<S> {
    fn new(inner: S, budget: &Arc<Budget>) -> Self {
        Self {
            inner,
            budget: Arc::clone(budget),
            wait: Box::pin(sleep(Duration::ZERO)),
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Limited<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        ready!(self.wait.as_mut().poll(context));
        let before = buffer.filled().len();
        ready!(Pin::new(&mut self.inner).poll_read(context, buffer))?;
        let next = self.budget.spend(buffer.filled().len() - before);
        self.wait.as_mut().reset(next);
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Limited<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        ready!(self.wait.as_mut().poll(context));
        let count = ready!(Pin::new(&mut self.inner).poll_write(context, bytes))?;
        let next = self.budget.spend(count);
        self.wait.as_mut().reset(next);
        Poll::Ready(Ok(count))
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(context)
    }
}

/// Why the proxy refuses a request. Programs in the sandbox can see this.
#[derive(Debug)]
struct Refusal(StatusCode, String);

impl Refusal {
    fn into_response(self) -> Response<Body> {
        let mut response = Response::new(Body::from(format!("bloodbox: {}\n", self.1)));
        *response.status_mut() = self.0;
        response
    }
}

fn not_allowed(host: &str) -> Refusal {
    let message = format!("this sandbox isn't allowed to reach {host}");
    Refusal(StatusCode::FORBIDDEN, message)
}

fn unreachable(host: &str, error: impl fmt::Display) -> Refusal {
    Refusal(
        StatusCode::BAD_GATEWAY,
        format!("could not reach {host}: {error}"),
    )
}

fn bad_request() -> Refusal {
    Refusal(
        StatusCode::BAD_REQUEST,
        "the proxy doesn't understand this request".into(),
    )
}

async fn answer(
    sandbox: &Sandbox,
    mut request: Request<Incoming>,
    permit: impl Send + 'static,
) -> Result<Response<Body>, Refusal> {
    let Sandbox {
        rules,
        ending,
        budget,
    } = sandbox;
    let uri = request.uri().clone();
    // Refuses names with a password in front or a port that isn't a number.
    if let Some(authority) = uri.authority() {
        let port = uri
            .port_u16()
            .map_or(String::new(), |port| format!(":{port}"));
        if authority.as_str() != format!("{}{port}", authority.host()) {
            return Err(bad_request());
        }
    }
    if request.method() == Method::CONNECT {
        let host = uri.host().ok_or_else(bad_request)?.to_ascii_lowercase();
        let port = uri.port_u16().ok_or_else(bad_request)?;
        if !rules.allows(&host) {
            return Err(not_allowed(&host));
        }
        let mut outside = Limited::new(connect(&host, port).await?, budget);
        let ending = ending.clone();
        let inside = upgrade::on(&mut request);
        tokio::spawn(async move {
            if let Ok(inside) = inside.await {
                let mut inside = TokioIo::new(inside);
                let tunnel = copy_bidirectional(&mut inside, &mut outside);
                let _ = ending.run_until_cancelled(tunnel).await;
            }
            drop(permit);
        });
        return Ok(Response::new(Body::empty()));
    }
    if let Some(host) = uri.host() {
        let host = host.to_ascii_lowercase();
        if uri.scheme_str() != Some("http") {
            return Err(bad_request());
        }
        if !rules.allows(&host) {
            return Err(not_allowed(&host));
        }
        let port = uri.port_u16().unwrap_or(80);
        let path = uri.path_and_query().map_or("/", |path| path.as_str());
        let authority = uri.authority().ok_or_else(bad_request)?.as_str();
        prepare(&mut request, path, authority)?;
        let outside = Limited::new(connect(&host, port).await?, budget);
        return forward(outside, &host, request).await;
    }

    // `/api.example.com/v1/x`
    let path = uri.path_and_query().map_or("", |path| path.as_str());
    let path = path.strip_prefix('/').ok_or_else(bad_request)?;
    let host = path.split(['/', '?']).next().unwrap_or_default();
    let rest = &path[host.len()..];
    let host = host.to_ascii_lowercase();
    let secrets: Vec<_> = rules
        .secrets
        .iter()
        .filter(|secret| secret.host == host)
        .collect();
    if secrets.is_empty() {
        let message = format!("this sandbox has no secret for {host:?}");
        return Err(Refusal(StatusCode::FORBIDDEN, message));
    }
    let rest = if rest.starts_with('/') {
        rest.to_owned()
    } else {
        format!("/{rest}")
    };
    prepare(&mut request, &rest, &host)?;
    for secret in secrets {
        let name: HeaderName = secret.header.parse().map_err(|_| bad_request())?;
        let mut value = HeaderValue::from_str(&secret.value).map_err(|_| bad_request())?;
        value.set_sensitive(true);
        request.headers_mut().insert(name, value);
    }
    let outside = Limited::new(connect(&host, 443).await?, budget);
    let outside = encrypt(outside, &host)
        .await
        .map_err(|error| unreachable(&host, error))?;
    let mut response = forward(outside, &host, request).await?;
    correct_location(response.headers_mut(), &host);
    Ok(response)
}

/// Keeps redirects on the same host on the path that has the secret.
fn correct_location(headers: &mut HeaderMap, host: &str) {
    let Some(location) = headers
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
    else {
        return;
    };
    let path = match location.strip_prefix(&format!("https://{host}")) {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '?', '#']) => rest,
        // `//b.com` is another host.
        None if location.starts_with('/') && !location.starts_with("//") => location,
        _ => return,
    };
    if let Ok(corrected) = HeaderValue::from_str(&format!("/{host}{path}")) {
        headers.insert(header::LOCATION, corrected);
    }
}

/// Turns a request to the proxy into one for the host itself.
fn prepare(request: &mut Request<Incoming>, path: &str, host: &str) -> Result<(), Refusal> {
    *request.uri_mut() = path.parse::<Uri>().map_err(|_| bad_request())?;
    let headers: &mut HeaderMap = request.headers_mut();
    remove_hop_by_hop(headers);
    let host = HeaderValue::from_str(host).map_err(|_| bad_request())?;
    headers.insert(header::HOST, host);
    Ok(())
}

async fn forward(
    outside: impl AsyncRead + AsyncWrite + Send + Unpin + 'static,
    host: &str,
    request: Request<Incoming>,
) -> Result<Response<Body>, Refusal> {
    let failed = |error: hyper::Error| unreachable(host, error);
    let (mut sender, connection) = client::handshake(TokioIo::new(outside))
        .await
        .map_err(failed)?;
    tokio::spawn(connection);
    let mut response = sender.send_request(request).await.map_err(failed)?;
    remove_hop_by_hop(response.headers_mut());
    Ok(response.map(Body::new))
}

/// Finishes the work even if nobody waits for it anymore, and only then gives the permit back.
async fn finish_with_permit<T: Send + 'static>(
    free: &'static Semaphore,
    work: impl Future<Output = io::Result<T>> + Send + 'static,
) -> io::Result<T> {
    let permit = free.acquire().await.map_err(io::Error::other)?;
    let working = tokio::spawn(async move {
        let _permit = permit;
        work.await
    });
    working.await.map_err(io::Error::other)?
}

/// Looks the host up and connects to it, but never to this server or a private network.
async fn connect(host: &str, port: u16) -> Result<TcpStream, Refusal> {
    if MAIL_PORTS.contains(&port) {
        return Err(not_allowed(&format!("{host}:{port}")));
    }
    let connecting = async {
        let mut last = Refusal(
            StatusCode::FORBIDDEN,
            format!("{host} isn't a public address"),
        );
        let name = (host.to_owned(), port);
        let looking = async { lookup_host(name).await.map(Iterator::collect::<Vec<_>>) };
        let found = finish_with_permit(&LOOKUPS, looking).await;
        for address in found.map_err(|error| unreachable(host, error))? {
            if !is_public(address.ip()) || is_this_machine(address.ip()) {
                continue;
            }
            // This uses the address that was just checked, so the name can't change in between.
            match TcpStream::connect(address).await {
                Ok(stream) => return Ok(stream),
                Err(error) => last = unreachable(host, error),
            }
        }
        Err(last)
    };
    match timeout(CONNECT_TIMEOUT, connecting).await {
        Ok(result) => result,
        Err(_) => Err(unreachable(host, "it took too long")),
    }
}

async fn encrypt(
    stream: Limited<TcpStream>,
    host: &str,
) -> io::Result<tokio_rustls::client::TlsStream<Limited<TcpStream>>> {
    // Reading all certificates takes a while, so this happens only once.
    static CONNECTOR: LazyLock<Result<TlsConnector, rustls::Error>> = LazyLock::new(connector);
    let connector = CONNECTOR.as_ref().map_err(io::Error::other)?;
    let name = ServerName::try_from(host.to_owned()).map_err(io::Error::other)?;
    let connecting = connector.connect(name, stream);
    timeout(CONNECT_TIMEOUT, connecting)
        .await
        .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
}

fn connector() -> Result<TlsConnector, rustls::Error> {
    let roots: rustls::RootCertStore = webpki_roots::TLS_SERVER_ROOTS.iter().cloned().collect();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

/// Only an address of this machine can be used as the start of a connection.
fn is_this_machine(ip: IpAddr) -> bool {
    let socket = if ip.is_ipv4() {
        TcpSocket::new_v4()
    } else {
        TcpSocket::new_v6()
    };
    // If this can't be checked, don't take the risk.
    socket.is_err() || socket.is_ok_and(|socket| socket.bind(SocketAddr::new(ip, 0)).is_ok())
}

/// The same blocks as in `deploy/network.sh`.
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(matches!(a, 0 | 10 | 127 | 224..)
        || (a == 100 && (64..128).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..32).contains(&b))
        || (a == 192 && b == 168)
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (18..20).contains(&b)))
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let [first, second, ..] = ip.segments();
    // Everything public is in 2000::/3. Some of it only wraps IPv4 addresses, or is for examples.
    first & 0xe000 == 0x2000
        && first != 0x2002
        && !(first == 0x2001 && (second == 0 || second == 0xdb8))
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[test]
    fn only_listed_hosts_are_allowed() {
        let rules = Rules {
            allow_hosts: vec!["a.com".into(), "*.b.com".into()],
            secrets: Vec::new(),
        };
        for good in ["a.com", "x.b.com", "x.y.b.com"] {
            assert!(rules.allows(good), "{good}");
        }
        for bad in [
            "b.com",
            "x.a.com",
            "evila.com",
            "evilb.com",
            ".b.com",
            "a.com.evil.com",
            "",
        ] {
            assert!(!rules.allows(bad), "{bad}");
        }
    }

    #[test]
    fn rules_are_checked() {
        let hosts = |host: &str| Rules {
            allow_hosts: vec![host.into()],
            secrets: Vec::new(),
        };
        for good in ["a.com", "*.a-b.co.uk", "xn--bcher-kva.example"] {
            assert!(hosts(good).validate().is_ok(), "{good}");
        }
        for bad in [
            "",
            "*",
            "*.",
            "com",
            "A.com",
            "a..com",
            "-a.com",
            "a.com.",
            "1.2.3.4",
            "a.com:443",
            "a.com/x",
            "*.*.com",
            "é.com",
            "[::1]",
        ] {
            assert!(hosts(bad).validate().is_err(), "{bad}");
        }
        let secret = |header: &str, value: &str| Rules {
            allow_hosts: Vec::new(),
            secrets: vec![Secret {
                host: "a.com".into(),
                header: header.into(),
                value: value.into(),
            }],
        };
        assert!(secret("Authorization", "Bearer x").validate().is_ok());
        for (header, value) in [
            ("Host", "x"),
            ("a b", "x"),
            ("", "x"),
            ("X-Key", ""),
            ("X-Key", "a\r\nb"),
            ("Upgrade", "x"),
        ] {
            assert!(
                secret(header, value).validate().is_err(),
                "{header}: {value}"
            );
        }
    }

    #[test]
    fn a_secret_is_never_shown() -> serde_json::Result<()> {
        let secret = Secret {
            host: "a.com".into(),
            header: "X-Key".into(),
            value: "hunter2".into(),
        };
        assert!(!format!("{secret:?}").contains("hunter2"));
        assert!(!serde_json::to_string(&secret)?.contains("hunter2"));
        Ok(())
    }

    #[test]
    fn private_addresses_are_not_public() {
        for bad in [
            "127.0.0.1",
            "10.1.2.3",
            "100.64.0.1",
            "169.254.169.254",
            "172.30.0.1",
            "192.168.1.1",
            "192.0.0.1",
            "198.19.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fe80::1",
            "fd00::1",
            "::ffff:127.0.0.1",
            "64:ff9b::7f00:1",
            "2002:7f00:1::",
            "2001::1",
            "2001:db8::1",
            "ff02::1",
        ] {
            assert!(!bad.parse().is_ok_and(is_public), "{bad}");
        }
        for good in [
            "1.1.1.1",
            "172.32.0.1",
            "100.128.0.1",
            "192.0.2.1",
            "2606:4700::1111",
        ] {
            assert!(good.parse().is_ok_and(is_public), "{good}");
        }
        assert!(is_this_machine(Ipv4Addr::LOCALHOST.into()));
        assert!(!is_this_machine(Ipv4Addr::new(1, 1, 1, 1).into()));
    }

    async fn ask(rules: Rules, request: &str) -> io::Result<String> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("proxy");
        let proxy = tokio::spawn(serve(UnixListener::bind(&path)?, rules));
        let mut stream = tokio::net::UnixStream::connect(&path).await?;
        stream.write_all(request.as_bytes()).await?;
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await?;
        proxy.abort();
        Ok(answer)
    }

    #[tokio::test]
    async fn everything_else_is_refused() -> io::Result<()> {
        let rules = Rules {
            // This name always leads to 127.0.0.1.
            allow_hosts: vec!["a.localhost".into(), "a.com".into()],
            secrets: vec![Secret {
                host: "a.localhost".into(),
                header: "X-Key".into(),
                value: "hunter2".into(),
            }],
        };
        for (line, status, reason) in [
            ("CONNECT b.com:443", 403, "isn't allowed to reach b.com"),
            ("CONNECT a.com:25", 403, "isn't allowed to reach a.com:25"),
            ("GET http://b.com/", 403, "isn't allowed to reach b.com"),
            (
                "GET http://127.0.0.1/",
                403,
                "isn't allowed to reach 127.0.0.1",
            ),
            ("GET http://b.com@a.com:x/", 400, ""),
            ("GET /a.com/x", 403, "has no secret for"),
            ("GET /", 403, "has no secret for"),
            ("GET //a.localhost/", 403, "has no secret for"),
        ] {
            let request = format!("{line} HTTP/1.1\r\nHost: a.com\r\nConnection: close\r\n\r\n");
            let answer = ask(rules.clone(), &request).await?;
            assert!(
                answer.starts_with(&format!("HTTP/1.1 {status}")),
                "{line}: {answer}"
            );
            assert!(answer.contains(reason), "{line}: {answer}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn redirects_keep_the_secret() {
        for (from, to) in [
            ("/v1/items/", "/a.com/v1/items/"),
            ("https://a.com/x?y", "/a.com/x?y"),
            ("https://a.com.evil.com/", "https://a.com.evil.com/"),
            ("//b.com/x", "//b.com/x"),
            ("https://b.com/", "https://b.com/"),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header::LOCATION, HeaderValue::from_static(from));
            correct_location(&mut headers, "a.com");
            assert_eq!(headers[header::LOCATION], to);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_sandbox_cant_use_all_of_the_bandwidth() -> io::Result<()> {
        let budget = Arc::default();
        let (mut far, near) = tokio::io::duplex(1024 * 1024);
        let mut near = Limited::new(near, &budget);
        let sending = tokio::spawn(async move {
            let chunk = vec![0; 1024 * 1024];
            for _ in 0..250 {
                far.write_all(&chunk).await?;
            }
            io::Result::Ok(())
        });
        let started = Instant::now();
        let count = tokio::io::copy(&mut near, &mut tokio::io::sink()).await?;
        sending.await??;
        assert_eq!(count, 250 * 1024 * 1024);
        // The first 50 MB are a burst, and 200 MB take 4 seconds.
        let took = started.elapsed().as_secs_f64();
        assert!((3.5..4.5).contains(&took), "{took}");
        Ok(())
    }

    #[tokio::test]
    async fn a_slow_lookup_counts_until_it_ends() -> io::Result<()> {
        static FREE: Semaphore = Semaphore::const_new(1);
        let (end, ended) = tokio::sync::oneshot::channel::<()>();
        let slow = finish_with_permit(&FREE, async { ended.await.map_err(io::Error::other) });
        let short = Duration::from_millis(20);
        assert!(timeout(short, slow).await.is_err());
        // Nobody waits for the first one anymore, but it still runs.
        let next = finish_with_permit(&FREE, async { Ok(()) });
        assert!(timeout(short, next).await.is_err());
        assert!(end.send(()).is_ok());
        finish_with_permit(&FREE, async { Ok(()) }).await
    }

    /// Allowed names still can't lead to this server.
    #[tokio::test]
    async fn an_allowed_name_with_a_private_address_is_refused() {
        for port in [80, 443] {
            let refused = connect("localhost", port).await;
            assert!(refused.is_err_and(|Refusal(status, _)| status == StatusCode::FORBIDDEN));
        }
    }
}
