//! Phase 0 acceptance, exercised end to end against a fake sandbox: the
//! second identical request is answered from storage (plan §9 Phase 0,
//! §5 Scenario 1 shape, §7.3).

mod common;

use std::sync::Arc;

use common::{cache_header, fake_upstream, open_store, post_json, serp_task, spawn_app};
use sha2::{Digest, Sha256};

fn body_sha256(body: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(body);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

#[tokio::test]
async fn repeated_request_is_answered_from_storage() {
    let fake = fake_upstream().await;
    let app = spawn_app(&fake).await;
    let path = "/sandbox/v3/serp/google/organic/live/advanced";

    // First call: a miss, answered by upstream, stored.
    let first = post_json(app.addr, path, &serp_task(true)).await;
    assert_eq!(first.status().as_u16(), 200, "first call should succeed");
    assert_eq!(cache_header(&first), "miss", "first call is a miss");
    assert_eq!(
        first
            .headers()
            .get("X-DFS-Stored")
            .map(|v| v.to_str().unwrap()),
        Some("true")
    );
    let called_at = first
        .headers()
        .get("X-DFS-Called-At")
        .map(|v| v.to_str().expect("header is ascii").to_string());
    let first_body = first.bytes().await.expect("first body");
    assert_eq!(fake.calls.load(std::sync::atomic::Ordering::SeqCst), 1);

    // Second call: same task, JSON keys in a different order. One key, one
    // upstream request, byte-identical body.
    let second = post_json(app.addr, path, &serp_task(false)).await;
    assert_eq!(second.status().as_u16(), 200);
    assert_eq!(
        cache_header(&second),
        "hit",
        "reordered request must be a hit"
    );
    assert_eq!(
        second
            .headers()
            .get("X-DFS-Called-At")
            .map(|v| v.to_str().unwrap()),
        called_at.as_deref(),
        "a hit is dated when the answer was bought"
    );
    let second_body = second.bytes().await.expect("second body");
    assert_eq!(
        fake.calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "exactly one upstream request"
    );
    assert_eq!(second_body, first_body, "bodies are byte-identical");
    assert_eq!(body_sha256(&second_body), body_sha256(&first_body));

    // The stored row proves it came from storage: one row, reusable,
    // no ledger id (EC-14).
    let store = open_store(&app.store_dir);
    let hit = store
        .find_reusable(&dataforseo_proxy::request::request_key(
            dataforseo_proxy::request::HostKind::Sandbox,
            "/v3/serp/google/organic/live/advanced",
            &serde_json::json!({
                "keyword": "example keyword",
                "location_code": 2840,
                "language_code": "en",
                "depth": 10
            }),
        ))
        .expect("stored row is found by key");
    assert_eq!(hit.body, first_body.to_vec());

    // A caller tag is dropped from the key (§7.3): a different tag still hits.
    let tagged = serde_json::json!([
        {"keyword": "example keyword", "location_code": 2840,
         "language_code": "en", "depth": 10, "tag": "caller-tag"}
    ]);
    let third = post_json(app.addr, path, &tagged).await;
    assert_eq!(cache_header(&third), "hit", "tag does not change the key");
    assert_eq!(fake.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn different_task_pays_a_second_upstream_request() {
    let fake = fake_upstream().await;
    let app = spawn_app(&fake).await;
    let path = "/sandbox/v3/serp/google/organic/live/advanced";

    let _ = post_json(app.addr, path, &serp_task(true)).await;
    let mut other = serp_task(true);
    other[0]["keyword"] = serde_json::json!("another example keyword");
    let response = post_json(app.addr, path, &other).await;
    assert_eq!(
        cache_header(&response),
        "miss",
        "a different task is a miss"
    );
    assert_eq!(fake.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test]
async fn failed_upstream_task_is_stored_but_never_reused() {
    // The sandbox reports invalid fields as 40501 inside HTTP 200; such a
    // response is stored but not reusable (plan §3, EC-05 shape).
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handler_calls = calls.clone();
    let app_router = axum::Router::new().route(
        "/v3/serp/google/organic/live/advanced",
        axum::routing::post(move || {
            let calls = handler_calls.clone();
            async move {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                axum::Json(serde_json::json!({
                    "status_code": 20000,
                    "cost": 0,
                    "tasks": [{"id": "sandbox-task-fail", "status_code": 40501,
                               "status_message": "Invalid field.", "cost": 0}]
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake");
    let addr = listener.local_addr().expect("fake addr");
    tokio::spawn(async move {
        axum::serve(listener, app_router)
            .await
            .expect("fake server");
    });

    let mut settings = dataforseo_proxy::config::Settings::default();
    settings.upstream.sandbox_base = format!("http://{addr}");
    settings.upstream.live_base = format!("http://{addr}");
    let store_dir = tempfile::tempdir().expect("tempdir");
    let store = dataforseo_proxy::store::Store::open(
        &store_dir.path().join("test.db"),
        settings.reuse.default_days,
    )
    .expect("open store");
    let state = dataforseo_proxy::http::AppState {
        ledger: common::ledger_for(&store, &settings),
        store,
        upstream: dataforseo_proxy::upstream::Upstream::new(
            settings.upstream.sandbox_base.clone(),
            settings.upstream.live_base.clone(),
            Some(common::credential()),
        )
        .expect("build upstream"),
        endpoints: common::endpoint_routes(&settings),
        inflight: std::sync::Arc::new(dataforseo_proxy::http::KeyLocks::default()),
        upstream_gate: dataforseo_proxy::http::UpstreamGate::default(),
        backup_metrics: std::sync::Arc::new(dataforseo_proxy::backup::BackupMetrics::default()),
        reconcile_metrics: std::sync::Arc::new(
            dataforseo_proxy::reconcile::ReconcileMetrics::default(),
        ),
        metrics: std::sync::Arc::new(dataforseo_proxy::http::ProxyMetrics::default()),
        import_enabled: settings.import.enabled,
    };
    let app_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind app");
    let app_addr = app_listener.local_addr().expect("app addr");
    tokio::spawn(async move {
        axum::serve(app_listener, dataforseo_proxy::http::router(state))
            .await
            .expect("app server");
    });

    let path = "/sandbox/v3/serp/google/organic/live/advanced";
    let first = post_json(app_addr, path, &serp_task(true)).await;
    assert_eq!(first.status().as_u16(), 200);
    assert_eq!(cache_header(&first), "miss");
    let second = post_json(app_addr, path, &serp_task(true)).await;
    assert_eq!(
        cache_header(&second),
        "miss",
        "a 40501 task is never reused"
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert!(
        first.headers().get("X-DFS-Proxy-Error").is_none(),
        "a stored upstream reply is a normal response, not a proxy error"
    );
}
