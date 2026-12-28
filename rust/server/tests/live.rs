#![allow(clippy::unwrap_used)] // A failed unwrap is a failed test.

//! Background programs, terminals and shared ports, over real connections. The sandboxes run the real agent
//! in this process.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bloodbox::api::{ApiKey, router};
use bloodbox::fake::FakeOrchestrator;
use bloodbox::orchestrator::{Orchestrator, Stream, VmError, VmSpec};
use bloodbox::public_url::PublicUrl;
use bloodbox::sandboxes::{Limits, Sandboxes};
use bloodbox::store::{Sandbox, State, Store};
use bloodbox::{preview, web};
use bloodbox_agent::Background;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Error, Message};

const KEY: &str = "test-key-0123456789-0123456789-abc";
const LIMITS: Limits = Limits {
    max_sandboxes: 5,
    cpus: 16,
    memory_mb: 16_000,
    min_free_memory_mb: 0,
    max_saved: 4,
};

/// Commands really run, on this machine.
#[derive(Clone, Default)]
struct RealAgent {
    fake: FakeOrchestrator,
    agents: Arc<Mutex<HashMap<String, Background>>>,
}

impl Orchestrator for RealAgent {
    async fn start(&self, spec: &VmSpec) -> Result<(), VmError> {
        self.fake.start(spec).await
    }
    async fn stop(&self, id: &str) -> Result<(), VmError> {
        self.fake.stop(id).await
    }
    async fn list(&self) -> Result<Vec<String>, VmError> {
        self.fake.list().await
    }
    async fn images(&self) -> Result<Vec<String>, VmError> {
        self.fake.images().await
    }
    async fn connect(&self, id: &str) -> Result<Box<dyn Stream>, VmError> {
        let agent = self
            .agents
            .lock()
            .unwrap()
            .entry(id.into())
            .or_default()
            .clone();
        let (here, there) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move { bloodbox_agent::serve(there, &agent).await });
        Ok(Box::new(here))
    }
}

struct Server {
    address: SocketAddr,
    store: Store,
}

struct Answer {
    status: u16,
    head: String,
    body: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap()
    }
}

impl Server {
    async fn start(backend: impl Orchestrator) -> Self {
        let store = Store::in_memory().unwrap();
        let sandboxes = Sandboxes::new(store.clone(), backend, LIMITS);
        let key = ApiKey::new(KEY).unwrap();
        let previews: PublicUrl = "http://preview.test".parse().unwrap();
        let site = web::router(sandboxes.clone(), key.clone(), None, previews.clone());
        let app = router(sandboxes.clone(), key, previews.clone()).merge(site);
        let app = preview::attach(app, sandboxes, previews);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self { address, store }
    }

    /// Sends a request with exactly these headers, and reads until the server closes the connection.
    async fn send(&self, method: &str, path: &str, headers: &str, body: &str) -> Answer {
        let mut stream = TcpStream::connect(self.address).await.unwrap();
        let length = body.len();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nConnection: close\r\nContent-Length: {length}\r\n{headers}\r\n{body}"
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await.unwrap();
        let answer = String::from_utf8(answer).unwrap();
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        Answer {
            status: head.split(' ').nth(1).unwrap().parse().unwrap(),
            head: head.to_ascii_lowercase(),
            body: body.to_owned(),
        }
    }

    async fn api(&self, method: &str, path: &str, body: &Value) -> Answer {
        let headers = format!("Host: localhost\r\nAuthorization: Bearer {KEY}\r\n");
        let body = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        self.send(method, &format!("/v1{path}"), &headers, &body)
            .await
    }

    async fn create(&self) -> String {
        let made = self.api("POST", "/sandboxes", &Value::Null).await;
        serde_json::from_str::<Sandbox>(&made.body).unwrap().id
    }

    async fn open(&self, host: &str, path: &str) -> Answer {
        self.send("GET", path, &format!("Host: {host}\r\n"), "")
            .await
    }
}

