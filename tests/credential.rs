//! EC-09: a rejected credential stops paid calls, stored answers keep
//! working, and new credential files recover the service without a restart.

mod common;
mod fake;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use fake::{FakeConfig, FakeDfs};
use serde_json::json;

use dataforseo_proxy::{
    config::Settings,
    reconcile::{Options, Reconciler, Schedule, maintain},
};

const PATH: &str = "/v3/serp/google/organic/live/advanced";

async fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejected_credential_stops_paid_calls_until_the_files_change() {
    let fake = FakeDfs::start_with(FakeConfig {
        cost_micro: 40_000,
        ..FakeConfig::default()
    })
    .await;
    fake.set_password("first-password");
    let mut settings = Settings::default();
    settings.upstream.live_base = format!("http://{}", fake.addr);
    settings.upstream.sandbox_base = format!("http://{}", fake.addr);

    let dir = tempfile::tempdir().expect("dir");
    let login = dir.path().join("login");
    let password = dir.path().join("password");
    std::fs::write(&login, "example-login").expect("login");
    std::fs::write(&password, "first-password").expect("password");

    let upstream = common::default_upstream(&settings);
    upstream
        .reload_credential(&login, &password)
        .expect("credential loads");
    let app = common::spawn_app_with(&settings, upstream.clone(), Default::default()).await;
    let ledger = common::ledger_for(&app.store, &settings);
    let reconciler = Reconciler::with_options(
        upstream.clone(),
        ledger,
        Options {
            page_pause: Duration::ZERO,
            ..Options::default()
        },
    );
    let watch = tokio::spawn(maintain(
        reconciler,
        Some((login.clone(), password.clone())),
        Schedule {
            reload_every: Duration::from_millis(20),
            check_every: Duration::from_millis(100),
            ..Schedule::default()
        },
        Arc::new(dataforseo_proxy::reconcile::ReconcileMetrics::default()),
    ));

    let call = |keyword: &'static str| {
        let body = Arc::new(json!([{"keyword": keyword, "location_code": 2840}]));
        async move { common::get_post_with_auth(app.addr, PATH, &body, "demo").await }
    };
    assert_eq!(call("example keyword kept").await.status().as_u16(), 200);

    // The password is rotated at the provider; the files still hold the old one.
    fake.set_password("second-password");
    wait_for("the rejection", || !upstream.credential_ok()).await;
    let paid = fake.paid_call_count();
    let refused = call("example keyword refused").await;
    assert_eq!(refused.status().as_u16(), 503);
    assert_eq!(
        common::proxy_error_code(&refused),
        json!("credential_invalid")
    );
    assert_eq!(fake.paid_call_count(), paid, "upstream was not tried");
    let hit = call("example keyword kept").await;
    assert_eq!(hit.status().as_u16(), 200);
    assert_eq!(common::cache_header(&hit), "hit");

    std::fs::write(&password, "second-password\n").expect("rotate");
    wait_for("the recovery", || upstream.credential_ok()).await;
    assert_eq!(call("example keyword back").await.status().as_u16(), 200);

    // A removed credential refuses paid calls too, without a ledger row.
    std::fs::remove_file(&password).expect("remove");
    wait_for("the removal", || !upstream.credential_ok()).await;
    assert_eq!(call("example keyword gone").await.status().as_u16(), 503);
    watch.abort();

    let conn = rusqlite::Connection::open(app.store_dir.path().join("test.db")).expect("db");
    let unsettled: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM ledger WHERE state != 'settled'",
            [],
            |r| r.get(0),
        )
        .expect("count");
    assert_eq!(unsettled, 0, "refused calls reserve nothing");
}
