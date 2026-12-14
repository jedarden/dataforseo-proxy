//! X-DFS-Max-Age: the per-call reuse window (plan §14.1, §8.1 EC-11).
//!
//! `0` skips the lookup, pays, and stores a new row beside the old one; a
//! smaller value narrows the window, a larger one widens it; an unparsable
//! value is 400 `invalid_max_age`. A forced fresh call keeps both rows, and
//! a later caller without the header gets the newest one.

mod common;
mod fake;

use fake::{FakeConfig, FakeDfs};
use serde_json::{Value, json};

use dataforseo_proxy::config::{BudgetSettings, Settings};

use common::spawn_app_with_settings;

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

async fn post_with_max_age(
    addr: std::net::SocketAddr,
    body: &Value,
    max_age: Option<&str>,
) -> reqwest::Response {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("test client");
    let mut request = client
        .post(format!("http://{addr}{PATH}"))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(
            reqwest::header::AUTHORIZATION,
            "Basic ZXhhbXBsZS1wcm9qZWN0Og==",
        ); // example-project:
    if let Some(value) = max_age {
        request = request.header("X-DFS-Max-Age", value);
    }
    request
        .body(serde_json::to_vec(body).expect("serialize body"))
        .send()
        .await
        .expect("test request")
}

fn cache_of(response: &reqwest::Response) -> String {
    response
        .headers()
        .get("X-DFS-Cache")
        .map(|v| v.to_str().expect("ascii").to_string())
        .unwrap_or_else(|| "<absent>".to_string())
}

/// `X-DFS-Max-Age: 0` forces a fresh paid call and keeps both rows; the
/// next caller without the header gets the newest answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn max_age_zero_pays_again_and_keeps_both_rows() {
    let fake = FakeDfs::start_with(FakeConfig {
        cost_micro: 40_000,
        ..FakeConfig::default()
    })
    .await;
    let app = spawn_app_with_settings(&scenario_settings(&fake)).await;

    let first = post_with_max_age(app.addr, &body_for("example keyword"), None).await;
    assert_eq!(cache_of(&first), "miss");
    let first_task: Value =
        serde_json::from_slice(&first.bytes().await.expect("body")).expect("json");
    let first_id = first_task["tasks"][0]["id"].as_str().expect("task id");

    // Forced fresh: the lookup is skipped and a new answer is bought.
    let forced = post_with_max_age(app.addr, &body_for("example keyword"), Some("0")).await;
    assert_eq!(forced.status().as_u16(), 200);
    assert_eq!(cache_of(&forced), "bypass", "the lookup was skipped");
    assert_eq!(
        forced
            .headers()
            .get("X-DFS-Charge-USD")
            .map(|v| v.to_str().expect("ascii")),
        Some("0.040000"),
        "a bypass pays for its fresh answer"
    );
    let forced_task: Value =
        serde_json::from_slice(&forced.bytes().await.expect("body")).expect("json");
    assert_ne!(
        first_id,
        forced_task["tasks"][0]["id"].as_str().expect("task id"),
        "a fresh upstream call, not the stored answer"
    );
    assert_eq!(fake.paid_call_count(), 2);

    // Both rows are kept for the same key.
    assert_eq!(
        common::stored_row_count(&app.store_dir),
        2,
        "a forced fresh call is stored beside the old one"
    );

    // A caller without the header gets the newest answer.
    let plain = post_with_max_age(app.addr, &body_for("example keyword"), None).await;
    assert_eq!(cache_of(&plain), "hit");
    let plain_task: Value =
        serde_json::from_slice(&plain.bytes().await.expect("body")).expect("json");
    assert_eq!(
        plain_task["tasks"][0]["id"].as_str().expect("task id"),
        forced_task["tasks"][0]["id"].as_str().expect("task id"),
        "the newest stored answer wins"
    );
    assert_eq!(fake.paid_call_count(), 2);

    // The ledger settled both paid calls and nothing else.
    let conn =
        rusqlite::Connection::open(app.store_dir.path().join("test.db")).expect("open ledger db");
    let (rows, settled): (i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(state = 'settled'), 0) FROM ledger",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("ledger totals");
    assert_eq!(rows, 2);
    assert_eq!(settled, 2);
}

/// A narrowed window pays again when the stored answer is too old for the
/// caller, even though it is inside the configured window.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_narrowed_window_pays_when_the_stored_answer_is_too_old() {
    let fake = FakeDfs::start().await;
    let app = spawn_app_with_settings(&scenario_settings(&fake)).await;

    let first = post_with_max_age(app.addr, &body_for("example keyword"), None).await;
    assert_eq!(cache_of(&first), "miss");

    // Age the stored answer to one day — inside the configured 30 days but
    // outside the one hour the caller asks for. `strftime` writes the RFC
    // 3339 UTC shape the store parses (EC-07: stored UTC times).
    let conn =
        rusqlite::Connection::open(app.store_dir.path().join("test.db")).expect("open ledger db");
    conn.execute(
        "UPDATE responses SET called_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-1 day')",
        [],
    )
    .expect("age the row");

    let narrowed = post_with_max_age(app.addr, &body_for("example keyword"), Some("3600")).await;
    assert_eq!(narrowed.status().as_u16(), 200);
    assert_eq!(
        cache_of(&narrowed),
        "miss",
        "a day-old answer is outside the one-hour window"
    );
    assert_eq!(fake.paid_call_count(), 2);

    // Without the header, the (freshly stored) answer is a hit again.
    let plain = post_with_max_age(app.addr, &body_for("example keyword"), None).await;
    assert_eq!(cache_of(&plain), "hit");
}

