//! Scenario 3: identical concurrent requests (plan §5, §6.3).
//!
//! Twenty identical requests arrive together while upstream takes 2 s. The
//! per-key lock single-flights them: one upstream request, twenty identical
//! bodies, one charge.

mod common;
mod fake;

use fake::{FakeConfig, FakeDfs};
use serde_json::json;

use dataforseo_proxy::config::{BudgetSettings, Settings};

use common::{get_post_with_auth, spawn_app_with_settings};

const PATH: &str = "/v3/serp/google/organic/live/advanced";

fn request_body() -> serde_json::Value {
    json!([{
        "keyword": "example keyword",
        "location_code": 2840,
        "language_code": "en",
        "depth": 10
    }])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn twenty_identical_arrivals_share_one_paid_call() {
    let fake = FakeDfs::start_with(FakeConfig {
        cost_micro: 40_000, // upstream reports $0.04 per call
        delay: std::time::Duration::from_secs(2),
        ..FakeConfig::default()
    })
    .await;
    let mut settings = Settings {
        budget: BudgetSettings {
            account_monthly_usd: "50".to_string(),
            project_monthly_usd: "1".to_string(),
            projects: Default::default(),
        },
        ..Settings::default()
    };
    settings.upstream.live_base = format!("http://{}", fake.addr);
    settings.upstream.sandbox_base = format!("http://{}", fake.addr);
    let app = spawn_app_with_settings(&settings).await;

    // Twenty identical requests arrive together.
    const CALLERS: usize = 20;
    let mut handles = Vec::new();
    for _ in 0..CALLERS {
        let addr = app.addr;
        handles.push(tokio::spawn(async move {
            let response = get_post_with_auth(addr, PATH, &request_body(), "demo").await;
            let status = response.status().as_u16();
            let cache = response
                .headers()
                .get("X-DFS-Cache")
                .map(|v| v.to_str().expect("ascii").to_string());
            let charge = response
                .headers()
                .get("X-DFS-Charge-USD")
                .map(|v| v.to_str().expect("ascii").to_string());
            let body = response.bytes().await.expect("body");
            (status, cache, charge, body)
        }));
    }
    let mut results = Vec::new();
    for handle in handles {
        results.push(handle.await.expect("caller task"));
    }
    assert_eq!(results.len(), CALLERS);

    // Every caller got a 200 with a byte-identical body.
    let (_, _, _, first_body) = &results[0];
    for (status, _, _, body) in &results {
        assert_eq!(*status, 200, "every arrival is answered");
        assert_eq!(body, first_body, "all twenty bodies are identical");
    }

    // Exactly one upstream request was made.
    assert_eq!(
        fake.paid_call_count(),
        1,
        "identical arrivals share one paid call"
    );

    // One miss (the call that paid) and nineteen hits (§14.1).
    let misses = results
        .iter()
        .filter(|(_, cache, _, _)| cache.as_deref() == Some("miss"))
        .count();
    let hits = results
        .iter()
        .filter(|(_, cache, _, _)| cache.as_deref() == Some("hit"))
        .count();
    assert_eq!(misses, 1, "exactly one caller paid: {results:?}");
    assert_eq!(hits, CALLERS - 1);
    for (_, _, charge, _) in results
        .iter()
        .filter(|(_, c, _, _)| c.as_deref() == Some("hit"))
    {
        assert_eq!(charge.as_deref(), Some("0.000000"), "a hit charges nothing");
    }
    let paid_charge = results
        .iter()
        .find(|(_, cache, _, _)| cache.as_deref() == Some("miss"))
        .and_then(|(_, _, charge, _)| charge.as_deref());
    assert_eq!(paid_charge, Some("0.040000"));

    // One charge: a single settled ledger row at the reported cost.
    let conn =
        rusqlite::Connection::open(app.store_dir.path().join("test.db")).expect("open ledger db");
    let (rows, settled, cost): (i64, i64, i64) = conn
        .query_row(
            "SELECT COUNT(*),
                    COALESCE(SUM(state = 'settled'), 0),
                    COALESCE(SUM(COALESCE(cost_uusd, reserved_uusd)), 0)
             FROM ledger",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .expect("ledger totals");
    assert_eq!(rows, 1, "one charge: one ledger row");
    assert_eq!(settled, 1);
    assert_eq!(cost, 40_000);

    // A later identical request is a hit too — the answer is reusable.
    let later = get_post_with_auth(app.addr, PATH, &request_body(), "demo").await;
    assert_eq!(
        later
            .headers()
            .get("X-DFS-Cache")
            .map(|v| v.to_str().expect("ascii")),
        Some("hit")
    );
    assert_eq!(fake.paid_call_count(), 1);
}
