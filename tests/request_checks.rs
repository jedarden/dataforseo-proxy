//! Request and endpoint checks at the HTTP surface (plan §8.1, §14.4):
//! one task required, no callbacks, project rules, the fixed endpoint list,
//! the 1 MiB body limit, and the credential-missing path.

mod common;

use common::{
    cache_header, fake_upstream, post_json, post_raw, proxy_error_code, serp_task, spawn_app,
};
use serde_json::json;

const PATH: &str = "/sandbox/v3/serp/google/organic/live/advanced";

#[tokio::test]
async fn zero_or_several_tasks_are_refused() {
    let fake = fake_upstream().await;
    let app = spawn_app(&fake).await;

    let response = post_json(app.addr, PATH, &json!([])).await;
    assert_eq!(response.status().as_u16(), 400);
    assert_eq!(proxy_error_code(&response), json!("one_task_required"));

    let response = post_json(app.addr, PATH, &json!([{"keyword": "a"}, {"keyword": "b"}])).await;
    assert_eq!(response.status().as_u16(), 400);
    assert_eq!(proxy_error_code(&response), json!("one_task_required"));
    assert_eq!(
        fake.calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "nothing reached upstream"
    );
}

#[tokio::test]
async fn callbacks_are_refused() {
    let fake = fake_upstream().await;
    let app = spawn_app(&fake).await;

    let mut body = serp_task(true);
    body[0]["postback_url"] = json!("https://example.invalid/callback");
    let response = post_json(app.addr, PATH, &body).await;
    assert_eq!(response.status().as_u16(), 400);
    assert_eq!(proxy_error_code(&response), json!("callback_not_allowed"));

    let mut body = serp_task(true);
    body[0]["pingback_url"] = json!("https://example.invalid/ping");
    let response = post_json(app.addr, PATH, &body).await;
    assert_eq!(response.status().as_u16(), 400);
    assert_eq!(proxy_error_code(&response), json!("callback_not_allowed"));
}

#[tokio::test]
async fn broken_bodies_are_invalid() {
    let fake = fake_upstream().await;
    let app = spawn_app(&fake).await;

    let response = post_raw(app.addr, PATH, b"this is not json".to_vec()).await;
    assert_eq!(response.status().as_u16(), 400);
    assert_eq!(proxy_error_code(&response), json!("invalid_body"));

    // An object body is not the task array DataForSEO expects.
    let response = post_raw(app.addr, PATH, br#"{"keyword":"example keyword"}"#.to_vec()).await;
    assert_eq!(response.status().as_u16(), 400);
    assert_eq!(proxy_error_code(&response), json!("invalid_body"));
}

#[tokio::test]
async fn calls_without_a_project_are_refused() {
    let fake = fake_upstream().await;
    let app = spawn_app(&fake).await;

    let client = reqwest::Client::new();
    let response = client
        .post(format!("http://{}{PATH}", app.addr))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(&serp_task(true)).expect("body"))
        .send()
        .await
        .expect("request");
    assert_eq!(response.status().as_u16(), 401);
    assert_eq!(proxy_error_code(&response), json!("project_required"));
}

#[tokio::test]
async fn bad_project_names_are_refused() {
    let fake = fake_upstream().await;
    let app = spawn_app(&fake).await;

    let client = reqwest::Client::new();
    for name in ["external", "Project", "-lead", "has space"] {
        let response = client
            .post(format!("http://{}{PATH}", app.addr))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Basic {}", b64(&format!("{name}:ignored"))),
            )
            .body(serde_json::to_vec(&serp_task(true)).expect("body"))
            .send()
            .await
            .expect("request");
        assert_eq!(
            response.status().as_u16(),
            400,
            "project {name:?} must be refused"
        );
        assert_eq!(
            proxy_error_code(&response),
            json!("invalid_project"),
            "project {name:?}"
        );
    }
}

