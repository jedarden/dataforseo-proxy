//! Scenario 1: repeat request is free (plan §5, §14.1).
//!
//! Setup: empty store, project `demo`, $1 budget. The same live SERP
//! request is sent twice, with the JSON object keys in a different order the
//! second time. One upstream request is made; the two bodies are
//! byte-identical; the second call is a `hit` charged `0.000000`; the ledger
//! holds exactly one settled row.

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
            account_monthly_usd: "50".to_string(),
            // The project budget of the scenario: $1 for every project.
            project_monthly_usd: "1".to_string(),
            projects: Default::default(),
        },
        ..Settings::default()
    };
    settings.upstream.live_base = format!("http://{}", fake.addr);
    settings.upstream.sandbox_base = format!("http://{}", fake.addr);
    settings
}

fn request_body(keyword_first: bool) -> Value {
    // The same request twice; only the order of the object keys differs
    // (plan §7.3: keys are sorted for the request key). `example keyword`
    // and `2840` are public sandbox placeholders (constraints.md).
    if keyword_first {
        json!([{
            "keyword": "example keyword",
            "location_code": 2840,
            "language_code": "en",
            "depth": 10
        }])
    } else {
        json!([{
            "depth": 10,
            "language_code": "en",
            "location_code": 2840,
            "keyword": "example keyword"
        }])
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repeat_request_is_answered_from_storage_for_free() {
    let fake = FakeDfs::start_with(FakeConfig {
        cost_micro: 40_000, // upstream reports $0.04 per call
        ..FakeConfig::default()
    })
    .await;
    let app = spawn_app_with_settings(&scenario_settings(&fake)).await;

    // First call: a paid miss.
    let first = get_post_with_auth(app.addr, PATH, &request_body(true), "demo").await;
    assert_eq!(first.status().as_u16(), 200);
    assert_eq!(
        first
            .headers()
            .get("X-DFS-Cache")
            .map(|v| v.to_str().expect("ascii")),
        Some("miss")
    );
    assert_eq!(
        first
            .headers()
            .get("X-DFS-Charge-USD")
            .map(|v| v.to_str().expect("ascii")),
        Some("0.040000")
    );
    let first_body = first.bytes().await.expect("first body");

    // Second call: same request, keys reordered, answered from storage.
    let second = get_post_with_auth(app.addr, PATH, &request_body(false), "demo").await;
    assert_eq!(second.status().as_u16(), 200);
    let headers = second.headers().clone();
    let second_body = second.bytes().await.expect("second body");

    // The two bodies are byte-identical.
    assert_eq!(
        first_body, second_body,
        "a hit returns the stored bytes exactly"
    );

    // §14.1 headers on the hit.
    assert_eq!(
        headers
            .get("X-DFS-Cache")
            .map(|v| v.to_str().expect("ascii")),
        Some("hit")
    );
    assert_eq!(
        headers
            .get("X-DFS-Charge-USD")
            .map(|v| v.to_str().expect("ascii")),
        Some("0.000000"),
        "the hit charges nothing"
    );
    assert!(
        headers
            .get("X-DFS-Called-At")
            .map(|v| v.to_str().expect("ascii"))
            .expect("X-DFS-Called-At on a hit")
            .ends_with('Z'),
        "the hit says when the answer was bought"
    );
    assert_eq!(
        headers
            .get("X-DFS-Stored")
            .map(|v| v.to_str().expect("ascii")),
        Some("true")
    );
    let remaining: f64 = headers
        .get("X-DFS-Budget-Remaining-USD")
        .map(|v| v.to_str().expect("ascii").to_string())
        .expect("X-DFS-Budget-Remaining-USD on a hit")
        .parse()
        .expect("the remaining budget is a decimal number");
    assert!(
        (remaining - 0.96).abs() < 1e-9,
        "$1 project budget minus the $0.04 settled call: {remaining}"
    );

    // Exactly one upstream request was made.
    assert_eq!(
        fake.paid_call_count(),
        1,
        "the repeat must not reach upstream"
    );

    // The ledger holds exactly one settled row at the reported cost.
    let conn =
        rusqlite::Connection::open(app.store_dir.path().join("test.db")).expect("open ledger db");
    let (rows, states, cost): (i64, String, i64) = conn
        .query_row(
            "SELECT COUNT(*), GROUP_CONCAT(DISTINCT state), COALESCE(SUM(cost_uusd), 0)
             FROM ledger",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .expect("ledger totals");
    assert_eq!(rows, 1, "one paid call, one ledger row");
    assert_eq!(states, "settled");
    assert_eq!(cost, 40_000);

    // The stored answer keeps the proxy's tag (plan §6.2).
    let stored: Value = serde_json::from_slice(&second_body).expect("json body");
    assert!(
        stored["tasks"][0]["data"]["tag"]
            .as_str()
            .expect("tag")
            .starts_with("dfs-proxy:demo:"),
        "the proxy's tag is echoed: {stored}"
    );
}
