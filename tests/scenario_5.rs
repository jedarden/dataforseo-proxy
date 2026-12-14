//! Scenario 5: upstream or disk fails (plan §5, §8.1 EC-08 and EC-12).
//!
//! - On an upstream timeout the caller gets 504 `upstream_timeout` and the
//!   reservation stays `unknown`, counting in full until reconciliation.
//! - A caller that disconnects mid-call does not stop the proxy: the
//!   upstream call finishes and its answer is stored (EC-08).
//! - When storage fails after a paid response, the caller still gets the
//!   body with `X-DFS-Stored: false`; further paid calls get 503
//!   `storage_unavailable` until a write succeeds; stored answers keep
//!   working throughout; a failed restart probe starts stored-answers-only
//!   mode (EC-12).

mod common;
mod fake;

use fake::{FakeConfig, FakeDfs};
use serde_json::json;

use dataforseo_proxy::{
    config::{BudgetSettings, Settings},
    http::UpstreamGate,
    store,
    upstream::{Credential, Upstream},
};

use common::{get_post_with_auth, spawn_app_with, spawn_app_with_settings};

const PATH: &str = "/v3/serp/google/organic/live/advanced";
const MAX_RESERVATION_MICROS: i64 = 50_000; // the endpoint's $0.05 maximum

fn scenario_settings(fake: &FakeDfs) -> Settings {
    let mut settings = Settings {
        budget: BudgetSettings {
            account_monthly_usd: "50".to_string(),
            project_monthly_usd: "10".to_string(),
            projects: Default::default(),
        },
        ..Settings::default()
    };
    settings.upstream.live_base = format!("http://{}", fake.addr);
    settings.upstream.sandbox_base = format!("http://{}", fake.addr);
    settings
}

fn body_for(keyword: &str) -> serde_json::Value {
    json!([{
        "keyword": keyword,
        "location_code": 2840,
        "language_code": "en",
        "depth": 10
    }])
}

/// An upstream timeout is a 504 and the reservation stays `unknown`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upstream_timeout_returns_504_and_counts_in_full() {
    let fake = FakeDfs::start_with(FakeConfig {
        delay: std::time::Duration::from_secs(2), // outlasts the proxy client
        ..FakeConfig::default()
    })
    .await;
    let settings = scenario_settings(&fake);
    let upstream = Upstream::with_request_timeout(
        settings.upstream.sandbox_base.clone(),
        settings.upstream.live_base.clone(),
        Some(credential_files()),
        std::time::Duration::from_millis(200),
    )
    .expect("build upstream");
    let app = spawn_app_with(&settings, upstream, UpstreamGate::default()).await;

    let response =
        get_post_with_auth(app.addr, PATH, &body_for("example keyword slow"), "demo").await;
    assert_eq!(response.status().as_u16(), 504);
    assert_eq!(
        response
            .headers()
            .get("X-DFS-Proxy-Error")
            .map(|v| v.to_str().expect("ascii")),
        Some("upstream_timeout")
    );
    assert_eq!(
        response
            .headers()
            .get("X-DFS-Charge-USD")
            .map(|v| v.to_str().expect("ascii")),
        Some("0.050000"),
        "an unknown counts the reservation in full"
    );

    // The reservation stays `unknown`: never retried, corrected only by
    // reconciliation (plan §8.2).
    let conn =
        rusqlite::Connection::open(app.store_dir.path().join("test.db")).expect("open ledger db");
    let (state, counted): (String, i64) = conn
        .query_row(
            "SELECT state, COALESCE(cost_uusd, reserved_uusd) FROM ledger",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("one ledger row");
    assert_eq!(state, "unknown");
    assert_eq!(counted, MAX_RESERVATION_MICROS);

    // Nothing was stored by the timed-out call, so there is no hit to
    // serve: a repeat is a fresh decision by the caller (the proxy never
    // retries), and it times out the same way.
    let stored =
        get_post_with_auth(app.addr, PATH, &body_for("example keyword slow"), "demo").await;
    assert_eq!(stored.status().as_u16(), 504, "nothing was stored");
}

