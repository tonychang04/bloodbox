#![allow(clippy::unwrap_used)] // A failed unwrap is a failed test.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use bloodbox::api::{ApiKey, router};
use bloodbox::orchestrator::{FakeOrchestrator, Orchestrator, VmError};
use bloodbox::store::{BeginStop, Sandbox, State, Store};
use http_body_util::BodyExt;
use tokio::sync::Semaphore;
use tokio_util::task::TaskTracker;
use tower::ServiceExt;

const KEY: &str = "test-key-0123456789-0123456789-abc";
const CREATED_AT: &str = "2026-12-27T00:00:00Z";

/// Refuses every request, like an orchestrator that is down.
struct Down;

impl Orchestrator for Down {
    async fn start(&self, _id: &str) -> Result<(), VmError> {
        Err(VmError("no kvm".into()))
    }
    async fn stop(&self, _id: &str) -> Result<(), VmError> {
        Err(VmError("vm is busy".into()))
    }
}

/// Reports each start and stop on `started`, then waits for a permit from `finish`.
#[derive(Clone)]
struct Slow {
    started: Arc<Semaphore>,
    finish: Arc<Semaphore>,
}

impl Slow {
    fn new() -> Self {
        Self {
            started: Arc::new(Semaphore::new(0)),
            finish: Arc::new(Semaphore::new(0)),
        }
    }
}

impl Orchestrator for Slow {
    async fn start(&self, _id: &str) -> Result<(), VmError> {
        self.started.add_permits(1);
        self.finish.acquire().await.unwrap().forget();
        Ok(())
    }
    async fn stop(&self, _id: &str) -> Result<(), VmError> {
        self.started.add_permits(1);
        self.finish.acquire().await.unwrap().forget();
        Ok(())
    }
}

struct Answer {
    status: StatusCode,
    headers: header::HeaderMap,
    body: Vec<u8>,
}

impl Answer {
    fn sandbox(&self) -> Sandbox {
        serde_json::from_slice(&self.body).unwrap()
    }
    fn code(&self) -> String {
        let body: serde_json::Value = serde_json::from_slice(&self.body).unwrap();
        body["code"].as_str().unwrap().to_owned()
    }
}

fn api(orchestrator: impl Orchestrator) -> (Router, Store) {
    let store = Store::in_memory().unwrap();
    let api = router(
        store.clone(),
        orchestrator,
        ApiKey::new(KEY).unwrap(),
        TaskTracker::new(),
    );
    (api, store)
}

async fn send(api: &Router, request: Request<Body>) -> Answer {
    let response = api.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    Answer {
        status: parts.status,
        headers: parts.headers,
        body: body.collect().await.unwrap().to_bytes().to_vec(),
    }
}

fn request(method: &str, path: &str, auth: Option<&str>, body: &str) -> Request<Body> {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(auth) = auth {
        request = request.header(header::AUTHORIZATION, auth);
    }
    request.body(Body::from(body.to_owned())).unwrap()
}

async fn call(api: &Router, method: &str, path: &str, body: &str) -> Answer {
    let auth = format!("Bearer {KEY}");
    send(api, request(method, path, Some(&auth), body)).await
}

