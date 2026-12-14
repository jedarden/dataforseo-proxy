//! Scenario 4: crash during a paid call (plan §5), the recovery half — and
//! the rest of §6.2: matching by tag then id, cost correction, recovery
//! after a lost database, `external` spend, and unmatched `unknown` rows.
//! The kill points themselves are in `tests/crash.rs`.

mod common;
mod fake;

use std::{
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use fake::{FakeConfig, FakeDfs};
use rusqlite::Connection;
use serde_json::json;

use dataforseo_proxy::{
    config::Settings,
    ledger::{Budgets, Ledger},
    reconcile::{Options, Reconciler, Report},
    store::Store,
    upstream::Upstream,
};

const PATH: &str = "/v3/serp/google/organic/live/advanced";
const DAY: Duration = Duration::from_secs(86_400);

fn settings(fake: &FakeDfs) -> Settings {
    let mut settings = Settings::default();
    settings.upstream.live_base = format!("http://{}", fake.addr);
    settings.upstream.sandbox_base = format!("http://{}", fake.addr);
    settings
}

/// No waits and no end lag, so a call made a moment ago is in the history.
fn options() -> Options {
    Options {
        page_size: 1000,
        end_lag: Duration::ZERO,
        page_pause: Duration::ZERO,
    }
}

fn reconciler_with(dir: &Path, settings: &Settings, options: Options) -> (Reconciler, Ledger) {
    let store = Store::open(&dir.join("test.db"), 30).expect("open store");
    let budgets = Budgets::from_settings(&settings.budget).expect("budgets");
    let ledger = Ledger::new(store.db(), budgets);
    let upstream: Upstream = common::default_upstream(settings);
    (
        Reconciler::with_options(upstream, ledger.clone(), options),
        ledger,
    )
}

fn reconciler(dir: &Path, settings: &Settings) -> (Reconciler, Ledger) {
    reconciler_with(dir, settings, options())
}

type LedgerRow = (String, String, String, Option<i64>, String);

/// `(project, state, source, cost, note)` for every row, in insert order.
fn rows(dir: &Path) -> Vec<LedgerRow> {
    let conn = Connection::open(dir.join("test.db")).expect("open db");
    let mut statement = conn
        .prepare(
            "SELECT project, state, source, cost_uusd, COALESCE(note, '')
             FROM ledger ORDER BY id",
        )
        .expect("prepare");
    statement
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows")
}

fn execute(dir: &Path, sql: &str) {
    Connection::open(dir.join("test.db"))
        .expect("open db")
        .execute_batch(sql)
        .expect("execute");
}

/// One live paid call through a running proxy; returns its status.
async fn pay(addr: std::net::SocketAddr, keyword: &str, project: &str) -> u16 {
    let body = json!([{"keyword": keyword, "location_code": 2840, "language_code": "en"}]);
    common::get_post_with_auth(addr, PATH, &body, project)
        .await
        .status()
        .as_u16()
}

/// Upstream accepted and charged the call, the process died before storing
/// it: reconciliation replaces the reservation with the provider's cost, and
/// a second run changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scenario_4_reconciliation_corrects_a_crashed_call() {
    let fake = FakeDfs::start_with(FakeConfig {
        cost_micro: 40_000,
        ..FakeConfig::default()
    })
    .await;
    let dir = tempfile::tempdir().expect("dir");
    let login = dir.path().join("login");
    let password = dir.path().join("password");
    std::fs::write(&login, "example-login").expect("login");
    std::fs::write(&password, "example-password").expect("password");

    let serve = |crash: Option<&str>| {
        let log = dir.path().join("server.log");
        let mut command = Command::new(env!("CARGO_BIN_EXE_dataforseo-proxy"));
        command
            .args(["serve", "--bind", "127.0.0.1:0", "--db"])
            .arg(dir.path().join("test.db"))
            .env("DFS_LOGIN_FILE", &login)
            .env("DFS_PASSWORD_FILE", &password)
            .env("DFS_LIVE_BASE", format!("http://{}", fake.addr))
            .env("DFS_SANDBOX_BASE", format!("http://{}", fake.addr))
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).expect("log"));
        if let Some(point) = crash {
            command.env("DFS_TEST_CRASH_POINT", point);
        }
        let mut child = command.spawn().expect("spawn");
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let text = std::fs::read_to_string(&log).unwrap_or_default();
            if let Some(line) = text.lines().find(|l| l.starts_with("listening on ")) {
                let port: u16 = line.rsplit(':').next().unwrap().parse().expect("port");
                return (child, std::net::SocketAddr::from(([127, 0, 0, 1], port)));
            }
            assert!(
                child.try_wait().expect("poll").is_none() && Instant::now() < deadline,
                "server did not start: {text}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    };

    let (mut crashed, addr) = serve(Some("after_response"));
    let body = json!([{"keyword": "example keyword", "location_code": 2840}]);
    let _ = reqwest::Client::new()
        .post(format!("http://{addr}{PATH}"))
        .basic_auth("example-project", Some("ignored"))
        .body(body.to_string())
        .send()
        .await;
    assert_eq!(crashed.wait().expect("wait").code(), Some(70));

    // Restart: the startup run reads the history on its own.
    let history_reads = || {
        fake.calls()
            .iter()
            .filter(|c| c.path.ends_with("/id_list"))
            .count()
    };
    let before = history_reads();
    let (mut restarted, _) = serve(None);
    let deadline = Instant::now() + Duration::from_secs(30);
    while history_reads() == before {
        assert!(Instant::now() < deadline, "no reconciliation at startup");
        std::thread::sleep(Duration::from_millis(25));
    }
    restarted.kill().expect("kill");
    restarted.wait().expect("wait");

    let (reconciler, _ledger) = reconciler(dir.path(), &settings(&fake));
    let report = reconciler.run_once().await.expect("reconcile");
    assert_eq!(report.corrected, 1, "{report:?}");
    assert_eq!(report.changes(), 1, "{report:?}");
    let after = rows(dir.path());
    assert_eq!(after.len(), 1, "{after:?}");
    let (project, state, _, cost, _) = &after[0];
    assert_eq!(
        (project.as_str(), state.as_str(), *cost),
        ("example-project", "settled", Some(40_000))
    );

    let again = reconciler.run_once().await.expect("second run");
    assert_eq!(again, Report::default());
    assert_eq!(rows(dir.path()), after);
}