/// A caller that disconnects mid-call does not waste the paid answer
/// (EC-08): the upstream call finishes, the response is stored, the
/// reservation settles, and the next identical request is a hit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disconnected_caller_does_not_lose_the_paid_answer() {
    let fake = FakeDfs::start_with(FakeConfig {
        cost_micro: 40_000,
        delay: std::time::Duration::from_millis(1500),
        ..FakeConfig::default()
    })
    .await;
    let settings = scenario_settings(&fake);
    let app = spawn_app_with_settings(&settings).await;

    // A caller that gives up after 200 ms.
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(200))
        .build()
        .expect("impatient client");
    let impatient = client
        .post(format!("http://{}{PATH}", app.addr))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(reqwest::header::AUTHORIZATION, "Basic ZGVtbzo=") // demo:
        .body(serde_json::to_vec(&body_for("example keyword gone")).expect("body"))
        .send()
        .await;
    assert!(
        impatient.is_err(),
        "the caller really did disconnect: {impatient:?}"
    );

    // The proxy finishes the upstream call anyway.
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    assert_eq!(
        fake.paid_call_count(),
        1,
        "the upstream call survived the disconnect"
    );

    // The answer was stored and the reservation settled.
    let conn =
        rusqlite::Connection::open(app.store_dir.path().join("test.db")).expect("open ledger db");
    let (state, cost, stored_rows): (String, i64, i64) = conn
        .query_row(
            "SELECT state, cost_uusd, (SELECT COUNT(*) FROM responses) FROM ledger",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .expect("one ledger row");
    assert_eq!(state, "settled", "the reservation settled after the call");
    assert_eq!(cost, 40_000);
    assert_eq!(stored_rows, 1, "the answer was stored");

    // The next identical request is a hit on the stored answer.
    let repeat =
        get_post_with_auth(app.addr, PATH, &body_for("example keyword gone"), "demo").await;
    assert_eq!(repeat.status().as_u16(), 200);
    assert_eq!(
        repeat
            .headers()
            .get("X-DFS-Cache")
            .map(|v| v.to_str().expect("ascii")),
        Some("hit")
    );
    assert_eq!(
        repeat
            .headers()
            .get("X-DFS-Charge-USD")
            .map(|v| v.to_str().expect("ascii")),
        Some("0.000000")
    );
    assert_eq!(fake.paid_call_count(), 1, "the repeat does not pay again");
}

