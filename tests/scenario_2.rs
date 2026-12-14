//! Scenario 2: budget stops a loop (plan §5, §3, §6.2, §8.3 invariant 2).
//!
//! Setup: account budget $0.10; the SERP endpoint's `max_cost_usd` is $0.05;
//! upstream reports $0.04 per call. Ten concurrent callers send distinct
//! requests in a loop. The budget must stop the loop: refused calls get
//! HTTP 402 `budget_exceeded` and never reach upstream, and settled plus
//! reserved spend never passes $0.10 at any moment. A request that was
//! already paid still returns its stored answer.

mod common;
mod fake;

use fake::{FakeConfig, FakeDfs};
use serde_json::{Value, json};

use dataforseo_proxy::config::{BudgetSettings, Settings};

use common::{get_post_with_auth, spawn_app_with_settings};

const PATH: &str = "/v3/serp/google/organic/live/advanced";

fn scenario_settings(fake: &FakeDfs) -> Settings {
    let mut settings = Settings {
        budget: BudgetSettings {
            account_monthly_usd: "0.10".to_string(),
            project_monthly_usd: "10".to_string(), // high: only the account binds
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

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn budget_stops_a_loop_of_distinct_requests() {
    let fake = FakeDfs::start_with(FakeConfig {
        cost_micro: 40_000, // upstream reports $0.04 per call
        ..FakeConfig::default()
    })
    .await;
    let settings = scenario_settings(&fake);
    let app = spawn_app_with_settings(&settings).await;

    // One request is paid and stored *before* the loop: repeating it at the
    // end proves a stored answer still answers when the budget is exhausted
    // (a keyword the loop refused has nothing stored to hit).
    const SEED: &str = "example keyword seed";
    let seed = get_post_with_auth(app.addr, PATH, &body_for(SEED), "loop-project").await;
    assert_eq!(seed.status().as_u16(), 200);
    assert_eq!(
        seed.headers()
            .get("X-DFS-Cache")
            .map(|v| v.to_str().expect("ascii")),
        Some("miss")
    );

    // Ten concurrent callers, six distinct requests each (none repeats the
    // seed, so every loop request is new).
    const CALLERS: usize = 10;
    const EACH: usize = 6;
    let mut handles = Vec::new();
    for caller in 0..CALLERS {
        let addr = app.addr;
        handles.push(tokio::spawn(async move {
            let mut results = Vec::new();
            for i in 0..EACH {
                let keyword = format!("example keyword {caller}-{i}");
                let response =
                    get_post_with_auth(addr, PATH, &body_for(&keyword), "loop-project").await;
                let status = response.status().as_u16();
                let error = response
                    .headers()
                    .get("X-DFS-Proxy-Error")
                    .map(|v| v.to_str().expect("ascii").to_string());
                let charge = response
                    .headers()
                    .get("X-DFS-Charge-USD")
                    .map(|v| v.to_str().expect("ascii").to_string());
                let cache = response
                    .headers()
                    .get("X-DFS-Cache")
                    .map(|v| v.to_str().expect("ascii").to_string());
                results.push((status, error, charge, cache));
            }
            results
        }));
    }
    let mut all = Vec::new();
    for handle in handles {
        all.extend(handle.await.expect("caller task"));
    }
    let attempts = CALLERS * EACH;
    assert_eq!(all.len(), attempts);

    // Budget math: each reservation is the $0.05 maximum, upstream settles
    // at $0.04. The seed settled $0.04, so $0.10 buys exactly one loop
    // reservation more (0.04 + 0.05 fits; 0.08 + 0.05 does not): the seed
    // and one loop call in total.
    let paid = all.iter().filter(|(s, _, _, _)| *s == 200).count();
    let refused = all.iter().filter(|(s, _, _, _)| *s == 402).count();
    assert_eq!(paid, 1, "only one loop call fits after the seed: {all:?}");
    assert_eq!(refused, attempts - paid);

    // Every refusal is the §14.4 shape with code budget_exceeded, and none
    // of the refused calls reached upstream.
    for (_, error, _, _) in all.iter().filter(|(s, _, _, _)| *s == 402) {
        assert_eq!(error.as_deref(), Some("budget_exceeded"), "{all:?}");
    }
    assert_eq!(
        fake.paid_call_count(),
        2,
        "the seed and one loop call only; refused calls never reach upstream"
    );

    // Paid answers are misses carrying the settled charge.
    for (_, error, charge, cache) in &all {
        if *error == Some("budget_exceeded".to_string()) {
            continue;
        }
        assert_eq!(cache.as_deref(), Some("miss"), "distinct requests miss");
        assert_eq!(charge.as_deref(), Some("0.040000"), "{all:?}");
    }

    // The ledger never passed the budget: counted spend (settled plus
    // reserved, every state) is exactly the two settled calls.
    let db = open_ledger(&app);
    let (spend, states): (i64, String) = db
        .query_row(
            "SELECT COALESCE(SUM(COALESCE(cost_uusd, reserved_uusd)), 0),
                    (SELECT GROUP_CONCAT(DISTINCT state) FROM ledger)
             FROM ledger",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("ledger totals");
    assert_eq!(spend, 80_000, "two settled calls at $0.04");
    assert!(spend <= 100_000, "spend {spend} must stay within $0.10");
    assert_eq!(states, "settled");

    // Repeating an earlier request still returns its stored answer, even
    // with the budget exhausted.
    let repeat = get_post_with_auth(app.addr, PATH, &body_for(SEED), "loop-project").await;
    assert_eq!(
        repeat.status().as_u16(),
        200,
        "a stored answer is not refused"
    );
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
        Some("0.000000"),
        "a hit charges nothing"
    );
    assert_eq!(
        fake.paid_call_count(),
        2,
        "the repeat must not reach upstream"
    );

    // The 402 body names the budget and when it resets.
    let refused_response = get_post_with_auth(
        app.addr,
        PATH,
        &body_for("example keyword zzz"),
        "loop-project",
    )
    .await;
    assert_eq!(refused_response.status().as_u16(), 402);
    let text = refused_response.text().await.expect("body");
    assert!(text.contains("account monthly budget"), "{text}");
    assert!(text.contains("resets"), "{text}");
}

/// A response without a usable cost is stored, not reused, and the
/// reservation counts in full as `unknown` (EC-04, plan §8.2).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_response_without_cost_counts_until_reconciled() {
    let fake = FakeDfs::start().await;
    // An upstream error whose body carries no `cost` (EC-04): the proxy
    // cannot price it, stores it, never reuses it, and counts the
    // reservation in full until reconciliation.
    fake.set_http_status(502);
    fake.set_no_cost(true);
    let settings = scenario_settings(&fake);
    let app = spawn_app_with_settings(&settings).await;

    let response =
        get_post_with_auth(app.addr, PATH, &body_for("example keyword nocost"), "demo").await;
    assert_eq!(response.status().as_u16(), 502);
    assert_eq!(
        response
            .headers()
            .get("X-DFS-Charge-USD")
            .map(|v| v.to_str().expect("ascii")),
        Some("0.050000"),
        "an unknown counts the reservation until reconciled"
    );
    let db = open_ledger(&app);
    let (state, reserved, cost, stored): (String, i64, Option<i64>, i64) = db
        .query_row(
            "SELECT l.state, l.reserved_uusd, l.cost_uusd,
                    (SELECT COUNT(*) FROM responses)
             FROM ledger l",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .expect("row");
    assert_eq!((state.as_str(), reserved, cost), ("unknown", 50_000, None));
    assert_eq!(stored, 1, "every response to a paid request is stored");
}

/// HTTP 200 with a failed task (40501) passes through, is stored, is never
/// reused, and settles at the reported cost (EC-05).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_task_settles_at_reported_cost_and_is_not_reused() {
    let fake = FakeDfs::start_with(FakeConfig {
        cost_micro: 40_000,
        task_status: 40_501,
        ..FakeConfig::default()
    })
    .await;
    let settings = scenario_settings(&fake);
    let app = spawn_app_with_settings(&settings).await;

    let keyword = "example keyword failed";
    let first = get_post_with_auth(app.addr, PATH, &body_for(keyword), "demo").await;
    assert_eq!(first.status().as_u16(), 200, "HTTP 200 with a failed task");
    let body: Value =
        serde_json::from_slice(&first.bytes().await.expect("body")).expect("json body");
    assert_eq!(body["tasks"][0]["status_code"], 40_501);

    let second = get_post_with_auth(app.addr, PATH, &body_for(keyword), "demo").await;
    assert_eq!(
        second
            .headers()
            .get("X-DFS-Cache")
            .map(|v| v.to_str().expect("ascii")),
        Some("miss"),
        "a failed task is never reused"
    );
    assert_eq!(fake.paid_call_count(), 2, "both calls paid");

    let db = open_ledger(&app);
    let rows: Vec<(String, i64)> = db
        .prepare("SELECT state, COALESCE(cost_uusd, reserved_uusd) FROM ledger")
        .expect("prepare")
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows");
    assert_eq!(
        rows,
        vec![
            ("settled".to_string(), 40_000),
            ("settled".to_string(), 40_000)
        ],
        "each failed task settles at its reported cost"
    );

    // The response body keeps the proxy's tag (plan §6.2).
    assert!(
        body["tasks"][0]["data"]["tag"]
            .as_str()
            .expect("tag")
            .starts_with("dfs-proxy:demo:"),
        "the proxy's tag is echoed: {body}"
    );
}

fn open_ledger(app: &common::TestApp) -> rusqlite::Connection {
    rusqlite::Connection::open(app.store_dir.path().join("test.db")).expect("open ledger db")
}
