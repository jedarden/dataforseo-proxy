//! The upstream-call admission gate (plan §12): at most 10 concurrent
//! upstream calls, further calls queue up to 60 s, then 503 `busy`. Tests
//! run a smaller gate so the queue is exercised without the wait; the
//! production numbers live in `UpstreamGate::default`.

mod common;
mod fake;

use fake::{FakeConfig, FakeDfs};
use serde_json::{Value, json};

use dataforseo_proxy::{
    config::{BudgetSettings, Settings},
    http::UpstreamGate,
};
use std::time::Duration;

use common::{default_upstream, get_post_with_auth, spawn_app_with};

const PATH: &str = "/v3/serp/google/organic/live/advanced";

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

fn body_for(keyword: &str) -> Value {
    json!([{
        "keyword": keyword,
        "location_code": 2840,
        "language_code": "en",
        "depth": 10
    }])
}

/// More concurrent calls than the gate allows all proceed: the extras wait
/// in the queue for a permit instead of being refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn calls_beyond_the_gate_queue_and_proceed() {
    let fake = FakeDfs::start_with(FakeConfig {
        cost_micro: 40_000,
        delay: Duration::from_millis(300),
        ..FakeConfig::default()
    })
    .await;
    let settings = scenario_settings(&fake);
    let gate = UpstreamGate::new(10, Duration::from_secs(5));
    let app = spawn_app_with(&settings, default_upstream(&settings), gate).await;

    // Twelve distinct requests arrive together: two more than the gate.
    const CALLERS: usize = 12;
    let mut handles = Vec::new();
    for caller in 0..CALLERS {
        let addr = app.addr;
        let keyword = format!("example keyword {caller}");
        handles.push(tokio::spawn(async move {
            get_post_with_auth(addr, PATH, &body_for(&keyword), "demo").await
        }));
    }
    let mut statuses = Vec::new();
    for handle in handles {
        let response = handle.await.expect("caller task");
        statuses.push(response.status().as_u16());
    }
    assert_eq!(
        statuses,
        vec![200; CALLERS],
        "every queued call eventually proceeds: {statuses:?}"
    );
    assert_eq!(
        fake.paid_call_count(),
        CALLERS,
        "each distinct request was one upstream call"
    );
}

/// A call whose queue wait outlives the budget gets 503 `busy`, and it
/// never reserved or reached upstream.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queue_that_outlives_the_budget_returns_busy() {
    let fake = FakeDfs::start_with(FakeConfig {
        cost_micro: 40_000,
        delay: Duration::from_millis(1200), // the first call holds the permit
        ..FakeConfig::default()
    })
    .await;
    let settings = scenario_settings(&fake);
    let gate = UpstreamGate::new(1, Duration::from_millis(200));
    let app = spawn_app_with(&settings, default_upstream(&settings), gate).await;

    // The first call occupies the single permit.
    let first_caller = tokio::spawn({
        let addr = app.addr;
        async move { get_post_with_auth(addr, PATH, &body_for("example keyword first"), "demo").await }
    });
    // Wait until upstream has really taken the call.
    while fake.paid_call_count() == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // A distinct request queues behind it and outlives the 200 ms budget.
    let busy =
        get_post_with_auth(app.addr, PATH, &body_for("example keyword second"), "demo").await;
    assert_eq!(busy.status().as_u16(), 503);
    assert_eq!(
        busy.headers()
            .get("X-DFS-Proxy-Error")
            .map(|v| v.to_str().expect("ascii")),
        Some("busy")
    );
    let error: Value =
        serde_json::from_slice(&busy.bytes().await.expect("error body")).expect("§14.4 body");
    assert_eq!(error["error"]["code"], "busy");

    let first = first_caller.await.expect("first caller");
    assert_eq!(first.status().as_u16(), 200);
    assert_eq!(
        fake.paid_call_count(),
        1,
        "the busy call never reached upstream"
    );

    // The busy call left no reservation behind (it was refused before the
    // ledger was touched).
    let conn =
        rusqlite::Connection::open(app.store_dir.path().join("test.db")).expect("open ledger db");
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM ledger", [], |r| r.get(0))
        .expect("ledger rows");
    assert_eq!(rows, 1, "only the call that ran holds a ledger row");

    // A stored answer keeps working without a permit: the hit is served
    // before the gate.
    let hit = get_post_with_auth(app.addr, PATH, &body_for("example keyword first"), "demo").await;
    assert_eq!(hit.status().as_u16(), 200);
    assert_eq!(
        hit.headers()
            .get("X-DFS-Cache")
            .map(|v| v.to_str().expect("ascii")),
        Some("hit")
    );
    assert_eq!(fake.paid_call_count(), 1);
}