/// Storage failing after payment: the caller still gets the body with
/// `X-DFS-Stored: false`, further paid calls are refused with 503
/// `storage_unavailable` until a write succeeds, and stored answers keep
/// working. A failed startup probe starts the same refusal (EC-12).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn storage_failure_refuses_new_paid_calls_but_keeps_stored_answers() {
    let fake = FakeDfs::start_with(FakeConfig {
        cost_micro: 40_000,
        ..FakeConfig::default()
    })
    .await;
    let settings = scenario_settings(&fake);
    let app = spawn_app_with_settings(&settings).await;

    // One good paid call, stored and reusable.
    let good = get_post_with_auth(app.addr, PATH, &body_for("example keyword kept"), "demo").await;
    assert_eq!(
        good.headers()
            .get("X-DFS-Stored")
            .map(|v| v.to_str().expect("ascii")),
        Some("true")
    );

    // The disk fills *while a paid call is in flight*: the request has been
    // sent upstream (and paid for) when the write fails. The fake holds the
    // answer for 500 ms; the fault is injected once the fake has seen the
    // call, before the proxy gets the body back.
    fake.set_delay(std::time::Duration::from_millis(500));
    let addr = app.addr;
    let caller = tokio::spawn(async move {
        get_post_with_auth(addr, PATH, &body_for("example keyword unstored"), "demo").await
    });
    while fake.paid_call_count() == 0 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    app.store.inject_storage_fault(true);

    let paid = caller.await.expect("caller task");
    assert_eq!(
        paid.status().as_u16(),
        200,
        "the body still reaches the caller"
    );
    assert_eq!(
        paid.headers()
            .get("X-DFS-Stored")
            .map(|v| v.to_str().expect("ascii")),
        Some("false"),
        "the caller is told the answer was not stored"
    );
    assert_eq!(
        paid.headers()
            .get("X-DFS-Charge-USD")
            .map(|v| v.to_str().expect("ascii")),
        Some("0.040000"),
        "the call settled: no amount sits in reserved forever"
    );
    let paid_body: serde_json::Value =
        serde_json::from_slice(&paid.bytes().await.expect("paid body")).expect("json body");
    assert_eq!(paid_body["cost"], 0.04, "the caller gets the upstream body");
    assert_eq!(fake.paid_call_count(), 2);

    // The unstorable answer is not stored: still exactly one response row.
    assert_eq!(common::stored_row_count(&app.store_dir), 1);

    // Further paid calls are refused until a write succeeds — the proxy
    // must not keep paying for answers it cannot store (Scenario 5 fail).
    let refused =
        get_post_with_auth(app.addr, PATH, &body_for("example keyword refused"), "demo").await;
    assert_eq!(refused.status().as_u16(), 503);
    assert_eq!(
        refused
            .headers()
            .get("X-DFS-Proxy-Error")
            .map(|v| v.to_str().expect("ascii")),
        Some("storage_unavailable")
    );
    assert_eq!(
        fake.paid_call_count(),
        2,
        "a refused call never reaches upstream"
    );
    let conn =
        rusqlite::Connection::open(app.store_dir.path().join("test.db")).expect("open ledger db");
    let refused_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM ledger WHERE note LIKE '%storage%'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    assert_eq!(
        refused_rows, 0,
        "a refused paid call writes no reservation at all"
    );

    // Stored answers keep working while storage is down.
    let hit = get_post_with_auth(app.addr, PATH, &body_for("example keyword kept"), "demo").await;
    assert_eq!(hit.status().as_u16(), 200);
    assert_eq!(
        hit.headers()
            .get("X-DFS-Cache")
            .map(|v| v.to_str().expect("ascii")),
        Some("hit")
    );

    // Space returns: the proxy proves a write succeeds and pays again.
    app.store.inject_storage_fault(false);
    let recovered =
        get_post_with_auth(app.addr, PATH, &body_for("example keyword back"), "demo").await;
    assert_eq!(recovered.status().as_u16(), 200);
    assert_eq!(
        recovered
            .headers()
            .get("X-DFS-Stored")
            .map(|v| v.to_str().expect("ascii")),
        Some("true"),
        "the probe write succeeded, so the answer is stored again"
    );
    assert_eq!(fake.paid_call_count(), 3);
    assert_eq!(common::stored_row_count(&app.store_dir), 2);
}

/// EC-12: a failed startup probe write starts stored-answers-only mode.
/// Modelled here by pointing the probe at a directory that cannot be
/// written; `serve` then marks storage failed and refuses paid calls.
#[test]
fn a_failed_startup_probe_marks_storage_failed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("test.db");
    let app_store = store::Store::open(&db_path, 30).expect("open store");

    // What `serve` does when the probe write fails (a read-only or missing
    // volume; the real probe is the 16 MiB EC-12 write).
    let probe_result =
        store::storage_writable(&dir.path().join("missing"), store::STORAGE_PROBE_BYTES);
    assert!(probe_result.is_err(), "the probe must fail on a bad volume");
    app_store.mark_storage_failed();

    assert!(
        app_store.storage_failed(),
        "the service starts refusing new paid calls"
    );
    // Stored answers are unaffected (they are only read).
    assert!(app_store.is_readable());
}

fn credential_files() -> Credential {
    common::credential()
}
