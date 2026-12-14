//! The §14.2 proxy endpoints and §13.2 import (bead: spend, stored-response,
//! status and metrics routes, and import).
//!
//! Acceptance, as the bead states it: with the default configuration the
//! import route answers 404; importing the same file twice stores one row;
//! an imported response answers a matching request as a hit; `/v1/spend`
//! adds up to the ledger; `/ready` stays 200 while the credential is
//! rejected. Every fixture here is synthetic — `example keyword`, fake task
//! ids, made-up projects (constraints.md) — and no call reaches DataForSEO.

mod common;
mod fake;

use std::io::Write as _;

use fake::FakeDfs;
use flate2::{Compression, write::GzEncoder};
use serde_json::{Value, json};

use dataforseo_proxy::config::Settings;

const PATH: &str = "/v3/serp/google/organic/live/advanced";

/// Settings pointing both upstream hosts at `fake`.
fn fake_settings(fake: &FakeDfs) -> Settings {
    let mut settings = Settings::default();
    settings.upstream.sandbox_base = format!("http://{}", fake.addr);
    settings.upstream.live_base = format!("http://{}", fake.addr);
    settings
}

/// A synthetic saved response in the §13.2 import shape: what an operator's
/// earlier exports hold. Task keys are deliberately in a different order
/// than [`common::serp_task`] emits, to prove the request key canonicalizes.
fn saved_record(task_id: &str, cost_micro: i64, called_at: &str) -> Value {
    json!({
        "called_at_utc": called_at,
        "endpoint": PATH,
        "request": [{
            "depth": 10,
            "location_code": 2840,
            "keyword": "example keyword",
            "language_code": "en"
        }],
        "response": {
            "status_code": 20000,
            "status_message": "Ok.",
            "cost": cost_micro as f64 / 1_000_000.0,
            "tasks": [{
                "id": task_id,
                "status_code": 20000,
                "status_message": "Ok.",
                "cost": cost_micro as f64 / 1_000_000.0,
                "result_count": 0,
                "result": []
            }]
        }
    })
}

fn gzip_bytes(data: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).expect("gzip write");
    encoder.finish().expect("gzip finish")
}

/// The `called_at_utc` an import fixture needs to be reusable right now.
fn now_stamp() -> String {
    dataforseo_proxy::store::now_rfc3339()
}

#[tokio::test]
async fn the_default_configuration_answers_404_on_the_import_route() {
    let fake = FakeDfs::start().await;
    let app = common::spawn_app_with_settings(&fake_settings(&fake)).await; // default settings: import off
    let response = common::post_raw(app.addr, "/v1/import", b"{}".to_vec()).await;
    assert_eq!(response.status().as_u16(), 404, "plan §11: route is a 404");
    assert_eq!(common::proxy_error_code(&response), json!("not_found"));
    assert_eq!(
        common::proxy_error_body(response).await["error"]["retryable"],
        json!(false)
    );
}

#[tokio::test]
async fn importing_the_same_file_twice_stores_one_row() {
    let fake = FakeDfs::start().await;
    let mut settings = fake_settings(&fake);
    settings.import.enabled = true;
    let app = common::spawn_app_with_settings(&settings).await;

    let record = saved_record("fake-task-import-1", 40_000, &now_stamp());
    let first = common::post_json(app.addr, "/v1/import", &record).await;
    assert_eq!(first.status().as_u16(), 200);
    let first = common::json_body(first).await;
    assert_eq!(first["status"], json!("imported"));

    let second = common::post_json(app.addr, "/v1/import", &record).await;
    assert_eq!(second.status().as_u16(), 200);
    assert_eq!(
        common::json_body(second).await["status"],
        json!("already_imported")
    );

    // Re-posting the gzipped bytes scripts/import.sh sends is the same no-op.
    let gzipped = gzip_bytes(record.to_string().as_bytes());
    let third = common::post_raw(app.addr, "/v1/import", gzipped).await;
    assert_eq!(third.status().as_u16(), 200);
    assert_eq!(
        common::json_body(third).await["status"],
        json!("already_imported")
    );

    assert_eq!(
        common::stored_row_count(&app.store_dir),
        1,
        "plan §13.2: re-running the import stores no second row"
    );
}