async fn create(api: &Router, name: &str) -> Answer {
    let body = format!(r#"{{"name":"{name}"}}"#);
    call(api, "POST", "/v1/sandboxes", &body).await
}

#[tokio::test]
async fn health_needs_no_key() {
    let (api, _) = api(FakeOrchestrator);
    let answer = send(&api, request("GET", "/healthz", None, "")).await;
    assert_eq!(answer.status, StatusCode::OK);
}

#[tokio::test]
async fn every_sandbox_route_refuses_a_missing_or_wrong_key() {
    let (api, store) = api(FakeOrchestrator);
    let basic = format!("Basic {KEY}");
    let long = format!("Bearer {KEY}x");
    for auth in [
        None,
        Some("Bearer wrong"),
        Some("Bearer "),
        Some(KEY),
        Some(&basic),
        Some(&long),
    ] {
        for (method, path) in [
            ("GET", "/v1/sandboxes"),
            ("POST", "/v1/sandboxes"),
            ("GET", "/v1/sandboxes/x"),
            ("DELETE", "/v1/sandboxes/x"),
        ] {
            let answer = send(&api, request(method, path, auth, "")).await;
            assert_eq!(
                answer.status,
                StatusCode::UNAUTHORIZED,
                "{method} {path} {auth:?}"
            );
            assert_eq!(answer.headers[header::WWW_AUTHENTICATE], "Bearer");
        }
    }
    assert!(store.list().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_sandbox_can_be_created_read_listed_and_deleted() {
    let (api, _) = api(FakeOrchestrator);
    let made = create(&api, "demo").await;
    assert_eq!(made.status, StatusCode::CREATED);
    let made = made.sandbox();
    assert_eq!((made.name.as_str(), made.state), ("demo", State::Running));
    assert_eq!(made.id.len(), 32);

    let path = format!("/v1/sandboxes/{}", made.id);
    assert_eq!(call(&api, "GET", &path, "").await.sandbox(), made);
    let all = call(&api, "GET", "/v1/sandboxes", "").await;
    assert_eq!(
        serde_json::from_slice::<Vec<Sandbox>>(&all.body).unwrap(),
        [made]
    );

    assert_eq!(
        call(&api, "DELETE", &path, "").await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(&api, "GET", &path, "").await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(&api, "DELETE", &path, "").await.status,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn create_works_with_no_body_and_refuses_bad_input() {
    let (api, store) = api(FakeOrchestrator);
    assert_eq!(
        call(&api, "POST", "/v1/sandboxes", "").await.status,
        StatusCode::CREATED
    );
    for body in [
        "{nope",
        r#"{"timeout_minutes":5}"#,
        r#"{"name":5}"#,
        "[]",
        r#"["demo"]"#,
        "null",
    ] {
        let answer = call(&api, "POST", "/v1/sandboxes", body).await;
        assert_eq!(
            (answer.status, answer.code().as_str()),
            (StatusCode::BAD_REQUEST, "invalid_json")
        );
    }
    for name in ["Not Valid", "é", &"a".repeat(41)] {
        let answer = create(&api, name).await;
        assert_eq!(
            (answer.status, answer.code().as_str()),
            (StatusCode::BAD_REQUEST, "invalid_name")
        );
    }
    assert_eq!(
        create(&api, &"a".repeat(40)).await.status,
        StatusCode::CREATED
    );
    let huge = call(&api, "POST", "/v1/sandboxes", &" ".repeat(1024 * 1024 + 1)).await;
    assert_eq!(
        (huge.status, huge.code().as_str()),
        (StatusCode::PAYLOAD_TOO_LARGE, "invalid_body")
    );
    assert_eq!(store.list().await.unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_limit_holds_for_parallel_requests_and_deleting_frees_a_slot() {
    let (api, store) = api(FakeOrchestrator);
    let tasks: Vec<_> = (0..20)
        .map(|_| {
            let api = api.clone();
            tokio::spawn(async move { create(&api, "demo").await.status })
        })
        .collect();
    let mut made = 0;
    for task in tasks {
        match task.await.unwrap() {
            StatusCode::CREATED => made += 1,
            other => assert_eq!(other, StatusCode::CONFLICT),
        }
    }
    assert_eq!(made, 5);

    let first = store.list().await.unwrap()[0].id.clone();
    call(&api, "DELETE", &format!("/v1/sandboxes/{first}"), "").await;
    assert_eq!(create(&api, "one-more").await.status, StatusCode::CREATED);
    assert_eq!(create(&api, "too-many").await.code(), "limit_reached");
}

#[tokio::test]
async fn a_sandbox_that_cant_start_is_kept_as_failed() {
    let (api, store) = api(Down);
    let answer = create(&api, "demo").await;
    assert_eq!(
        (answer.status, answer.code().as_str()),
        (StatusCode::BAD_GATEWAY, "start_failed")
    );
    let all = store.list().await.unwrap();
    assert_eq!(
        (all[0].state, all[0].reason.as_str()),
        (State::Failed, "no kvm")
    );
}

#[tokio::test]
async fn a_sandbox_that_cant_stop_is_kept() {
    let (api, store) = api(Down);
    store
        .insert("abc".into(), "demo".into(), CREATED_AT.into())
        .await
        .unwrap();
    store.finish_start("abc".into(), Ok(())).await.unwrap();
    let answer = call(&api, "DELETE", "/v1/sandboxes/abc", "").await;
    assert_eq!(
        (answer.status, answer.code().as_str()),
        (StatusCode::BAD_GATEWAY, "stop_failed")
    );
    let all = store.list().await.unwrap();
    assert_eq!(
        (all[0].state, all[0].reason.as_str()),
        (State::Stopping, "vm is busy")
    );
}

#[tokio::test]
async fn a_sandbox_cant_be_deleted_while_its_starting() {
    let slow = Slow::new();
    let (api, store) = api(slow.clone());
    let creating = tokio::spawn({
        let api = api.clone();
        async move { create(&api, "demo").await }
    });
    slow.started.acquire().await.unwrap().forget();

    let path = format!("/v1/sandboxes/{}", store.list().await.unwrap()[0].id);
    let refused = call(&api, "DELETE", &path, "").await;
    assert_eq!(
        (refused.status, refused.code().as_str()),
        (StatusCode::CONFLICT, "still_starting")
    );

    slow.finish.add_permits(1);
    assert_eq!(creating.await.unwrap().status, StatusCode::CREATED);
    slow.finish.add_permits(1);
    assert_eq!(
        call(&api, "DELETE", &path, "").await.status,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn a_start_finishes_even_if_the_client_disconnects() {
    let slow = Slow::new();
    let (api, store) = api(slow.clone());
    let client = tokio::spawn(async move { create(&api, "demo").await.status });
    slow.started.acquire().await.unwrap().forget();
    client.abort();
    assert!(client.await.unwrap_err().is_cancelled());

    slow.finish.add_permits(1);
    let running = async {
        while store.list().await.unwrap()[0].state != State::Running {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_late_start_never_overwrites_another_state() {
    let (_, store) = api(FakeOrchestrator);
    store
        .insert("abc".into(), "demo".into(), CREATED_AT.into())
        .await
        .unwrap();
    assert!(
        store
            .finish_start("abc".into(), Ok(()))
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        store.begin_stop("abc".into()).await.unwrap(),
        BeginStop::Stopping
    );
    assert!(
        store
            .finish_start("abc".into(), Ok(()))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(store.list().await.unwrap()[0].state, State::Stopping);
}

#[tokio::test]
async fn a_sandbox_left_starting_by_a_crash_can_be_deleted() {
    let (api, store) = api(FakeOrchestrator);
    store
        .insert("abc".into(), "demo".into(), CREATED_AT.into())
        .await
        .unwrap();
    store.recover_interrupted().await.unwrap();
    assert_eq!(store.list().await.unwrap()[0].state, State::Failed);
    let answer = call(&api, "DELETE", "/v1/sandboxes/abc", "").await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert!(store.list().await.unwrap().is_empty());
}

#[tokio::test]
async fn routing_errors_answer_in_json() {
    let (api, _) = api(FakeOrchestrator);
    let missing = call(&api, "GET", "/nope", "").await;
    assert_eq!(
        (missing.status, missing.code().as_str()),
        (StatusCode::NOT_FOUND, "not_found")
    );
    let wrong = call(&api, "PUT", "/v1/sandboxes", "").await;
    assert_eq!(
        (wrong.status, wrong.code().as_str()),
        (StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed")
    );
    assert!(wrong.headers.contains_key(header::ALLOW));
    let bad_id = call(&api, "GET", "/v1/sandboxes/%FF", "").await;
    assert_eq!(
        (bad_id.status, bad_id.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_id")
    );
}

#[test]
fn an_api_key_must_be_long_and_safe_to_send_in_a_header() {
    assert!(ApiKey::new(KEY).is_some());
    for bad in [
        "",
        &"a".repeat(31),
        "0123456789 0123456789 0123456789 0123456789",
        "01234567890123456789\n01234567890123456789",
        "0123456789012345678901234567890123456789é",
    ] {
        assert!(ApiKey::new(bad).is_none(), "{bad:?}");
    }
}

#[tokio::test]
async fn a_delete_finishes_even_if_the_client_disconnects_and_shutdown_waits_for_it() {
    let slow = Slow::new();
    let store = Store::in_memory().unwrap();
    let work = TaskTracker::new();
    let api = router(
        store.clone(),
        slow.clone(),
        ApiKey::new(KEY).unwrap(),
        work.clone(),
    );
    insert(&store, "abc").await;
    store.finish_start("abc".into(), Ok(())).await.unwrap();
    let client =
        tokio::spawn(async move { call(&api, "DELETE", "/v1/sandboxes/abc", "").await.status });
    slow.started.acquire().await.unwrap().forget();
    client.abort();
    assert!(client.await.unwrap_err().is_cancelled());

    work.close();
    let early = tokio::time::timeout(Duration::from_millis(50), work.wait()).await;
    assert!(early.is_err(), "shutdown must wait for the delete");
    slow.finish.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), work.wait())
        .await
        .unwrap();
    assert!(store.list().await.unwrap().is_empty());
}

#[tokio::test]
async fn sandboxes_are_listed_oldest_first() {
    let store = Store::in_memory().unwrap();
    for (id, created_at) in [
        ("b", "2026-12-27T00:00:00.1Z"),
        ("a", "2026-12-27T00:00:00.12Z"),
    ] {
        store
            .insert(id.into(), String::new(), created_at.into())
            .await
            .unwrap();
    }
    let ids: Vec<_> = store
        .list()
        .await
        .unwrap()
        .into_iter()
        .map(|found| found.id)
        .collect();
    assert_eq!(ids, ["b", "a"]);
}

#[tokio::test]
async fn only_a_stopping_sandbox_can_be_removed() {
    let store = Store::in_memory().unwrap();
    insert(&store, "abc").await;
    store.remove("abc".into()).await.unwrap();
    assert_eq!(store.list().await.unwrap().len(), 1);
}

/// Changes the record while the VM starts, and counts stops.
struct Racing {
    store: Store,
    stops: Arc<Semaphore>,
}

impl Orchestrator for Racing {
    async fn start(&self, id: &str) -> Result<(), VmError> {
        let changed = self
            .store
            .finish_start(id.into(), Err("changed elsewhere".into()));
        changed.await.unwrap();
        Ok(())
    }
    async fn stop(&self, _id: &str) -> Result<(), VmError> {
        self.stops.add_permits(1);
        Ok(())
    }
}

#[tokio::test]
async fn a_vm_whose_record_changed_while_starting_is_stopped() {
    let store = Store::in_memory().unwrap();
    let stops = Arc::new(Semaphore::new(0));
    let racing = Racing {
        store: store.clone(),
        stops: stops.clone(),
    };
    let api = router(store, racing, ApiKey::new(KEY).unwrap(), TaskTracker::new());
    let answer = create(&api, "demo").await;
    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(stops.available_permits(), 1);
}

async fn insert(store: &Store, id: &str) {
    let added = store.insert(id.into(), "demo".into(), CREATED_AT.into());
    assert!(added.await.unwrap());
}
