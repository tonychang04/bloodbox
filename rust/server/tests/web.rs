#![allow(clippy::unwrap_used)] // A failed unwrap is a failed test.

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use bloodbox::api::ApiKey;
use bloodbox::orchestrator::FakeOrchestrator;
use bloodbox::sandboxes::{Limits, Sandboxes};
use bloodbox::store::Store;
use bloodbox::web::router;
use http_body_util::BodyExt;
use tower::ServiceExt;

const KEY: &str = "test-key-0123456789-0123456789-abc";
const LIMITS: Limits = Limits {
    max_sandboxes: 5,
    cpus: 16,
    memory_mb: 16_000,
    min_free_memory_mb: 0,
    max_saved: 4,
};

struct Browser {
    site: Router,
    cookie: String,
    host: &'static str,
    origin: &'static str,
}

struct Page {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
}

impl Page {
    fn location(&self) -> &str {
        self.headers[header::LOCATION].to_str().unwrap()
    }
}

impl Browser {
    fn new() -> Self {
        let store = Store::in_memory().unwrap();
        let sandboxes = Sandboxes::new(store, FakeOrchestrator::default(), LIMITS);
        Self {
            site: router(
                sandboxes,
                ApiKey::new(KEY).unwrap(),
                Some("https://box.test".parse().unwrap()),
                "https://preview.test".parse().unwrap(),
            ),
            host: "box.test",
            cookie: String::new(),
            origin: "https://box.test",
        }
    }

    async fn signed_in() -> Self {
        let mut browser = Self::new();
        let page = browser.post("/login", &format!("key={KEY}")).await;
        assert_eq!(
            (page.status, page.location()),
            (StatusCode::SEE_OTHER, "/app")
        );
        let cookie = page.headers[header::SET_COOKIE].to_str().unwrap();
        assert!(cookie.contains("HttpOnly; SameSite=Strict"));
        assert!(cookie.ends_with("; Secure"));
        browser.cookie = cookie.split(';').next().unwrap().into();
        browser
    }

    async fn send(&self, method: &str, path: &str, form: &str) -> Page {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, self.host)
            .header(header::ORIGIN, self.origin)
            .header(header::COOKIE, &self.cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form.to_owned()))
            .unwrap();
        let (parts, body) = self
            .site
            .clone()
            .oneshot(request)
            .await
            .unwrap()
            .into_parts();
        let body = body.collect().await.unwrap().to_bytes();
        Page {
            status: parts.status,
            headers: parts.headers,
            text: String::from_utf8(body.to_vec()).unwrap(),
        }
    }

    async fn get(&self, path: &str) -> Page {
        self.send("GET", path, "").await
    }

    async fn post(&self, path: &str, form: &str) -> Page {
        self.send("POST", path, form).await
    }

    async fn create(&self) -> String {
        let form = "name=demo&image=default&cpus=1&memory_mb=512&timeout_minutes=30&internet=on";
        let page = self.post("/app", form).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.text);
        page.location().into()
    }
}