#[tokio::test]
async fn an_imported_response_answers_a_matching_request_as_a_hit() {
    let fake = FakeDfs::start().await;
    let mut settings = fake_settings(&fake);
    settings.import.enabled = true;
    let app = common::spawn_app_with_settings(&settings).await;

    // Keys in a different order than the caller's request: the same task.
    let record = saved_record("fake-task-import-2", 40_000, &now_stamp());
    let imported = common::post_json(app.addr, "/v1/import", &record).await;
    assert_eq!(
        common::json_body(imported).await["status"],
        json!("imported")
    );

    // A live call for the same task must be answered from storage: no
    // upstream call, `X-DFS-Cache: hit`, `X-DFS-Charge-USD: 0.000000`.
    let hit = common::get_post_with_auth(app.addr, PATH, &common::serp_task(true), "demo").await;
    assert_eq!(hit.status().as_u16(), 200);
    assert_eq!(common::cache_header(&hit), "hit");
    assert_eq!(
        hit.headers()
            .get("X-DFS-Charge-USD")
            .map(|v| v.to_str().expect("ascii").to_string()),
        Some("0.000000".to_string())
    );
    assert_eq!(
        fake.paid_call_count(),
        0,
        "an imported answer must not trigger a paid call"
    );
    let hit_body = common::json_body(hit).await;
    assert_eq!(hit_body["tasks"][0]["id"], json!("fake-task-import-2"));

    // A different task still pays: the import did not poison the store.
    let other = json!([{ "keyword": "another example keyword", "location_code": 2840 }]);
    let miss = common::get_post_with_auth(app.addr, PATH, &other, "demo").await;
    assert_eq!(common::cache_header(&miss), "miss");
    assert_eq!(fake.paid_call_count(), 1);
}

#[tokio::test]
async fn import_refuses_unknown_fields_unconfigured_endpoints_and_broken_records() {
    let fake = FakeDfs::start().await;
    let mut settings = fake_settings(&fake);
    settings.import.enabled = true;
    let app = common::spawn_app_with_settings(&settings).await;

    let post = |body: Value| async move { common::post_json(app.addr, "/v1/import", &body).await };

    let extra = json!({
        "called_at_utc": now_stamp(),
        "endpoint": PATH,
        "request": [{"keyword": "example keyword"}],
        "response": {"status_code": 20000},
        "note": "extra"
    });
    let response = post(extra).await;
    assert_eq!(response.status().as_u16(), 400);
    assert_eq!(common::proxy_error_code(&response), json!("invalid_body"));

    let unconfigured = json!({
        "called_at_utc": now_stamp(),
        "endpoint": "/v3/serp/bing/organic/live/advanced",
        "request": [{"keyword": "example keyword"}],
        "response": {"status_code": 20000}
    });
    let response = post(unconfigured).await;
    assert_eq!(response.status().as_u16(), 403);
    assert_eq!(
        common::proxy_error_code(&response),
        json!("endpoint_not_allowed")
    );

    let no_response = json!({
        "called_at_utc": now_stamp(),
        "endpoint": PATH,
        "request": [{"keyword": "example keyword"}]
    });
    let response = post(no_response).await;
    assert_eq!(response.status().as_u16(), 400);

    let bad_time = json!({
        "called_at_utc": "not-a-timestamp",
        "endpoint": PATH,
        "request": [{"keyword": "example keyword"}],
        "response": {"status_code": 20000}
    });
    let response = post(bad_time).await;
    assert_eq!(response.status().as_u16(), 400);

    let several_tasks = json!({
        "called_at_utc": now_stamp(),
        "endpoint": PATH,
        "request": [{"keyword": "a"}, {"keyword": "b"}],
        "response": {"status_code": 20000}
    });
    let response = post(several_tasks).await;
    assert_eq!(response.status().as_u16(), 400);
    assert_eq!(
        common::proxy_error_code(&response),
        json!("one_task_required")
    );

    let bad_project = json!({
        "called_at_utc": now_stamp(),
        "endpoint": PATH,
        "request": [{"keyword": "example keyword"}],
        "response": {"status_code": 20000},
        "project": "external"
    });
    let response = post(bad_project).await;
    assert_eq!(response.status().as_u16(), 400);
    assert_eq!(
        common::proxy_error_code(&response),
        json!("invalid_project")
    );

    assert_eq!(
        common::stored_row_count(&app.store_dir),
        0,
        "a refused import stores nothing"
    );
}