#[tokio::test]
async fn background_programs_work_over_the_api() {
    let server = Server::start(RealAgent::default()).await;
    let id = server.create().await;
    let all = format!("/sandboxes/{id}/processes");
    let body = json!({ "command": "echo $X; sleep 0.2; echo b", "env": { "X": "a" } });
    let started = server.api("POST", &all, &body).await;
    assert_eq!(
        (started.status, &started.json()["running"]),
        (201, &json!(true))
    );
    let one = format!("{all}/{}", started.json()["id"]);

    let first = server
        .api("GET", &format!("{one}?wait_seconds=5"), &Value::Null)
        .await;
    assert_eq!(first.json()["output"], "a\n");
    let path = format!("{one}?offset=2&wait_seconds=5");
    let second = server.api("GET", &path, &Value::Null).await.json();
    assert_eq!(second["output"], "b\n");
    assert_eq!(
        (&second["offset"], &second["next_offset"]),
        (&json!(2), &json!(4))
    );

    // Sent in chunks, because nobody knows how long it gets.
    let followed = server
        .api("GET", &format!("{one}/follow"), &Value::Null)
        .await;
    assert!(followed.head.contains("transfer-encoding: chunked"));
    assert!(followed.body.contains("a\nb\n"), "{}", followed.body);

    let slow = server
        .api("POST", &all, &json!({ "command": "sleep 30" }))
        .await;
    let slow = format!("{all}/{}", slow.json()["id"]);
    let stopped = server.api("DELETE", &slow, &Value::Null).await.json();
    assert_eq!(
        (&stopped["running"], &stopped["exit_code"]),
        (&json!(false), &Value::Null)
    );
    let listed = server.api("GET", &all, &Value::Null).await.json();
    assert_eq!(listed.as_array().unwrap().len(), 2);

    for (method, path, body, code) in [
        ("GET", format!("{all}/99"), Value::Null, "not_found"),
        ("DELETE", format!("{all}/99"), Value::Null, "not_found"),
        ("GET", format!("{all}/x"), Value::Null, "invalid_id"),
        (
            "GET",
            format!("{one}?offset=x"),
            Value::Null,
            "invalid_request",
        ),
        (
            "GET",
            format!("{one}?wait_seconds=31"),
            Value::Null,
            "invalid_timeout",
        ),
        (
            "POST",
            all.clone(),
            json!({ "command": " " }),
            "invalid_command",
        ),
        (
            "GET",
            "/sandboxes/none/processes".into(),
            Value::Null,
            "not_found",
        ),
    ] {
        let answer = server.api(method, &path, &body).await;
        assert_eq!(answer.json()["code"], code, "{method} {path}");
    }
}

#[tokio::test]
async fn output_is_never_cut_inside_a_character() {
    let server = Server::start(RealAgent::default()).await;
    let id = server.create().await;
    let all = format!("/sandboxes/{id}/processes");
    let start = async |command: &str| {
        let started = server
            .api("POST", &all, &json!({ "command": command }))
            .await;
        format!("{all}/{}", started.json()["id"])
    };

    // The second half of the character comes later, so the answer waits for it.
    let slow = start(r"printf '\303'; sleep 0.5; printf '\251'; sleep 30").await;
    let path = format!("{slow}?wait_seconds=10");
    let read = server.api("GET", &path, &Value::Null).await.json();
    assert_eq!(
        (&read["output"], &read["offset"], &read["next_offset"]),
        (&json!("é"), &json!(0), &json!(2))
    );

    // If it never comes, the whole wait passes.
    let half = start(r"printf '\303'; sleep 30").await;
    let asked = Instant::now();
    let path = format!("{half}?wait_seconds=1");
    let read = server.api("GET", &path, &Value::Null).await.json();
    assert_eq!(
        (&read["output"], &read["next_offset"]),
        (&json!(""), &json!(0))
    );
    assert!(asked.elapsed() >= Duration::from_secs(1));

    // One answer has at most 256 KB, and this character is on the edge.
    let edge = 256 * 1024 - 1;
    let long = start(&format!("head -c {edge} /dev/zero | tr '\\0' a; printf é")).await;
    let path = format!("{long}?offset={}&wait_seconds=10", edge + 2);
    let ended = server.api("GET", &path, &Value::Null).await.json();
    assert_eq!(ended["running"], false);
    let first = server.api("GET", &long, &Value::Null).await.json();
    assert_eq!(first["next_offset"], edge);
    assert!(!first["output"].as_str().unwrap().contains('\u{fffd}'));
    let path = format!("{long}?offset={edge}");
    let rest = server.api("GET", &path, &Value::Null).await.json();
    assert_eq!(rest["output"], "é");
}

/// A web server that shows what it was asked, and repeats what it gets after an upgrade.
async fn program() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(stream.read_u8().await.unwrap());
                }
                let request = String::from_utf8(request).unwrap();
                if request.to_ascii_lowercase().contains("upgrade: echo") {
                    let head = "HTTP/1.1 101 Switching Protocols\r\nConnection: upgrade\r\nUpgrade: echo\r\n\r\n";
                    stream.write_all(head.as_bytes()).await.unwrap();
                    let (mut from, mut to) = stream.split();
                    let _ = tokio::io::copy(&mut from, &mut to).await;
                    return;
                }
                if request.starts_with("GET /endless ") {
                    let start =
                        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nstart\r\n";
                    stream.write_all(start.as_bytes()).await.unwrap();
                    std::future::pending::<()>().await;
                }
                let answer = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nKeep-Alive: 5\r\nSet-Cookie: a=b\r\n\r\n{request}",
                    request.len()
                );
                stream.write_all(answer.as_bytes()).await.unwrap();
            });
        }
    });
    port
}