#[tokio::test]
async fn anyone_can_see_the_landing_page_but_not_the_control_panel() {
    let browser = Browser::new();
    let home = browser.get("/").await;
    assert_eq!(home.status, StatusCode::OK);
    assert!(
        home.headers[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .contains("default-src 'none'")
    );
    assert_eq!(browser.get("/style.css").await.status, StatusCode::OK);
    for (method, path) in [
        ("GET", "/app"),
        ("POST", "/app"),
        ("GET", "/app/sandboxes/x"),
        ("POST", "/app/sandboxes/x"),
        ("POST", "/app/sandboxes/x/extend"),
        ("POST", "/app/sandboxes/x/delete"),
        ("GET", "/app/sandboxes/x/file?path=/a"),
    ] {
        let page = browser.send(method, path, "").await;
        assert_eq!(
            (page.status, page.location()),
            (StatusCode::SEE_OTHER, "/login"),
            "{method} {path}"
        );
    }
}

#[tokio::test]
async fn a_wrong_key_or_a_made_up_session_does_not_sign_in() {
    let mut browser = Browser::new();
    let page = browser.post("/login", "key=wrong").await;
    assert_eq!(page.status, StatusCode::UNAUTHORIZED);
    assert!(!page.headers.contains_key(header::SET_COOKIE));
    browser.cookie = "bloodbox_session=made-up".into();
    assert_eq!(browser.get("/app").await.status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn signing_out_ends_the_session() {
    let browser = Browser::signed_in().await;
    assert_eq!(browser.get("/app").await.status, StatusCode::OK);
    browser.post("/logout", "").await;
    assert_eq!(browser.get("/app").await.status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn a_sandbox_can_be_used_from_the_browser() {
    let browser = Browser::signed_in().await;
    let path = browser.create().await;
    assert!(browser.get("/app").await.text.contains(&path));

    let ran = browser
        .post(&path, "command=echo+%3Cb%3Ehi%3C%2Fb%3E")
        .await;
    assert!(ran.text.contains("Exit code 0"));
    assert!(
        ran.text.contains("fake: echo &lt;b&gt;hi&lt;/b&gt;"),
        "output must be escaped"
    );
    assert!(!ran.text.contains("<b>hi"));

    let extended = browser
        .post(&format!("{path}/extend"), "timeout_minutes=60")
        .await;
    assert_eq!(extended.location(), path);
    let missing = browser.get(&format!("{path}/file?path=/missing")).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(
        browser.post(&format!("{path}/delete"), "").await.location(),
        "/app"
    );
    assert_eq!(browser.get(&path).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn internet_access_can_be_limited_in_the_form() {
    let browser = Browser::signed_in().await;
    let form = |internet: &str, hosts: &str| {
        format!(
            "name=&image=default&cpus=1&memory_mb=512&timeout_minutes=30&internet={internet}&allow_hosts={hosts}"
        )
    };
    // Browsers send line breaks as CR LF.
    for (form, wanted) in [
        (form("some", "a.com%0D%0A*.b.com"), "Only a.com, *.b.com"),
        (form("on", "a.com"), "Everything"),
        (form("off", ""), "None"),
    ] {
        let made = browser.post("/app", &form).await;
        assert_eq!(made.status, StatusCode::SEE_OTHER);
        let page = browser.get(made.location()).await;
        assert!(page.text.contains(wanted), "{wanted}");
    }
}

#[tokio::test]
async fn mistakes_are_explained() {
    let browser = Browser::signed_in().await;
    let form = "name=Bad+Name&image=default&cpus=1&memory_mb=512&timeout_minutes=30&internet=off";
    let page = browser.post("/app", form).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST);
    assert!(page.text.contains("lowercase letters"));
    assert_eq!(
        browser
            .post(
                "/app",
                &form
                    .replace("Bad+Name", "ok")
                    .replace("cpus=1", "cpus=many")
            )
            .await
            .status,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn forms_from_other_websites_are_refused() {
    let mut browser = Browser::signed_in().await;
    let path = browser.create().await;
    for origin in ["https://evil.test", "http://box.test.evil.test", "null", ""] {
        browser.origin = origin;
        let page = browser.post(&format!("{path}/delete"), "").await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{origin}");
    }
    assert_eq!(browser.get(&path).await.status, StatusCode::OK);
}

#[tokio::test]
async fn an_address_the_server_does_not_know_is_refused() {
    let mut browser = Browser::signed_in().await;
    browser.host = "evil.test";
    browser.origin = "https://evil.test";
    for path in ["/", "/login", "/app"] {
        assert_eq!(
            browser.get(path).await.status,
            StatusCode::MISDIRECTED_REQUEST,
            "{path}"
        );
    }
    let page = browser.post("/login", &format!("key={KEY}")).await;
    assert_eq!(page.status, StatusCode::MISDIRECTED_REQUEST);

    browser.host = "127.0.0.1:8080";
    browser.origin = "http://127.0.0.1:8080";
    let page = browser.post("/login", &format!("key={KEY}")).await;
    assert!(
        !page.headers[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .contains("Secure")
    );
}