#[tokio::test]
async fn spend_adds_up_to_the_ledger_and_counts_hits() {
    let fake = FakeDfs::start_with(fake::FakeConfig {
        cost_micro: 40_000,
        ..fake::FakeConfig::default()
    })
    .await;
    let app = common::spawn_app_with_settings(&fake_settings(&fake)).await;

    let one = json!([{ "keyword": "example keyword one", "location_code": 2840 }]);
    let two = json!([{ "keyword": "example keyword two", "location_code": 2840 }]);
    assert_eq!(
        common::cache_header(&common::get_post_with_auth(app.addr, PATH, &one, "demo").await),
        "miss"
    );
    assert_eq!(
        common::cache_header(&common::get_post_with_auth(app.addr, PATH, &two, "demo").await),
        "miss"
    );
    // A hit: saved money for the report, no new ledger row.
    assert_eq!(
        common::cache_header(&common::get_post_with_auth(app.addr, PATH, &one, "demo").await),
        "hit"
    );
    let three = json!([{ "keyword": "example keyword three", "location_code": 2840 }]);
    assert_eq!(
        common::cache_header(
            &common::get_post_with_auth(app.addr, PATH, &three, "second-demo").await
        ),
        "miss"
    );

    let response = common::get_json(app.addr, "/v1/spend").await;
    assert_eq!(response.status().as_u16(), 200);
    let spend = common::json_body(response).await;

    // The ledger's own arithmetic, read straight from the database: the
    // report must add up to it.
    let conn = rusqlite::Connection::open(app.store_dir.path().join("test.db")).expect("db");
    let ledger_total: i64 = conn
        .query_row(
            "SELECT COALESCE(SUM(COALESCE(cost_uusd, reserved_uusd)), 0)
             FROM ledger WHERE substr(created_at, 1, 7) = ?1",
            [spend["month"].as_str().expect("month")],
            |r| r.get(0),
        )
        .expect("ledger total");
    assert_eq!(
        spend["account"]["spend_uusd"],
        json!(ledger_total),
        "plan §14.2: the account total is the ledger's month total"
    );
    let project_total: i64 = spend["projects"]
        .as_array()
        .expect("projects")
        .iter()
        .map(|p| p["spend_uusd"].as_i64().expect("uusd"))
        .sum();
    assert_eq!(
        project_total,
        spend["account"]["spend_uusd"].as_i64().expect("uusd"),
        "project totals add up to the account total"
    );
    assert_eq!(spend["account"]["spend_uusd"], json!(120_000));
    assert_eq!(spend["account"]["spend_usd"], json!("0.120000"));
    assert_eq!(spend["account"]["budget_usd"], json!("50.000000"));
    assert_eq!(spend["account"]["hits"], json!(1));
    assert_eq!(spend["account"]["saved_usd"], json!("0.040000"));

    let projects: Vec<&Value> = spend["projects"]
        .as_array()
        .expect("projects")
        .iter()
        .collect();
    let demo = projects
        .iter()
        .find(|p| p["project"] == json!("demo"))
        .expect("demo");
    assert_eq!(demo["spend_uusd"], json!(80_000));
    assert_eq!(demo["budget_uusd"], json!(10_000_000));
    assert_eq!(demo["hits"], json!(1));
    assert_eq!(demo["saved_uusd"], json!(40_000));
    let second = projects
        .iter()
        .find(|p| p["project"] == json!("second-demo"))
        .expect("second-demo");
    assert_eq!(second["spend_uusd"], json!(40_000));
    assert_eq!(second["hits"], json!(0));

    // A month with nothing in it reports zero, not an error.
    let empty = common::get_json(app.addr, "/v1/spend?month=2026-01").await;
    assert_eq!(empty.status().as_u16(), 200);
    let empty = common::json_body(empty).await;
    assert_eq!(empty["month"], json!("2026-01"));
    assert_eq!(empty["account"]["spend_uusd"], json!(0));
    assert_eq!(empty["projects"], json!([]));

    // A malformed month is a 400, in the proxy error shape.
    let bad = common::get_json(app.addr, "/v1/spend?month=soon").await;
    assert_eq!(bad.status().as_u16(), 400);
    assert_eq!(common::proxy_error_code(&bad), json!("invalid_parameter"));
}

