#![allow(clippy::unwrap_used)] // A failed unwrap is a failed test.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use bloodbox::api::{ApiKey, router};
use bloodbox::fake::FakeOrchestrator;
use bloodbox::orchestrator::{Orchestrator, Stream, VmError, VmSpec};
use bloodbox::outbound::Rules;
use bloodbox::sandboxes::{Limits, Sandboxes};
use bloodbox::store::{BeginStop, Insert, Sandbox, State, Store};
use http_body_util::BodyExt;
use tokio::sync::Semaphore;
use tower::ServiceExt;

const KEY: &str = "test-key-0123456789-0123456789-abc";
const CREATED_AT: &str = "2026-12-27T00:00:00Z";

const LIMITS: Limits = Limits {
    max_sandboxes: 5,
    cpus: 16,
    memory_mb: 16_000,
    min_free_memory_mb: 0,
    max_saved: 4,
};

/// The parts of a backend that most fakes don't care about.
macro_rules! no_vms {
    () => {
        async fn list(&self) -> Result<Vec<String>, VmError> {
            Ok(Vec::new())
        }
        async fn images(&self) -> Result<Vec<String>, VmError> {
            Ok(vec!["default".into()])
        }
        async fn connect(&self, _id: &str) -> Result<Box<dyn Stream>, VmError> {
            Err(VmError("unreachable".into()))
        }
    };
}

/// Refuses every request, like an orchestrator that is down.
struct Down;

impl Orchestrator for Down {
    no_vms!();

