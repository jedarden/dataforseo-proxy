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
    backup::BackupMetrics,
    config::{Settings, UpstreamSettings},
    http::{AppState, ProxyMetrics, router},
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

/// Spawn a fake DataForSEO that answers the SERP POST with a synthetic
/// 20000 reply (unique task id per call) and serves the free
/// `appendix/user_data` GET with a synthetic body that carries a `login`
/// field, counting every call it sees.
pub async fn fake_upstream() -> FakeUpstream {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen_bodies = Arc::new(std::sync::Mutex::new(Vec::new()));

    let handler_calls = calls.clone();
    let handler_bodies = seen_bodies.clone();
    let serp = Router::new().route(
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

    let user_calls = calls.clone();
    let user_data = Router::new().route(
        "/v3/appendix/user_data",
        axum::routing::get(move || {
            let calls = user_calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                // Synthetic user_data: balance and prices, with a login
                // field the proxy must remove (plan §13.1).
                axum::Json(json!({
                    "status_code": 20000,
                    "status_message": "Ok.",
                    "cost": 0,
                    "login": "test-login@example.invalid",
                    "money": {"balance": 5000.0, "limits": {}},
                    "price": {"serp_google_organic_live_advanced": 0.002}
                }))
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake upstream");
    let addr = listener.local_addr().expect("fake upstream addr");
    let app = serp.merge(user_data);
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
    /// A handle to the running server's store: the same `Db`, so test fault
    /// injection and health checks act on the server, not a copy.
    pub store: Store,
}

/// Settings pointed at `fake` for both upstream hosts.
pub fn fake_settings(fake: &FakeUpstream) -> Settings {
    Settings {
        upstream: UpstreamSettings {
            sandbox_base: format!("http://{}", fake.addr),
            live_base: format!("http://{}", fake.addr),
        },
        ..Settings::default()
    }
}

/// The endpoint routes a validated settings object produces.
pub fn endpoint_routes(settings: &Settings) -> Arc<Vec<dataforseo_proxy::config::EndpointRoute>> {
    settings
        .endpoint_routes()
        .expect("test settings always validate")
        .into()
}

/// Spawn the real application server against `fake`, with a fresh store.
pub async fn spawn_app(fake: &FakeUpstream) -> TestApp {
    let settings = fake_settings(fake);
    spawn_app_with_settings(&settings).await
}

/// Spawn the real application server with explicit settings, so tests can
/// control budgets, the endpoint list and which upstream the hosts point at
/// (plan §5 Scenario 2). The settings' upstream bases are used as given.
pub async fn spawn_app_with_settings(settings: &Settings) -> TestApp {
    spawn_app_with(
        settings,
        default_upstream(settings),
        dataforseo_proxy::http::UpstreamGate::default(),
    )
    .await
}

/// The default upstream client for the settings' bases, with the plan §8.2
/// 120 s timeout — the same one production builds.
pub fn default_upstream(settings: &Settings) -> Upstream {
    Upstream::new(
        settings.upstream.sandbox_base.clone(),
        settings.upstream.live_base.clone(),
        Some(credential()),
    )
    .expect("build upstream")
}

/// Spawn the application server with explicit components, for tests that
/// need a slow or fast upstream client (Scenario 5's timeout) or a small
/// admission gate (§12's queue). The settings still provide the endpoint
/// list and budgets.
pub async fn spawn_app_with(
    settings: &Settings,
    upstream: Upstream,
    gate: dataforseo_proxy::http::UpstreamGate,
) -> TestApp {
    let store_dir = tempfile::tempdir().expect("temp dir for store");
    let store = Store::open(
        &store_dir.path().join("test.db"),
        settings.reuse.default_days,
    )
    .expect("open store");
    let budgets =
        dataforseo_proxy::ledger::Budgets::from_settings(&settings.budget).expect("budgets");
    let ledger = dataforseo_proxy::ledger::Ledger::new(store.db(), budgets);
    let state = AppState {
        store: store.clone(),
        ledger,
        upstream,
        endpoints: endpoint_routes(settings),
        inflight: Arc::new(dataforseo_proxy::http::KeyLocks::default()),
        upstream_gate: gate,
        backup_metrics: Arc::new(BackupMetrics::default()),
        reconcile_metrics: Arc::new(dataforseo_proxy::reconcile::ReconcileMetrics::default()),
        metrics: Arc::new(ProxyMetrics::default()),
        import_enabled: settings.import.enabled,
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
    TestApp {
        addr,
        store_dir,
        store,
    }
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

/// GET with the example-project Basic username.
pub async fn get_json(addr: SocketAddr, path: &str) -> reqwest::Response {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("test client");
    client
        .get(format!("http://{addr}{path}"))
        .header(
            reqwest::header::AUTHORIZATION,
            "Basic ZXhhbXBsZS1wcm9qZWN0Og==",
        ) // example-project:
        .send()
        .await
        .expect("test request")
}

/// POST a JSON body to a live route, declaring `project` as the Basic
/// username (plan §14.1: the project is the username; the password part is
/// ignored). Used by the paid-path tests.
pub async fn get_post_with_auth(
    addr: SocketAddr,
    path: &str,
    body: &serde_json::Value,
    project: &str,
) -> reqwest::Response {
    use base64::Engine as _;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("test client");
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(format!("{project}:ignored-password"));

    client
        .post(format!("http://{addr}{path}"))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(reqwest::header::AUTHORIZATION, format!("Basic {encoded}"))
        .body(serde_json::to_vec(body).expect("serialize body"))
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

/// The §14.4 error body, parsed.
pub async fn proxy_error_body(response: reqwest::Response) -> Value {
    let bytes = response.bytes().await.expect("proxy error body");
    serde_json::from_slice(&bytes).expect("proxy errors are JSON")
}

/// Any response body, parsed as JSON.
pub async fn json_body(response: reqwest::Response) -> Value {
    let bytes = response.bytes().await.expect("response body");
    serde_json::from_slice(&bytes).expect("body is JSON")
}

/// Count rows in the store's SQLite file directly, to prove what was (or
/// was not) stored.
pub fn stored_row_count(dir: &tempfile::TempDir) -> usize {
    let connection =
        rusqlite::Connection::open(dir.path().join("test.db")).expect("open store database");
    connection
        .query_row("SELECT COUNT(*) FROM responses", [], |row| {
            row.get::<_, i64>(0)
        })
        .expect("count rows") as usize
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

/// A ledger with the settings' budgets, for tests that build `AppState` by
/// hand.
pub fn ledger_for(
    store: &dataforseo_proxy::store::Store,
    settings: &Settings,
) -> dataforseo_proxy::ledger::Ledger {
    let budgets =
        dataforseo_proxy::ledger::Budgets::from_settings(&settings.budget).expect("budgets");
    dataforseo_proxy::ledger::Ledger::new(store.db(), budgets)
}