#[tokio::test]
async fn responses_route_lists_filters_paginates_and_serves_one_row() {
    let fake = FakeDfs::start_with(fake::FakeConfig {
        cost_micro: 40_000,
        ..fake::FakeConfig::default()
    })
    .await;
    let app = common::spawn_app_with_settings(&fake_settings(&fake)).await;

    let one = json!([{ "keyword": "example keyword one", "location_code": 2840 }]);
    let two = json!([{ "keyword": "example keyword two", "location_code": 2840 }]);
    common::get_post_with_auth(app.addr, PATH, &one, "demo").await;
    std::thread::sleep(std::time::Duration::from_millis(5));
    common::get_post_with_auth(app.addr, PATH, &two, "demo").await;

    let list = common::get_json(app.addr, "/v1/responses").await;
    assert_eq!(list.status().as_u16(), 200);
    let list = common::json_body(list).await;
    let items = list["responses"].as_array().expect("responses");
    assert_eq!(items.len(), 2, "both paid responses are listed");
    assert!(
        items[0]["id"].as_i64().expect("id") > items[1]["id"].as_i64().expect("id"),
        "newest first"
    );
    assert_eq!(items[0]["project"], json!("demo"));
    assert_eq!(items[0]["endpoint"], json!(PATH));
    assert_eq!(items[0]["reusable"], json!(true));
    assert!(items[0]["body_sha256"].as_str().is_some());

    // Filters.
    let none = common::get_json(app.addr, "/v1/responses?project=other-project").await;
    assert_eq!(
        common::json_body(none).await["responses"]
            .as_array()
            .expect("responses")
            .len(),
        0
    );
    let by_endpoint = common::get_json(app.addr, &format!("/v1/responses?endpoint={PATH}")).await;
    assert_eq!(
        common::json_body(by_endpoint).await["responses"]
            .as_array()
            .expect("responses")
            .len(),
        2
    );
    // `since` in the future filters everything out (a plain date is fine).
    let future = common::get_json(app.addr, "/v1/responses?since=2099-01-01").await;
    assert_eq!(
        common::json_body(future).await["responses"]
            .as_array()
            .expect("responses")
            .len(),
        0
    );

    // Pagination: limit 1, then `before` the first id seen.
    let page1 = common::get_json(app.addr, "/v1/responses?limit=1").await;
    let page1 = common::json_body(page1).await;
    let first_id = page1["responses"][0]["id"].as_i64().expect("id");
    let page2 = common::get_json(
        app.addr,
        &format!("/v1/responses?limit=1&before={first_id}"),
    )
    .await;
    let page2 = common::json_body(page2).await;
    let second_id = page2["responses"][0]["id"].as_i64().expect("id");
    assert_ne!(first_id, second_id, "`before` pages to the older row");
    let page3 = common::get_json(
        app.addr,
        &format!("/v1/responses?limit=1&before={second_id}"),
    )
    .await;
    assert_eq!(
        common::json_body(page3).await["responses"]
            .as_array()
            .expect("responses")
            .len(),
        0,
        "the page after the oldest row is empty"
    );

    // A bad limit is refused in the proxy error shape.
    let bad = common::get_json(app.addr, "/v1/responses?limit=1000").await;
    assert_eq!(bad.status().as_u16(), 400);
    assert_eq!(common::proxy_error_code(&bad), json!("invalid_parameter"));
    let bad = common::get_json(app.addr, "/v1/responses?limit=0").await;
    assert_eq!(bad.status().as_u16(), 400);

    // The detail route: the original request and body.
    let detail = common::get_json(app.addr, &format!("/v1/responses/{first_id}")).await;
    assert_eq!(detail.status().as_u16(), 200);
    let detail = common::json_body(detail).await;
    assert_eq!(detail["id"], json!(first_id));
    assert_eq!(
        detail["request"][0]["keyword"],
        json!("example keyword two")
    );
    assert!(detail["body"]["tasks"][0]["id"].as_str().is_some());
    assert_eq!(detail["http_status"], json!(200));

    let missing = common::get_json(app.addr, "/v1/responses/99999").await;
    assert_eq!(missing.status().as_u16(), 404);
    assert_eq!(common::proxy_error_code(&missing), json!("not_found"));
}