    async fn start(&self, _spec: &VmSpec) -> Result<(), VmError> {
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
    no_vms!();

    async fn start(&self, _spec: &VmSpec) -> Result<(), VmError> {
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

fn sandboxes<O: Orchestrator>(orchestrator: O) -> (Sandboxes<O>, Store) {
    let store = Store::in_memory().unwrap();
    (Sandboxes::new(store.clone(), orchestrator, LIMITS), store)
}

fn serve<O: Orchestrator>(sandboxes: &Sandboxes<O>) -> Router {
    let previews = "http://preview.test".parse().unwrap();
    router(sandboxes.clone(), ApiKey::new(KEY).unwrap(), previews)
}

fn api(orchestrator: impl Orchestrator) -> (Router, Store) {
    let (sandboxes, store) = sandboxes(orchestrator);
    (serve(&sandboxes), store)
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
    let (api, _) = api(FakeOrchestrator::default());
    let answer = send(&api, request("GET", "/healthz", None, "")).await;
    assert_eq!(answer.status, StatusCode::OK);
}

#[tokio::test]
async fn every_sandbox_route_refuses_a_missing_or_wrong_key() {
    let (api, store) = api(FakeOrchestrator::default());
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
    let (api, _) = api(FakeOrchestrator::default());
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
    let (api, store) = api(FakeOrchestrator::default());
    assert_eq!(
        call(&api, "POST", "/v1/sandboxes", "").await.status,
        StatusCode::CREATED
    );
    for body in [
        "{nope",
        r#"{"nope":5}"#,
        r#"{"name":"a","name":"b"}"#,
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
    let (api, store) = api(FakeOrchestrator::default());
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
    insert(&store, "abc").await;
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
    let (_, store) = api(FakeOrchestrator::default());
    insert(&store, "abc").await;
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
    let (sandboxes, store) = sandboxes(FakeOrchestrator::default());
    insert(&store, "abc").await;
    sandboxes.clean_up().await.unwrap();
    assert_eq!(store.list().await.unwrap()[0].state, State::Failed);
    let answer = call(&serve(&sandboxes), "DELETE", "/v1/sandboxes/abc", "").await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert!(store.list().await.unwrap().is_empty());
}

#[tokio::test]
async fn routing_errors_answer_in_json() {
    let (api, _) = api(FakeOrchestrator::default());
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
    let (sandboxes, store) = sandboxes(slow.clone());
    let api = serve(&sandboxes);
    insert(&store, "abc").await;
    store.finish_start("abc".into(), Ok(())).await.unwrap();
    let client = tokio::spawn({
        let api = api.clone();
        async move { call(&api, "DELETE", "/v1/sandboxes/abc", "").await.status }
    });
    slow.started.acquire().await.unwrap().forget();
    let again = call(&api, "DELETE", "/v1/sandboxes/abc", "").await;
    assert_eq!(again.code(), "still_stopping");
    client.abort();
    assert!(client.await.unwrap_err().is_cancelled());

    let early = tokio::time::timeout(Duration::from_millis(50), sandboxes.finish_work()).await;
    assert!(early.is_err(), "shutdown must wait for the delete");
    slow.finish.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), sandboxes.finish_work())
        .await
        .unwrap();
    assert!(store.list().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_backend_that_cant_save_says_so() {
    let (api, _) = api(Down);
    for action in ["pause", "resume", "fork", "snapshot"] {
        let answer = call(&api, "POST", &format!("/v1/sandboxes/x/{action}"), "").await;
        assert_eq!(
            (answer.status, answer.code().as_str()),
            (StatusCode::NOT_IMPLEMENTED, "not_supported")
        );
    }
}

#[tokio::test]
async fn sandboxes_are_listed_oldest_first() {
    let store = Store::in_memory().unwrap();
    insert(&store, "b").await;
    insert(&store, "a").await;
    let all = store.list().await.unwrap();
    assert_eq!((all[0].id.as_str(), all[1].id.as_str()), ("b", "a"));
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
    no_vms!();

    async fn start(&self, spec: &VmSpec) -> Result<(), VmError> {
        let outcome = Err("changed elsewhere".into());
        self.store
            .finish_start(spec.id.clone(), outcome)
            .await
            .unwrap();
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
    let answer = create(&serve(&Sandboxes::new(store, racing, LIMITS)), "demo").await;
    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(stops.available_permits(), 1);
}

#[tokio::test]
async fn commands_and_files_work() {
    let (api, _) = api(FakeOrchestrator::default());
    let path = format!("/v1/sandboxes/{}", create(&api, "demo").await.sandbox().id);

    let ran = call(
        &api,
        "POST",
        &format!("{path}/exec"),
        r#"{"command":"ls","env":{"A":"b"}}"#,
    )
    .await;
    let ran: serde_json::Value = serde_json::from_slice(&ran.body).unwrap();
    assert_eq!(
        (&ran["stdout"], &ran["exit_code"]),
        (&"fake: ls\n".into(), &0.into())
    );

    let file = format!("{path}/files?path=/work/a.txt");
    assert_eq!(call(&api, "GET", &file, "").await.code(), "not_found");
    assert_eq!(
        call(&api, "PUT", &file, "hello").await.status,
        StatusCode::NO_CONTENT
    );
    let read = call(&api, "GET", &file, "").await;
    assert_eq!(read.body, b"hello");
    assert_eq!(read.headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    let listed = call(&api, "GET", &format!("{path}/files/list?path=/work"), "").await;
    let listed: serde_json::Value = serde_json::from_slice(&listed.body).unwrap();
    assert_eq!(
        listed,
        serde_json::json!([{ "name": "a.txt", "is_dir": false, "bytes": 5 }])
    );

    let on_file = call(
        &api,
        "GET",
        &format!("{path}/files/list?path=/work/a.txt"),
        "",
    )
    .await;
    assert_eq!(on_file.code(), "invalid_request");

    let largest = "x".repeat(5 * 1024 * 1024);
    assert_eq!(
        call(&api, "PUT", &file, &largest).await.status,
        StatusCode::NO_CONTENT
    );
    let too_large = call(&api, "PUT", &file, &(largest + "x")).await;
    assert_eq!(too_large.status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn bad_commands_and_paths_are_refused() {
    let (api, store) = api(FakeOrchestrator::default());
    let path = format!("/v1/sandboxes/{}", create(&api, "demo").await.sandbox().id);
    for (body, code) in [
        (r#"{"command":" "}"#, "invalid_command"),
        (r#"{"command":"a\u0000b"}"#, "invalid_command"),
        (r#"{"command":"ls","env":{"A=B":"c"}}"#, "invalid_command"),
        (r#"{"command":"ls","timeout_seconds":0}"#, "invalid_timeout"),
        (
            r#"{"command":"ls","timeout_seconds":601}"#,
            "invalid_timeout",
        ),
        (r#"{"command":"ls","stdin":""}"#, "invalid_json"),
        ("", "invalid_json"),
    ] {
        assert_eq!(
            call(&api, "POST", &format!("{path}/exec"), body)
                .await
                .code(),
            code,
            "{body}"
        );
    }
    for query in ["", "?path=relative", "?path=/a%00b"] {
        let answer = call(&api, "GET", &format!("{path}/files{query}"), "").await;
        assert_eq!(answer.code(), "invalid_path", "{query}");
    }
    insert(&store, "abc").await;
    let answer = call(
        &api,
        "POST",
        "/v1/sandboxes/abc/exec",
        r#"{"command":"ls"}"#,
    )
    .await;
    assert_eq!(answer.code(), "not_running");
    let answer = call(
        &api,
        "POST",
        "/v1/sandboxes/missing/exec",
        r#"{"command":"ls"}"#,
    )
    .await;
    assert_eq!(answer.code(), "not_found");
}

#[tokio::test]
async fn a_sandbox_gets_the_size_that_was_asked_for() {
    let (api, _) = api(FakeOrchestrator::default());
    let body = r#"{"cpus":2,"memory_mb":1024,"internet":false,"timeout_minutes":60}"#;
    let made = call(&api, "POST", "/v1/sandboxes", body).await.sandbox();
    assert_eq!((made.cpus, made.memory_mb, made.internet), (2, 1024, false));
    assert!(made.expires_at > made.created_at);
    for (body, code) in [
        (r#"{"cpus":0}"#, "invalid_cpus"),
        (r#"{"cpus":9}"#, "invalid_cpus"),
        (r#"{"memory_mb":127}"#, "invalid_memory"),
        (r#"{"memory_mb":-1}"#, "invalid_json"),
        (r#"{"timeout_minutes":0}"#, "invalid_timeout"),
        (r#"{"timeout_minutes":1441}"#, "invalid_timeout"),
        (r#"{"image":"../secret"}"#, "invalid_image"),
    ] {
        assert_eq!(
            call(&api, "POST", "/v1/sandboxes", body).await.code(),
            code,
            "{body}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sandboxes_are_never_promised_more_than_the_limits() {
    let store = Store::in_memory().unwrap();
    let limits = Limits {
        max_sandboxes: 100,
        cpus: 6,
        memory_mb: 2048,
        min_free_memory_mb: 0,
        max_saved: 4,
    };
    let sandboxes = Sandboxes::new(store.clone(), FakeOrchestrator::default(), limits);
    let api = serve(&sandboxes);
    let tasks: Vec<_> = (0..20)
        .map(|_| {
            let api = api.clone();
            tokio::spawn(async move { create(&api, "demo").await })
        })
        .collect();
    for task in tasks {
        let answer = task.await.unwrap();
        assert!(answer.status == StatusCode::CREATED || answer.code() == "no_capacity");
    }
    // Four sandboxes of 512 MB fill the memory. Two CPUs are left, but no memory for them.
    assert_eq!(store.list().await.unwrap().len(), 4);
    let info = call(&api, "GET", "/v1/server", "").await;
    let info: serde_json::Value = serde_json::from_slice(&info.body).unwrap();
    assert_eq!(
        info["used"],
        serde_json::json!({ "sandboxes": 4, "cpus": 4, "memory_mb": 2048, "saved": 0 })
    );

    // A failed sandbox has no VM, so its CPU and memory can be promised again.
    let first = store.list().await.unwrap()[0].id.clone();
    store.fail(first, State::Running, "test").await.unwrap();
    assert_eq!(create(&api, "more").await.status, StatusCode::CREATED);
    let body = r#"{"cpus":3,"memory_mb":128}"#;
    let answer = call(&api, "POST", "/v1/sandboxes", body).await;
    assert_eq!(answer.code(), "no_capacity");
}

#[tokio::test]
async fn expired_sandboxes_are_deleted_and_extended_ones_are_kept() {
    let fake = FakeOrchestrator::default();
    let (sandboxes, store) = sandboxes(fake.clone());
    let api = serve(&sandboxes);
    for id in ["old", "kept"] {
        insert_expiring(&store, id, "2026-01-01T00:00:00Z").await;
        store.finish_start(id.into(), Ok(())).await.unwrap();
        fake.start(&spec(id)).await.unwrap();
    }
    let extend = |minutes: u32| {
        let body = format!(r#"{{"timeout_minutes":{minutes}}}"#);
        let api = api.clone();
        async move { call(&api, "POST", "/v1/sandboxes/kept/extend", &body).await }
    };
    let longer = extend(60).await.sandbox().expires_at;
    assert!(longer.as_str() > "2026-12-01");
    assert_eq!(
        extend(5).await.sandbox().expires_at,
        longer,
        "never shortened"
    );
    assert_eq!(extend(0).await.code(), "invalid_timeout");

    sandboxes.clean_up().await.unwrap();
    assert_eq!(fake.list().await.unwrap(), ["kept"]);
    let all = store.list().await.unwrap();
    assert_eq!((all.len(), all[0].id.as_str()), (1, "kept"));
}

/// Can't stop the VM called `stuck`.
#[derive(Clone, Default)]
struct Stuck(FakeOrchestrator);

impl Orchestrator for Stuck {
    async fn start(&self, spec: &VmSpec) -> Result<(), VmError> {
        self.0.start(spec).await
    }
    async fn stop(&self, id: &str) -> Result<(), VmError> {
        if id == "stuck" {
            return Err(VmError("stuck".into()));
        }
        self.0.stop(id).await
    }
    async fn list(&self) -> Result<Vec<String>, VmError> {
        self.0.list().await
    }
    async fn images(&self) -> Result<Vec<String>, VmError> {
        self.0.images().await
    }
    async fn connect(&self, id: &str) -> Result<Box<dyn Stream>, VmError> {
        self.0.connect(id).await
    }
}

#[tokio::test]
async fn one_stuck_vm_does_not_stop_the_clean_up() {
    let backend = Stuck::default();
    let (sandboxes, store) = sandboxes(backend.clone());
    backend.start(&spec("stuck")).await.unwrap();
    insert_expiring(&store, "old", "2026-01-01T00:00:00Z").await;
    store.finish_start("old".into(), Ok(())).await.unwrap();
    backend.start(&spec("old")).await.unwrap();
    sandboxes.clean_up().await.unwrap();
    assert!(store.list().await.unwrap().is_empty());
    assert_eq!(backend.list().await.unwrap(), ["stuck"]);
}

#[tokio::test]
async fn clean_up_makes_records_and_vms_agree() {
    let fake = FakeOrchestrator::default();
    let (sandboxes, store) = sandboxes(fake.clone());
    let api = serve(&sandboxes);
    let healthy = create(&api, "healthy").await.sandbox().id;
    let crashed = create(&api, "crashed").await.sandbox().id;
    fake.stop(&crashed).await.unwrap();
    fake.start(&spec("unknown")).await.unwrap();
    insert(&store, "stopping").await;
    store.finish_start("stopping".into(), Ok(())).await.unwrap();
    store.begin_stop("stopping".into()).await.unwrap();

    sandboxes.clean_up().await.unwrap();
    assert_eq!(fake.list().await.unwrap(), std::slice::from_ref(&healthy));
    let states: Vec<_> = store
        .list()
        .await
        .unwrap()
        .into_iter()
        .map(|found| (found.id, found.state))
        .collect();
    assert_eq!(
        states,
        [(healthy, State::Running), (crashed, State::Failed)]
    );
}

/// Finishes a start in the middle of a clean-up, while it stops another VM.
struct Late {
    slow: Slow,
    store: Store,
    stopped: Arc<Mutex<Vec<String>>>,
}

impl Orchestrator for Late {
    async fn start(&self, spec: &VmSpec) -> Result<(), VmError> {
        self.slow.start(spec).await
    }
    async fn stop(&self, id: &str) -> Result<(), VmError> {
        self.stopped.lock().unwrap().push(id.into());
        self.slow.finish.add_permits(1);
        while self.store.list().await.unwrap()[0].state != State::Running {
            tokio::task::yield_now().await;
        }
        // Lets the create let go of the sandbox.
        tokio::time::sleep(Duration::from_millis(50)).await;
        Ok(())
    }
    async fn list(&self) -> Result<Vec<String>, VmError> {
        let mut ids = vec!["unknown".into()];
        ids.extend(
            self.store
                .list()
                .await
                .unwrap()
                .into_iter()
                .map(|found| found.id),
        );
        Ok(ids)
    }
    async fn images(&self) -> Result<Vec<String>, VmError> {
        Ok(vec!["default".into()])
    }
    async fn connect(&self, _id: &str) -> Result<Box<dyn Stream>, VmError> {
        Err(VmError("unreachable".into()))
    }
}

#[tokio::test]
async fn clean_up_never_stops_a_sandbox_that_just_finished_starting() {
    let slow = Slow::new();
    let store = Store::in_memory().unwrap();
    let stopped = Arc::new(Mutex::new(Vec::new()));
    let late = Late {
        slow: slow.clone(),
        store: store.clone(),
        stopped: stopped.clone(),
    };
    let sandboxes = Sandboxes::new(store.clone(), late, LIMITS);
    let api = serve(&sandboxes);
    let creating = tokio::spawn(async move { create(&api, "demo").await.status });
    slow.started.acquire().await.unwrap().forget();

    sandboxes.clean_up().await.unwrap();
    assert_eq!(creating.await.unwrap(), StatusCode::CREATED);
    assert_eq!(*stopped.lock().unwrap(), ["unknown"]);
    assert_eq!(store.list().await.unwrap()[0].state, State::Running);
}

#[tokio::test]
async fn clean_up_leaves_a_sandbox_that_is_starting_alone() {
    let slow = Slow::new();
    let (sandboxes, store) = sandboxes(slow.clone());
    let api = serve(&sandboxes);
    let creating = tokio::spawn(async move { create(&api, "demo").await.status });
    slow.started.acquire().await.unwrap().forget();
    sandboxes.clean_up().await.unwrap();
    assert_eq!(store.list().await.unwrap()[0].state, State::Starting);
    slow.finish.add_permits(1);
    assert_eq!(creating.await.unwrap(), StatusCode::CREATED);
}

#[test]
fn a_database_from_the_first_version_still_opens() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("old.db");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch(
        "CREATE TABLE sandboxes(id TEXT PRIMARY KEY, name TEXT NOT NULL, state TEXT NOT NULL,
         reason TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL);
         INSERT INTO sandboxes VALUES ('abc', 'demo', 'running', '', '2026-12-27T00:00:00Z');",
    )
    .unwrap();
    drop(old);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    for _ in 0..2 {
        let store = Store::open(&path).unwrap();
        let all = runtime.block_on(store.list()).unwrap();
        assert_eq!(
            (all.len(), all[0].cpus, all[0].expires_at.as_str()),
            (1, 1, "")
        );
    }
}

fn spec(id: &str) -> VmSpec {
    VmSpec {
        id: id.into(),
        image: "default".into(),
        cpus: 1,
        memory_mb: 512,
        internet: false,
        snapshot: None,
        last_use: false,
        rules: Rules::default(),
    }
}

async fn insert(store: &Store, id: &str) {
    insert_expiring(store, id, "").await;
}

async fn insert_expiring(store: &Store, id: &str, expires_at: &str) {
    let sandbox = Sandbox {
        id: id.into(),
        name: "demo".into(),
        state: State::Starting,
        reason: String::new(),
        created_at: CREATED_AT.into(),
        expires_at: expires_at.into(),
        image: "default".into(),
        cpus: 1,
        memory_mb: 512,
        internet: true,
        allow_hosts: Vec::new(),
        secrets: Vec::new(),
        pause_on_timeout: false,
    };
    assert_eq!(
        store.insert(vec![sandbox], LIMITS).await.unwrap(),
        Insert::Added
    );
}

#[tokio::test]
async fn hosts_and_secrets_are_kept_but_values_are_never_shown() {
    let (api, store) = api(FakeOrchestrator::default());
    let body = r#"{"allow_hosts":["*.pypi.org"],
        "secrets":[{"host":"api.test.com","header":"X-Key","value":"hunter2"}]}"#;
    let made = call(&api, "POST", "/v1/sandboxes", body).await;
    assert_eq!(made.status, StatusCode::CREATED);
    assert!(!String::from_utf8_lossy(&made.body).contains("hunter2"));
    let made = made.sandbox();
    assert!(!made.internet);
    assert_eq!(made.allow_hosts, ["*.pypi.org"]);
    let kept = store.get(made.id.clone()).await.unwrap().unwrap();
    assert_eq!(kept.secrets[0].value, "hunter2");

    // Copies made by the same person can do the same.
    let fork = format!("/v1/sandboxes/{}/fork", made.id);
    let copies = call(&api, "POST", &fork, "").await;
    assert!(!String::from_utf8_lossy(&copies.body).contains("hunter2"));
    let copies: Vec<Sandbox> = serde_json::from_slice(&copies.body).unwrap();
    let copy = store.get(copies[0].id.clone()).await.unwrap().unwrap();
    assert_eq!(
        (copy.allow_hosts, copy.secrets),
        (kept.allow_hosts, kept.secrets)
    );

    // A snapshot keeps the hosts, but secrets have to be given again.
    let snapshot = format!("/v1/sandboxes/{}/snapshot", made.id);
    let saved = call(&api, "POST", &snapshot, "").await;
    let saved: serde_json::Value = serde_json::from_slice(&saved.body).unwrap();
    let body = serde_json::json!({ "snapshot": saved["id"] }).to_string();
    let copy = call(&api, "POST", "/v1/sandboxes", &body).await.sandbox();
    let copy = store.get(copy.id).await.unwrap().unwrap();
    assert_eq!(
        (copy.allow_hosts.as_slice(), copy.secrets.len()),
        (["*.pypi.org".to_owned()].as_slice(), 0)
    );

    for (body, code) in [
        (r#"{"allow_hosts":["*"]}"#, "invalid_host"),
        (
            r#"{"allow_hosts":["a.com"],"internet":true}"#,
            "invalid_host",
        ),
        (
            r#"{"secrets":[{"host":"a.com","header":"Host","value":"x"}]}"#,
            "invalid_secret",
        ),
        (
            r#"{"secrets":[{"host":"a.com","header":"X-Key"}]}"#,
            "invalid_secret",
        ),
    ] {
        let answer = call(&api, "POST", "/v1/sandboxes", body).await;
        assert_eq!(answer.code(), code, "{body}");
    }
}

#[tokio::test]
async fn a_backend_that_cant_filter_never_starts_an_open_sandbox_instead() {
    let (api, store) = api(Down);
    let answer = call(
        &api,
        "POST",
        "/v1/sandboxes",
        r#"{"allow_hosts":["a.com"]}"#,
    )
    .await;
    assert_eq!(answer.code(), "not_supported");
    assert!(store.list().await.unwrap().is_empty());
}