/// A widened window reaches answers older than the configured window.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_widened_window_reaches_an_older_answer() {
    let fake = FakeDfs::start().await;
    let app = spawn_app_with_settings(&scenario_settings(&fake)).await;

    let first = post_with_max_age(app.addr, &body_for("example keyword"), None).await;
    assert_eq!(cache_of(&first), "miss");
    let answer: Value = serde_json::from_slice(&first.bytes().await.expect("body")).expect("json");

    // Age the stored answer to 40 days — outside the configured 30-day
    // window, inside the 90 days the caller accepts. It is the only row, so
    // the widened lookup reaches exactly it.
    let conn =
        rusqlite::Connection::open(app.store_dir.path().join("test.db")).expect("open ledger db");
    conn.execute(
        "UPDATE responses SET called_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-40 days')",
        [],
    )
    .expect("age the row");

    let widened = post_with_max_age(app.addr, &body_for("example keyword"), Some("7776000")).await;
    assert_eq!(widened.status().as_u16(), 200);
    assert_eq!(
        cache_of(&widened),
        "hit",
        "the widened window reaches the 40-day answer"
    );
    let charge = widened
        .headers()
        .get("X-DFS-Charge-USD")
        .map(|v| v.to_str().expect("ascii").to_string());
    let widened_task: Value =
        serde_json::from_slice(&widened.bytes().await.expect("body")).expect("json");
    assert_eq!(
        widened_task["tasks"][0]["id"], answer["tasks"][0]["id"],
        "the widened hit serves the old answer"
    );
    assert_eq!(charge.as_deref(), Some("0.000000"));
    assert_eq!(fake.paid_call_count(), 1, "a widened hit does not pay");

    // Without the header, the same request misses and pays: 40 days is
    // outside the configured window.
    let plain = post_with_max_age(app.addr, &body_for("example keyword"), None).await;
    assert_eq!(cache_of(&plain), "miss");
    assert_eq!(fake.paid_call_count(), 2);
}

/// An unparsable or negative header is 400 `invalid_max_age` (§14.4).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invalid_max_age_is_refused() {
    let fake = FakeDfs::start().await;
    let app = spawn_app_with_settings(&scenario_settings(&fake)).await;

    for bad in ["abc", "-5", "1.5", ""] {
        let response = post_with_max_age(app.addr, &body_for("example keyword"), Some(bad)).await;
        assert_eq!(response.status().as_u16(), 400, "max-age {bad:?}");
        assert_eq!(
            response
                .headers()
                .get("X-DFS-Proxy-Error")
                .map(|v| v.to_str().expect("ascii")),
            Some("invalid_max_age"),
            "max-age {bad:?}"
        );
    }
    // Nothing was bought and nothing reached upstream.
    assert_eq!(fake.paid_call_count(), 0);
}

/// The sandbox route honours the same header (EC-14: stored under its own
/// keys), and a forced fresh sandbox call is free.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sandbox_route_honours_the_header() {
    let fake = FakeDfs::start().await;
    let app = spawn_app_with_settings(&scenario_settings(&fake)).await;

    let path = "/sandbox/v3/serp/google/organic/live/advanced";
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("test client");
    let send = |max_age: Option<String>| {
        let client = client.clone();
        let addr = app.addr;
        let body = serde_json::to_vec(&body_for("example keyword")).expect("body");
        async move {
            let mut request = client
                .post(format!("http://{addr}{path}"))
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header(
                    reqwest::header::AUTHORIZATION,
                    "Basic ZXhhbXBsZS1wcm9qZWN0Og==",
                ); // example-project:
            if let Some(value) = max_age {
                request = request.header("X-DFS-Max-Age", value);
            }
            request.body(body).send().await.expect("sandbox request")
        }
    };

    let first = send(None).await;
    assert_eq!(common::cache_header(&first), "miss");
    let second = send(None).await;
    assert_eq!(common::cache_header(&second), "hit");
    assert_eq!(
        second
            .headers()
            .get("X-DFS-Charge-USD")
            .map(|v| v.to_str().expect("ascii")),
        Some("0.000000"),
        "a sandbox hit is free"
    );

    let forced = send(Some("0".to_string())).await;
    assert_eq!(common::cache_header(&forced), "bypass");
    assert_eq!(fake.paid_call_count(), 2, "a fresh sandbox call was made");
    assert_eq!(
        common::stored_row_count(&app.store_dir),
        2,
        "both sandbox answers are stored under their own key"
    );
}