#[tokio::test]
async fn ready_stays_200_while_the_credential_is_rejected() {
    let fake = FakeDfs::start().await;
    fake.set_password("the-real-password");

    // The proxy holds the credential the provider currently accepts, so the
    // first paid call stores a reusable answer.
    let settings = fake_settings(&fake);
    let upstream = {
        let dir = tempfile::tempdir().expect("credential dir");
        let login = dir.path().join("login");
        let password = dir.path().join("password");
        std::fs::write(&login, "example-login").expect("write login");
        std::fs::write(&password, "the-real-password").expect("write password");
        let credential = dataforseo_proxy::upstream::Credential::from_files(&login, &password)
            .expect("load credential");
        std::fs::remove_dir_all(dir.path()).expect("drop credential files");
        credential
    };
    let upstream = dataforseo_proxy::upstream::Upstream::new(
        settings.upstream.sandbox_base.clone(),
        settings.upstream.live_base.clone(),
        Some(upstream),
    )
    .expect("build upstream");
    let app = common::spawn_app_with(&settings, upstream, Default::default()).await;

    let one = json!([{ "keyword": "example keyword", "location_code": 2840 }]);
    let first = common::get_post_with_auth(app.addr, PATH, &one, "demo").await;
    assert_eq!(first.status().as_u16(), 200);
    assert_eq!(common::cache_header(&first), "miss");

    // The provider rotates its password: the proxy's next paid call sees 401
    // (passed through as it came, plan §14.1) and the credential is rejected
    // (EC-09).
    fake.set_password("rotated-away-from-the-proxy");
    let two = json!([{ "keyword": "example keyword two", "location_code": 2840 }]);
    let paid = common::get_post_with_auth(app.addr, PATH, &two, "demo").await;
    assert_eq!(
        paid.status().as_u16(),
        401,
        "the provider's body passes through"
    );
    assert_eq!(common::cache_header(&paid), "miss");

    let ready = common::get_json(app.addr, "/ready").await;
    assert_eq!(
        ready.status().as_u16(),
        200,
        "EC-09: a rejected credential never takes /ready down"
    );

    // /v1/status names the state; /metrics drops dfs_credential_ok to 0.
    let status = common::get_json(app.addr, "/v1/status").await;
    assert_eq!(status.status().as_u16(), 200);
    let status = common::json_body(status).await;
    assert_eq!(status["credential"], json!("rejected"));
    assert!(status["version"].as_str().is_some(), "version is reported");
    assert_eq!(status["last_verified_backup"], json!(null), "no backup ran");
    assert_eq!(status["last_reconciliation"], json!(null));
    assert!(
        status["db_bytes"].as_u64().expect("db_bytes") > 0,
        "database size is reported"
    );

    let metrics = common::get_json(app.addr, "/metrics").await;
    assert_eq!(metrics.status().as_u16(), 200);
    let text = metrics.bytes().await.expect("metrics body");
    let text = String::from_utf8(text.to_vec()).expect("metrics text");
    assert!(text.contains("dfs_credential_ok 0\n"), "{text}");
    for name in [
        "dfs_backup_verified_timestamp",
        "dfs_reconcile_last_success_timestamp",
        "dfs_db_bytes",
        "dfs_cost_over_reservation_total",
        "dfs_account_month_spend_uusd",
        "dfs_account_monthly_budget_uusd",
        "dfs_project_month_spend_uusd",
        "dfs_project_monthly_budget_uusd",
    ] {
        assert!(text.contains(name), "plan §13.3 metric missing: {name}");
    }

    // A stored answer keeps working while the credential is rejected.
    let hit = common::get_post_with_auth(app.addr, PATH, &one, "demo").await;
    assert_eq!(common::cache_header(&hit), "hit");
}