/// After a lost database the tagged calls come back under their projects,
/// everything else is `external` and counts against the account budget.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_and_external_calls_are_added_and_count_against_the_account() {
    let fake = FakeDfs::start_with(FakeConfig {
        cost_micro: 40_000,
        ..FakeConfig::default()
    })
    .await;
    let mut settings = settings(&fake);
    settings.budget.account_monthly_usd = "1".to_string();

    let lost = common::spawn_app_with_settings(&settings).await;
    assert_eq!(
        pay(lost.addr, "example keyword", "example-project").await,
        200
    );
    fake.add_external_call(
        "/v3/dataforseo_labs/google/keyword_ideas/live",
        920_000,
        Duration::ZERO,
    );
    // Older than the metadata window but inside the 35 days, and outside them.
    fake.add_external_call("/v3/keywords_data/example/live", 7, 30 * DAY);
    fake.add_external_call("/v3/serp/example/live", 11, 40 * DAY);

    let app = common::spawn_app_with_settings(&settings).await;
    let dir = app.store_dir.path();
    let (reconciler, _ledger) = reconciler(dir, &settings);
    let report = reconciler.run_once().await.expect("reconcile");
    assert_eq!((report.recovered, report.external), (1, 2), "{report:?}");
    let after = rows(dir);
    let summary: Vec<_> = after
        .iter()
        .map(|r| (r.0.as_str(), r.2.as_str(), r.3))
        .collect();
    assert_eq!(
        summary,
        [
            ("external", "external", Some(7)),
            ("example-project", "proxy", Some(40_000)),
            ("external", "external", Some(920_000)),
        ]
    );
    assert_eq!(
        reconciler.run_once().await.expect("again"),
        Report::default()
    );
    assert_eq!(rows(dir), after);

    // $0.96 of the $1 account budget is spent: no room for a $0.05 reservation.
    assert_eq!(pay(app.addr, "example keyword other", "demo").await, 402);
}

