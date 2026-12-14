//! Test harness shared by the integration tests: a fake DataForSEO sandbox
//! plus the real HTTP server with its state pointed at that fake (plan
//! §10.1: integration tests run a real server against a fake upstream).

#![allow(dead_code)]

use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{Router, routing::post};
use bytes::Bytes;
use serde_json::{Value, json};

use dataforseo_proxy::{
    config::{Settings, UpstreamSettings},
    http::{AppState, router},
    store::Store,
    upstream::{Credential, Upstream},
};

/// Deterministic synthetic reply in the sandbox shape (§10.3: fixtures are
/// synthetic; the sandbox echoes the request and returns dummy results).
pub fn sandbox_reply_json(task_id: &str) -> Value {
    json!({
        "status_code": 20000,
        "status_message": "Ok.",
        "cost": 0,
        "tasks": [
            {
                "id": task_id,
                "status_code": 20000,
                "status_message": "Ok.",
                "cost": 0,
                "result_count": 0,
                "result": []
            }
        ]
    })
}

pub struct FakeUpstream {
    pub addr: SocketAddr,
    pub calls: Arc<AtomicUsize>,
    pub seen_bodies: Arc<std::sync::Mutex<Vec<String>>>,
}

/// Spawn a fake sandbox that answers every POST with a synthetic 20000
/// reply, with a unique task id per call, and counts the calls it sees.
pub async fn fake_upstream() -> FakeUpstream {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen_bodies = Arc::new(std::sync::Mutex::new(Vec::new()));

    let handler_calls = calls.clone();
    let handler_bodies = seen_bodies.clone();
    let app = Router::new().route(
        "/v3/serp/google/organic/live/advanced",
        post(move |body: Bytes| {
            let calls = handler_calls.clone();
            let bodies = handler_bodies.clone();
            async move {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                bodies
                    .lock()
                    .expect("body log mutex")
                    .push(String::from_utf8_lossy(&body).into_owned());
                axum::Json(sandbox_reply_json(&format!("sandbox-task-{n}")))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake upstream");
    let addr = listener.local_addr().expect("fake upstream addr");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("fake upstream server");
    });
    FakeUpstream {
        addr,
        calls,
        seen_bodies,
    }
}

pub struct TestApp {
    pub addr: SocketAddr,
    pub store_dir: tempfile::TempDir,
}

/// Spawn the real application server against `fake`, with a fresh store.
pub async fn spawn_app(fake: &FakeUpstream) -> TestApp {
    let settings = Settings {
        upstream: UpstreamSettings {
            sandbox_base: format!("http://{}", fake.addr),
        },
        ..Settings::default()
    };
    let store_dir = tempfile::tempdir().expect("temp dir for store");
    let store = Store::open(
        &store_dir.path().join("test.db"),
        settings.reuse.default_days,
    )
    .expect("open store");
    let state = AppState {
        store,
        upstream: Upstream::new(settings.upstream.sandbox_base.clone(), Some(credential()))
            .expect("build upstream"),
        endpoints: Arc::new(settings.endpoint_paths()),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind app");
    let addr = listener.local_addr().expect("app addr");
    tokio::spawn(async move {
        axum::serve(listener, router(state))
            .await
            .expect("app server");
    });
    TestApp { addr, store_dir }
}

/// Credential files with obvious fake values; nothing here is real.
pub fn credential() -> Credential {
    let dir = tempfile::tempdir().expect("credential tempdir");
    let login = dir.path().join("login");
    let password = dir.path().join("password");
    std::fs::write(&login, "test-login@example.invalid").expect("write login");
    std::fs::write(&password, "test-password-not-real").expect("write password");
    let credential = Credential::from_files(&login, &password).expect("load credential");
    std::fs::remove_dir_all(dir.path()).expect("drop credential files");
    credential
}

pub async fn post_json(addr: SocketAddr, path: &str, body: &Value) -> reqwest::Response {
    post_raw(
        addr,
        path,
        serde_json::to_vec(body).expect("serialize body"),
    )
    .await
}

pub async fn post_raw(addr: SocketAddr, path: &str, body: Vec<u8>) -> reqwest::Response {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("test client");
    client
        .post(format!("http://{addr}{path}"))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(
            reqwest::header::AUTHORIZATION,
            "Basic ZXhhbXBsZS1wcm9qZWN0Og==",
        ) // example-project:
        .body(body)
        .send()
        .await
        .expect("test request")
}

pub fn cache_header(response: &reqwest::Response) -> String {
    response
        .headers()
        .get("X-DFS-Cache")
        .map(|v| v.to_str().expect("header is ascii").to_string())
        .unwrap_or_else(|| "<absent>".to_string())
}

pub fn proxy_error_code(response: &reqwest::Response) -> Value {
    response
        .headers()
        .get("X-DFS-Proxy-Error")
        .map(|v| json!(v.to_str().expect("header is ascii")))
        .unwrap_or_else(|| json!(null))
}

/// Open the store file a test server wrote, to assert on its rows.
pub fn open_store(dir: &tempfile::TempDir) -> Store {
    Store::open(&dir.path().join("test.db"), 30).expect("reopen store")
}

/// A SERP-shaped request body: a top-level JSON array holding one task
/// object (that is the DataForSEO POST shape). `example keyword` and `2840`
/// are public sandbox placeholders (constraints.md), not researched data.
pub fn serp_task(keyword_order_first: bool) -> Value {
    if keyword_order_first {
        json!([{
            "keyword": "example keyword",
            "location_code": 2840,
            "language_code": "en",
            "depth": 10
        }])
    } else {
        // Same values, object keys in a different order.
        json!([{
            "depth": 10,
            "language_code": "en",
            "location_code": 2840,
            "keyword": "example keyword"
        }])
    }
}