fn host_of(shared: &Value) -> String {
    let url = shared["url"].as_str().unwrap();
    url.strip_prefix("http://").unwrap().to_owned()
}

#[tokio::test]
async fn a_shared_port_can_be_opened_with_its_link_only() {
    let server = Server::start(RealAgent::default()).await;
    let id = server.create().await;
    let port = program().await;
    let ports = format!("/sandboxes/{id}/ports");
    let shared = server.api("POST", &ports, &json!({ "port": port })).await;
    assert_eq!(shared.status, 201);
    let host = host_of(&shared.json());
    assert_eq!(
        host.len(),
        "0123456789abcdef0123456789abcdef.preview.test".len()
    );
    let again = server.api("POST", &ports, &json!({ "port": port })).await;
    assert_eq!(again.json(), shared.json());

    let headers = format!(
        "Host: {host}\r\nX-Forwarded-Host: evil.test\r\nX-Secret: yes\r\nConnection: x-secret\r\n"
    );
    let page = server.send("GET", "/a%20b?c=d", &headers, "").await;
    assert_eq!(page.status, 200);
    assert!(
        page.body.starts_with("GET /a%20b?c=d HTTP/1.1\r\n"),
        "{}",
        page.body
    );
    let asked = page.body.to_ascii_lowercase();
    assert!(
        asked.contains(&format!("host: localhost:{port}\r\n")),
        "{asked}"
    );
    assert!(
        asked.contains(&format!("x-forwarded-host: {host}\r\n")),
        "{asked}"
    );
    assert!(
        !asked.contains("evil.test") && !asked.contains("x-secret"),
        "{asked}"
    );
    assert!(page.head.contains("set-cookie: a=b") && !page.head.contains("keep-alive"));
    assert!(page.head.contains("referrer-policy: same-origin"));

    // The API and the panel never answer on these addresses, not even with the key.
    let auth = format!("Host: {host}\r\nAuthorization: Bearer {KEY}\r\n");
    let api = server.send("GET", "/v1/sandboxes", &auth, "").await;
    assert!(api.body.starts_with("GET /v1/sandboxes HTTP/1.1"));
    for host in ["preview.test", "0123.preview.test"] {
        assert_eq!(server.open(host, "/healthz").await.status, 404, "{host}");
    }

    let listed = server.api("GET", &ports, &Value::Null).await.json();
    assert_eq!(listed, json!([shared.json()]));
    let path = format!("{ports}/{port}");
    assert_eq!(server.api("DELETE", &path, &Value::Null).await.status, 204);
    assert_eq!(server.open(&host, "/").await.status, 404);
}

#[tokio::test]
async fn links_explain_what_is_wrong_and_end_with_the_sandbox() {
    let server = Server::start(RealAgent::default()).await;
    let id = server.create().await;
    let ports = format!("/sandboxes/{id}/ports");
    let shared = server.api("POST", &ports, &json!({ "port": 1 })).await;
    let host = host_of(&shared.json());
    let closed = server.open(&host, "/").await;
    assert_eq!(closed.status, 502);
    assert!(closed.body.contains("Nothing is listening on port 1"));

    server
        .store
        .fail(id.clone(), State::Running, "crashed")
        .await
        .unwrap();
    assert_eq!(server.open(&host, "/").await.status, 503);
    let refused = server.api("POST", &ports, &json!({ "port": 2 })).await;
    assert_eq!(refused.json()["code"], "not_running");
    server
        .api("DELETE", &format!("/sandboxes/{id}"), &Value::Null)
        .await;
    assert_eq!(server.open(&host, "/").await.status, 404);

    let id = server.create().await;
    let ports = format!("/sandboxes/{id}/ports");
    let zero = server.api("POST", &ports, &json!({ "port": 0 })).await;
    assert_eq!(zero.json()["code"], "invalid_port");
}

#[tokio::test]
async fn upgraded_connections_go_both_ways() {
    let server = Server::start(RealAgent::default()).await;
    let id = server.create().await;
    let port = program().await;
    let ports = format!("/sandboxes/{id}/ports");
    let shared = server.api("POST", &ports, &json!({ "port": port })).await;
    let host = host_of(&shared.json());
    let mut stream = TcpStream::connect(server.address).await.unwrap();
    let request =
        format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.unwrap());
    }
    assert!(head.starts_with(b"HTTP/1.1 101"));
    for text in ["one", "two"] {
        stream.write_all(text.as_bytes()).await.unwrap();
        let mut echoed = [0; 3];
        stream.read_exact(&mut echoed).await.unwrap();
        assert_eq!(echoed, text.as_bytes());
    }
}

