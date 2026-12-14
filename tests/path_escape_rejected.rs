//! Scenario: a crafted path never turns the proxy into a relay (plan §3,
//! §11). Routing is exact-match against the configured endpoint list, so
//! any path that is not exactly one of those routes — dot segments, doubled
//! slashes, encoded separators, wrong case, wrong family — is refused with
//! 403 `endpoint_not_allowed` before any upstream call.

mod common;

use common::{fake_upstream, post_json, proxy_error_code, serp_task, spawn_app};
use serde_json::json;

#[tokio::test]
async fn path_escape_rejected() {
    let fake = fake_upstream().await;
    let app = spawn_app(&fake).await;

    // Each path here arrives (or passes through) as something that is not
    // an exact configured route. Encoded dot segments arrive literally;
    // nothing else matches either. None of these may reach upstream.
    let escapes = [
        // Encoded dot segments arrive literally and match nothing.
        "/sandbox/v3/%2e%2e/serp/google/organic/live/advanced",
        "/sandbox/v3/serp%2fgoogle/organic/live/advanced",
        // Slashes that change the route.
        "/sandbox/v3//serp/google/organic/live/advanced",
        "/sandbox/v3/serp/google/organic/live/advanced/",
        "/sandbox/v3/serp/google/organic/live/advanced/extra",
        "//v3/serp/google/organic/live/advanced",
        // Wrong scheme version, wrong case, wrong tail, stray bytes.
        "/sandbox/v2/serp/google/organic/live/advanced",
        "/sandbox/v3/SERP/GOOGLE/ORGANIC/LIVE/ADVANCED",
        "/sandbox/v3/serp/google/organic/live/regular",
        "/v3/serp/google/organic/live/advanced%00",
    ];
    for path in escapes {
        let response = post_json(app.addr, path, &serp_task(true)).await;
        let status = response.status().as_u16();
        assert_eq!(status, 403, "path {path} must be refused, got {status}");
        assert_eq!(
            proxy_error_code(&response),
            json!("endpoint_not_allowed"),
            "path {path}"
        );
    }

    // The sandbox route itself accepts the same body, proving the refusals
    // above come from the path check and not from the body.
    let response = post_json(
        app.addr,
        "/sandbox/v3/serp/google/organic/live/advanced",
        &serp_task(true),
    )
    .await;
    assert_eq!(response.status().as_u16(), 200);

    assert_eq!(
        fake.calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "only the legitimate call reached upstream"
    );
}

/// Dot segments are normalized away by the HTTP client before the request
/// is sent, so `/sandbox/../v3/<configured live endpoint>` arrives as the
/// configured live route itself — which is now served through the ledger.
/// The escape guarantee is unaffected: what arrives must still be an exact
/// configured route, and normalization can only ever land on one of those,
/// never invent one.
#[tokio::test]
async fn dot_segments_normalize_to_the_exact_configured_route() {
    let fake = fake_upstream().await;
    let app = spawn_app(&fake).await;

    for (path, expected_cache) in [
        ("/sandbox/../v3/serp/google/organic/live/advanced", "miss"),
        ("/health/../v3/serp/google/organic/live/advanced", "hit"),
    ] {
        let response = post_json(app.addr, path, &serp_task(true)).await;
        let status = response.status().as_u16();
        assert_eq!(
            status, 200,
            "path {path} normalizes to the configured live route, got {status}"
        );
        let cache = response
            .headers()
            .get("X-DFS-Cache")
            .map(|v| v.to_str().expect("ascii").to_string())
            .unwrap_or_else(|| "<absent>".to_string());
        assert_eq!(cache, expected_cache, "path {path}");
    }
    // Both paths normalize to the same live route and the same request key:
    // the first paid upstream once (miss), the second was a hit and reached
    // upstream never. No path escaped the configured route list.
    assert_eq!(
        fake.calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "exactly the one legitimate upstream call"
    );
}

/// A configured route stays exact under an allowed-looking prefix: adding a
/// segment, a suffix, or using the live prefix for a free endpoint that is
/// registered at a different path is refused.
#[tokio::test]
async fn free_endpoint_paths_are_also_exact() {
    let fake = fake_upstream().await;
    let app = spawn_app(&fake).await;

    for path in [
        "/sandbox/v3/appendix/user_data/",
        "/sandbox/v3/appendix/user_data/extra",
        "/sandbox/v3/appendix/user",
        "/sandbox/v3/appendix",
        "/v3/appendix/user_data/", // live route with a trailing slash
    ] {
        let response = common::get_json(app.addr, path).await;
        let status = response.status().as_u16();
        assert_eq!(status, 403, "path {path} must be refused, got {status}");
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