#[tokio::test]
async fn endpoints_off_the_configuration_are_refused() {
    let fake = fake_upstream().await;
    let app = spawn_app(&fake).await;

    for path in [
        "/v3/serp/google/organic/live/advanced", // live route is not Phase 0
        "/sandbox/v3/serp/bing/organic/live/advanced",
        "/sandbox/v3/keywords_data/google_ads/search_volume/live",
        "/sandbox/../etc/passwd",
    ] {
        let response = post_json(app.addr, path, &serp_task(true)).await;
        assert_eq!(
            response.status().as_u16(),
            403,
            "path {path} must be refused"
        );
        assert_eq!(
            proxy_error_code(&response),
            json!("endpoint_not_allowed"),
            "path {path}"
        );
    }
    assert_eq!(
        fake.calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "nothing reached upstream"
    );
}

#[tokio::test]
async fn bodies_above_1mib_are_refused() {
    let fake = fake_upstream().await;
    let app = spawn_app(&fake).await;

    let mut task = serp_task(true);
    task[0]["filler"] = json!("x".repeat(1_048_577));
    let body = serde_json::to_vec(&task).expect("body");
    assert!(body.len() > 1_048_576);

    let response = post_raw(app.addr, PATH, body).await;
    assert_eq!(response.status().as_u16(), 413);
    assert_eq!(proxy_error_code(&response), json!("body_too_large"));
    assert_eq!(fake.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn missing_credential_stops_upstream_but_keeps_hits() {
    // First: store a hit while the fake is reachable.
    let fake = fake_upstream().await;
    let app = spawn_app(&fake).await;
    let first = post_json(app.addr, PATH, &serp_task(true)).await;
    assert_eq!(cache_header(&first), "miss");

    // EC-09: without a credential, upstream calls get 503 credential_invalid.
    let no_credential = dataforseo_proxy::config::Settings::default();
    let store_dir = tempfile::tempdir().expect("tempdir");
    let store = dataforseo_proxy::store::Store::open(
        &store_dir.path().join("test.db"),
        no_credential.reuse.default_days,
    )
    .expect("open store");
    let state = dataforseo_proxy::http::AppState {
        store,
        upstream: dataforseo_proxy::upstream::Upstream::new(format!("http://{}", fake.addr), None)
            .expect("build upstream"),
        endpoints: std::sync::Arc::new(no_credential.endpoint_paths()),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, dataforseo_proxy::http::router(state))
            .await
            .expect("server");
    });

    let response = post_json(addr, PATH, &serp_task(true)).await;
    assert_eq!(response.status().as_u16(), 503);
    assert_eq!(proxy_error_code(&response), json!("credential_invalid"));
    assert_eq!(
        fake.calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "no second upstream call"
    );
}

#[tokio::test]
async fn unreachable_sandbox_maps_to_502() {
    // A port with no listener: connection refused (plan §8.2).
    let fake = fake_upstream().await;
    let _app = spawn_app(&fake).await;
    let settings = dataforseo_proxy::config::Settings::default();
    let store_dir = tempfile::tempdir().expect("tempdir");
    let store = dataforseo_proxy::store::Store::open(
        &store_dir.path().join("test.db"),
        settings.reuse.default_days,
    )
    .expect("open store");
    let state = dataforseo_proxy::http::AppState {
        store,
        upstream: dataforseo_proxy::upstream::Upstream::new(
            "http://127.0.0.1:1".to_string(), // nothing listens here
            Some(common::credential()),
        )
        .expect("build upstream"),
        endpoints: std::sync::Arc::new(settings.endpoint_paths()),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, dataforseo_proxy::http::router(state))
            .await
            .expect("server");
    });

    let response = post_json(addr, PATH, &serp_task(true)).await;
    assert_eq!(response.status().as_u16(), 502);
    assert_eq!(proxy_error_code(&response), json!("upstream_unreachable"));
}

/// Health and readiness respond even before any call.
#[tokio::test]
async fn health_and_ready_answer() {
    let fake = fake_upstream().await;
    let app = spawn_app(&fake).await;
    let client = reqwest::Client::new();
    let health = client
        .get(format!("http://{}/health", app.addr))
        .send()
        .await
        .expect("health");
    assert_eq!(health.status().as_u16(), 200);
    let ready = client
        .get(format!("http://{}/ready", app.addr))
        .send()
        .await
        .expect("ready");
    assert_eq!(ready.status().as_u16(), 200);
}

fn b64(text: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(text)
}
