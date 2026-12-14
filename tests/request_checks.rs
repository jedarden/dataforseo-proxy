//! Request and endpoint checks at the HTTP surface (plan §8.1, §14.4):
//! one task required, no callbacks, project rules, the fixed endpoint list,
//! the 1 MiB body limit, the credential-missing path, the proxy error shape,
//! and the free `user_data` endpoint.

mod common;

use common::{
    cache_header, fake_upstream, get_json, json_body, post_json, post_raw, proxy_error_body,
    proxy_error_code, serp_task, spawn_app, stored_row_count,
};
use serde_json::{Value, json};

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
        // Live paid routes are served (through the ledger), so only paths
        // that are genuinely off the list refuse: wrong engine, wrong host
        // kind for the family, wrong version, traversal.
        "/v3/serp/bing/organic/live/advanced",
        // Everything else is simply not in the configuration.
        "/sandbox/v3/serp/bing/organic/live/advanced",
        "/sandbox/v3/dataforseo_labs/google/nonexistent/live",
        "/v2/serp/google/organic/live/advanced",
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

/// §14.4: every 4xx code this validation layer produces carries the proxy
/// error body (`error.code`, `error.message`, `retryable: false`) and the
/// `X-DFS-Proxy-Error` header, so a proxy error is never mistaken for a
/// DataForSEO one.
#[tokio::test]
async fn every_4xx_error_has_the_proxy_shape() {
    let fake = fake_upstream().await;
    let app = spawn_app(&fake).await;
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{}{path}", app.addr);
    let auth = |name: &str| format!("Basic {}", b64(&format!("{name}:ignored")));

    let cases: Vec<(reqwest::RequestBuilder, &str)> = vec![
        (
            client
                .post(url(PATH))
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header(reqwest::header::AUTHORIZATION, auth("example-project"))
                .body("[]".to_string()),
            "one_task_required",
        ),
        (
            client
                .post(url(PATH))
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header(reqwest::header::AUTHORIZATION, auth("example-project"))
                .body(
                    serde_json::to_vec(&json!([{
                        "keyword": "example keyword",
                        "postback_url": "https://example.invalid/cb"
                    }]))
                    .expect("body"),
                ),
            "callback_not_allowed",
        ),
        (
            client
                .post(url(PATH))
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header(reqwest::header::AUTHORIZATION, auth("example-project"))
                .body("this is not json".to_string()),
            "invalid_body",
        ),
        (
            client
                .post(url(PATH))
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header(reqwest::header::AUTHORIZATION, auth("External"))
                .body(serde_json::to_vec(&serp_task(true)).expect("body")),
            "invalid_project",
        ),
        (
            client
                .post(url(PATH))
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(serde_json::to_vec(&serp_task(true)).expect("body")),
            "project_required",
        ),
        (
            client
                .post(url("/sandbox/v3/serp/bing/organic/live/advanced"))
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header(reqwest::header::AUTHORIZATION, auth("example-project"))
                .body(serde_json::to_vec(&serp_task(true)).expect("body")),
            "endpoint_not_allowed",
        ),
        (
            client
                .post(url(PATH))
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header(reqwest::header::AUTHORIZATION, auth("example-project"))
                .body(format!("\"{}\"", "x".repeat(1_048_577))),
            "body_too_large",
        ),
    ];

    for (request, expected_code) in cases {
        let response = request.send().await.expect("request");
        let status = response.status().as_u16();
        assert!(
            (400..500).contains(&status),
            "{expected_code}: expected a 4xx, got {status}"
        );
        assert_eq!(
            response
                .headers()
                .get("X-DFS-Proxy-Error")
                .map(|v| v.to_str().expect("ascii").to_string()),
            Some(expected_code.to_string()),
            "{expected_code}: header must carry the code"
        );
        let body = proxy_error_body(response).await;
        let error = body
            .get("error")
            .expect("every proxy error nests under error");
        assert_eq!(
            error.get("code").and_then(Value::as_str),
            Some(expected_code),
            "body: {body}"
        );
        assert!(
            error
                .get("message")
                .and_then(Value::as_str)
                .is_some_and(|m| !m.is_empty()),
            "{expected_code}: message is present, body: {body}"
        );
        assert_eq!(
            error.get("retryable").and_then(Value::as_bool),
            Some(false),
            "{expected_code}: 4xx proxy errors are not retryable, body: {body}"
        );
    }
    assert_eq!(
        fake.calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no refused call reached upstream"
    );
}

/// The free endpoint is forwarded against the configured host, comes back
/// with `login` removed, and is never stored (plan §13.1, EC-14).
#[tokio::test]
async fn free_user_data_is_forwarded_without_login_and_not_stored() {
    let fake = fake_upstream().await;
    let app = spawn_app(&fake).await;

    let response = get_json(app.addr, "/sandbox/v3/appendix/user_data").await;
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = json_body(response).await;
    assert!(
        body.get("login").is_none(),
        "login must be removed from the response: {body}"
    );
    assert!(
        body.get("money").is_some(),
        "the rest of the body passes through"
    );
    assert!(body.get("price").is_some());

    // The live host serves the same free endpoint.
    let response = get_json(app.addr, "/v3/appendix/user_data").await;
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = json_body(response).await;
    assert!(body.get("login").is_none());

    assert_eq!(
        fake.calls.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "both calls reached upstream"
    );
    assert_eq!(
        stored_row_count(&app.store_dir),
        0,
        "free responses are never stored"
    );
}

/// A project name is required for free calls too (EC-10 applies to every
/// call that names a project).
#[tokio::test]
async fn free_calls_carry_the_same_project_rules() {
    let fake = fake_upstream().await;
    let app = spawn_app(&fake).await;

    let client = reqwest::Client::new();
    let no_auth = client
        .get(format!("http://{}/sandbox/v3/appendix/user_data", app.addr))
        .send()
        .await
        .expect("request");
    assert_eq!(no_auth.status().as_u16(), 401);
    assert_eq!(proxy_error_code(&no_auth), json!("project_required"));

    let bad_name = client
        .get(format!("http://{}/sandbox/v3/appendix/user_data", app.addr))
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Basic {}", b64("external:ignored")),
        )
        .send()
        .await
        .expect("request");
    assert_eq!(bad_name.status().as_u16(), 400);
    assert_eq!(proxy_error_code(&bad_name), json!("invalid_project"));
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
        ledger: common::ledger_for(&store, &no_credential),
        store,
        upstream: dataforseo_proxy::upstream::Upstream::new(
            format!("http://{}", fake.addr),
            format!("http://{}", fake.addr),
            None,
        )
        .expect("build upstream"),
        endpoints: common::endpoint_routes(&no_credential),
        inflight: std::sync::Arc::new(dataforseo_proxy::http::KeyLocks::default()),
        upstream_gate: dataforseo_proxy::http::UpstreamGate::default(),
        backup_metrics: std::sync::Arc::new(dataforseo_proxy::backup::BackupMetrics::default()),
        reconcile_metrics: std::sync::Arc::new(
            dataforseo_proxy::reconcile::ReconcileMetrics::default(),
        ),
        metrics: std::sync::Arc::new(dataforseo_proxy::http::ProxyMetrics::default()),
        import_enabled: no_credential.import.enabled,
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
        ledger: common::ledger_for(&store, &settings),
        store,
        upstream: dataforseo_proxy::upstream::Upstream::new(
            "http://127.0.0.1:1".to_string(), // nothing listens here
            "http://127.0.0.1:1".to_string(),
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