#[tokio::test]
async fn removing_a_link_ends_an_answer_that_is_still_going_on() {
    let server = Server::start(RealAgent::default()).await;
    let id = server.create().await;
    let port = program().await;
    let ports = format!("/sandboxes/{id}/ports");
    let shared = server.api("POST", &ports, &json!({ "port": port })).await;
    let host = host_of(&shared.json());
    let mut stream = TcpStream::connect(server.address).await.unwrap();
    let request = format!("GET /endless HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    while !answer.ends_with(b"start\r\n") {
        answer.push(stream.read_u8().await.unwrap());
    }
    let path = format!("{ports}/{port}");
    assert_eq!(server.api("DELETE", &path, &Value::Null).await.status, 204);
    // The link is only checked every few seconds, so skip the waiting.
    tokio::time::pause();
    let ending = stream.read_to_end(&mut answer);
    let ended = tokio::time::timeout(Duration::from_mins(1), ending).await;
    assert!(ended.is_ok(), "the answer went on");
    assert!(!answer.ends_with(b"0\r\n\r\n"), "it looks complete");
}

/// A fake terminal repeats what is typed.
#[tokio::test]
async fn a_terminal_needs_the_key_and_carries_bytes() {
    let server = Server::start(FakeOrchestrator::default()).await;
    let id = server.create().await;
    let connect = |id: &str, query: &str, key: &str| {
        let url = format!("ws://{}/v1/sandboxes/{id}/terminal{query}", server.address);
        let mut request = url.into_client_request().unwrap();
        let key = format!("Bearer {key}").parse().unwrap();
        request.headers_mut().insert("Authorization", key);
        tokio_tungstenite::connect_async(request)
    };
    let size = "?cols=80&rows=24";
    let (mut socket, _) = connect(&id, size, KEY).await.unwrap();
    socket
        .send(Message::text(r#"{"cols":90,"rows":30}"#))
        .await
        .unwrap();
    socket
        .send(Message::binary(b"ls\r".to_vec()))
        .await
        .unwrap();
    let shown = tokio::time::timeout(Duration::from_secs(5), socket.next()).await;
    assert_eq!(
        shown.unwrap().unwrap().unwrap(),
        Message::binary(b"ls\r".to_vec())
    );

    for (id, query, key, wanted) in [
        (id.as_str(), size, "wrong", 401),
        (id.as_str(), "", KEY, 400),
        ("missing", size, KEY, 404),
    ] {
        let Err(Error::Http(refused)) = connect(id, query, key).await else {
            panic!("this worked")
        };
        assert_eq!(refused.status(), wanted);
    }
}

#[tokio::test]
async fn a_terminal_in_the_panel_refuses_other_websites() {
    let server = Server::start(FakeOrchestrator::default()).await;
    let id = server.create().await;
    let host = server.address.to_string();
    let form = format!(
        "Host: {host}\r\nOrigin: http://{host}\r\nContent-Type: application/x-www-form-urlencoded\r\n"
    );
    let signed_in = server
        .send("POST", "/login", &form, &format!("key={KEY}"))
        .await;
    let cookie = signed_in.head.split("set-cookie: ").nth(1).unwrap();
    let cookie = cookie.split(';').next().unwrap().to_owned();

    let connect = |origin: String, cookie: &str| {
        let path = format!("/app/sandboxes/{id}/terminal/socket?cols=80&rows=24");
        let mut request = format!("ws://{host}{path}").into_client_request().unwrap();
        let headers = request.headers_mut();
        headers.insert("Origin", origin.parse().unwrap());
        headers.insert("Cookie", cookie.parse().unwrap());
        tokio_tungstenite::connect_async(request)
    };
    assert!(connect(format!("http://{host}"), &cookie).await.is_ok());
    // Another website on the same domain can add a cookie, but not lock the admin out.
    let shadowed = format!("bloodbox_session=wrong; {cookie}");
    assert!(connect(format!("http://{host}"), &shadowed).await.is_ok());
    for (origin, cookie, wanted) in [
        ("https://evil.test".to_owned(), cookie.as_str(), 403),
        // Without a session, the panel sends everyone to the login page.
        (format!("http://{host}"), "bloodbox_session=wrong", 303),
    ] {
        let Err(Error::Http(refused)) = connect(origin, cookie).await else {
            panic!("this worked")
        };
        assert_eq!(refused.status(), wanted);
    }
}