#[tokio::test]
async fn metrics_show_spend_budget_and_the_over_reservation_counter() {
    let fake = FakeDfs::start_with(fake::FakeConfig {
        cost_micro: 40_000, // under the SERP max of $0.05
        ..fake::FakeConfig::default()
    })
    .await;
    let mut settings = fake_settings(&fake);
    settings
        .budget
        .projects
        .insert("demo".to_string(), "1".to_string());
    let app = common::spawn_app_with_settings(&settings).await;

    let one = json!([{ "keyword": "example keyword", "location_code": 2840 }]);
    common::get_post_with_auth(app.addr, PATH, &one, "demo").await;

    let metrics = common::get_json(app.addr, "/metrics").await;
    assert_eq!(
        metrics
            .headers()
            .get("content-type")
            .map(|v| v.to_str().expect("ascii").to_string()),
        Some("text/plain; version=0.0.4; charset=utf-8".to_string()),
        "Prometheus text exposition format, not JSON (plan §13.3)"
    );
    let text = String::from_utf8(metrics.bytes().await.expect("body").to_vec()).expect("utf8");
    assert!(text.contains("dfs_credential_ok 1\n"), "{text}");
    assert!(
        text.contains("dfs_project_month_spend_uusd{project=\"demo\"} 40000\n"),
        "{text}"
    );
    assert!(
        text.contains("dfs_project_monthly_budget_uusd{project=\"demo\"} 1000000\n"),
        "{text}"
    );
    assert!(
        text.contains("dfs_account_month_spend_uusd 40000\n"),
        "{text}"
    );
    assert!(
        text.contains("dfs_cost_over_reservation_total 0\n"),
        "{text}"
    );
    let db_line = text
        .lines()
        .find(|l| l.starts_with("dfs_db_bytes "))
        .expect("db_bytes line");
    assert!(
        db_line
            .parse::<String>()
            .expect("line")
            .ends_with(|c: char| c.is_ascii_digit())
            && db_line
                .split_whitespace()
                .next_back()
                .expect("value")
                .parse::<u64>()
                .expect("number")
                > 0,
        "dfs_db_bytes carries the file size: {db_line}"
    );

    // EC-03: a cost above the reservation still answers and stores, and the
    // counter moves.
    fake.set_cost_micro(60_000);
    let two = json!([{ "keyword": "example keyword two", "location_code": 2840 }]);
    let over = common::get_post_with_auth(app.addr, PATH, &two, "demo").await;
    assert_eq!(over.status().as_u16(), 200);
    assert_eq!(common::cache_header(&over), "miss");

    let metrics = common::get_json(app.addr, "/metrics").await;
    let text = String::from_utf8(metrics.bytes().await.expect("body").to_vec()).expect("utf8");
    assert!(
        text.contains("dfs_cost_over_reservation_total 1\n"),
        "EC-03 counted: {text}"
    );
    assert!(
        text.contains("dfs_project_month_spend_uusd{project=\"demo\"} 100000\n"),
        "the over-reservation cost is what the ledger settled: {text}"
    );
}