/// An `unknown` row the provider never saw keeps counting for 24 hours and
/// is then set to $0; a failed or future-ending read changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unmatched_unknown_rows_are_zeroed_only_after_24_hours() {
    let fake = FakeDfs::start().await;
    let settings = settings(&fake);
    let dir = tempfile::tempdir().expect("dir");
    let (reconciler, ledger) = reconciler(dir.path(), &settings);
    let amount = "0.05".parse().expect("money");
    let reserved = ledger
        .reserve(
            "demo",
            PATH,
            "key",
            amount,
            &dataforseo_proxy::ledger::now_rfc3339(),
        )
        .expect("reserve");
    ledger.mark_unknown(&reserved, "timeout").expect("unknown");

    assert_eq!(
        reconciler.run_once().await.expect("young"),
        Report::default()
    );

    let hours_ago = |hours: u64| {
        let at = time::OffsetDateTime::now_utc() - Duration::from_secs(hours * 3600);
        let at = at
            .format(&time::format_description::well_known::Rfc3339)
            .expect("format");
        format!("UPDATE ledger SET created_at='{at}'")
    };
    execute(dir.path(), &hours_ago(25));

    fake.set_password("some-other-password");
    reconciler.run_once().await.expect_err("rejected read");
    assert_eq!(
        rows(dir.path())[0].1,
        "unknown",
        "a failed read changes nothing"
    );
    fake.set_password("test-password-not-real");

    let (fresh, _) = reconciler_with(dir.path(), &settings, options());
    let report = fresh.run_once().await.expect("old");
    assert_eq!(report.not_found, 1, "{report:?}");
    let (_, state, _, cost, note) = rows(dir.path()).remove(0);
    assert_eq!((state.as_str(), cost), ("settled", Some(0)));
    assert!(note.ends_with("not_found_at_provider"), "{note}");
    assert_eq!(fresh.run_once().await.expect("again"), Report::default());
}

/// Every page is read, a settled cost that differs is corrected, a call in
/// flight is left alone, and the default end time is one the provider takes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pages_are_read_and_differing_costs_corrected() {
    let fake = FakeDfs::start_with(FakeConfig {
        cost_micro: 40_000,
        ..FakeConfig::default()
    })
    .await;
    let settings = settings(&fake);
    let app = common::spawn_app_with_settings(&settings).await;
    let dir = app.store_dir.path();
    for i in 0..5 {
        assert_eq!(
            pay(app.addr, &format!("example keyword {i}"), "demo").await,
            200
        );
    }
    execute(
        dir,
        "UPDATE ledger SET cost_uusd=1 WHERE id=2;
         UPDATE ledger SET state='reserved', cost_uusd=NULL WHERE id=4;",
    );
    let paged = Options {
        page_size: 2,
        ..options()
    };
    let (reconciler, _) = reconciler_with(dir, &settings, paged);
    let report = reconciler.run_once().await.expect("reconcile");
    assert_eq!(report.corrected, 1, "{report:?}");
    assert_eq!(report.changes(), 1, "{report:?}");
    assert_eq!(rows(dir)[1].3, Some(40_000));
    assert_eq!(rows(dir)[3].1, "reserved", "in flight");

    let lagged = Options {
        page_pause: Duration::ZERO,
        ..Options::default()
    };
    let (reconciler, _) = reconciler_with(dir, &settings, lagged);
    reconciler.run_once().await.expect("end time in the past");
}
