//! Scenario 6: restore (plan §5, §8.1 EC-13, §13.3).
//!
//! Setup: a store with one settled paid call (the scenario-1 request), a
//! verified snapshot in an in-memory bucket. The database is deleted and the
//! service starts again: the newest snapshot is restored (EC-13), the
//! scenario-1 request is answered from storage (`hit`, no second upstream
//! call), and month-to-date spend matches the snapshot. The "after
//! reconciliation" clause of scenario 6 is the reconciliation bead's
//! acceptance, not this one — `src/reconcile.rs` owns it.

mod common;
mod fake;

use std::sync::Arc;

use fake::{FakeConfig, FakeDfs};
use serde_json::json;

use dataforseo_proxy::{
    backup::{BackupMetrics, BackupService, MemoryObjectStore, ObjectStore, StartupOutcome},
    config::{BudgetSettings, Settings},
    http::{AppState, KeyLocks, UpstreamGate, router},
    ledger::Ledger,
    store::{NewResponse, Store, now_rfc3339},
    upstream::Upstream,
};

use common::get_post_with_auth;

const PATH: &str = "/v3/serp/google/organic/live/advanced";

fn scenario_settings(fake: &FakeDfs) -> Settings {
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
    settings
}

fn request_body() -> serde_json::Value {
    // The scenario-1 request; `example keyword` and `2840` are public
    // sandbox placeholders (constraints.md).
    json!([{
        "keyword": "example keyword",
        "location_code": 2840,
        "language_code": "en",
        "depth": 10
    }])
}

/// Month-to-date spend of the ledger opened at `path` (plan §7.1: counted
/// spend sums COALESCE(cost_uusd, reserved_uusd) over the month's rows).
fn month_spend(path: &std::path::Path) -> i64 {
    let conn = rusqlite::Connection::open(path).expect("open ledger db");
    conn.query_row(
        "SELECT COALESCE(SUM(COALESCE(cost_uusd, reserved_uusd)), 0) FROM ledger",
        [],
        |r| r.get(0),
    )
    .expect("month spend")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restored_database_answers_scenario_1_from_storage_and_keeps_spend() {
    let fake = FakeDfs::start_with(FakeConfig {
        cost_micro: 40_000, // upstream reports $0.04 per call
        ..FakeConfig::default()
    })
    .await;
    let settings = scenario_settings(&fake);
    let dir = tempfile::tempdir().expect("scenario dir");
    let db_path = dir.path().join("proxy.db");
    let scratch_dir = dir.path().join("scratch");
    std::fs::create_dir(&scratch_dir).expect("scratch dir");

    // --- First life: the scenario-1 call is paid, stored and settled. ---
    let store = Store::open(&db_path, settings.reuse.default_days).expect("open store");
    let budgets =
        dataforseo_proxy::ledger::Budgets::from_settings(&settings.budget).expect("budgets");
    let ledger = Ledger::new(store.db(), budgets);
    let upstream = Upstream::new(
        settings.upstream.sandbox_base.clone(),
        settings.upstream.live_base.clone(),
        Some(common::credential()),
    )
    .expect("upstream client");
    let metrics = Arc::new(BackupMetrics::default());
    let bucket: Arc<dyn ObjectStore> = MemoryObjectStore::new();
    let state = AppState {
        store: store.clone(),
        ledger: ledger.clone(),
        upstream,
        endpoints: common::endpoint_routes(&settings),
        inflight: Arc::new(KeyLocks::default()),
        upstream_gate: UpstreamGate::default(),
        backup_metrics: metrics.clone(),
        reconcile_metrics: Arc::new(dataforseo_proxy::reconcile::ReconcileMetrics::default()),
        metrics: Arc::new(dataforseo_proxy::http::ProxyMetrics::default()),
        import_enabled: settings.import.enabled,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind app");
    let addr = listener.local_addr().expect("app addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router(state)).await;
    });

    let first = get_post_with_auth(addr, PATH, &request_body(), "demo").await;
    assert_eq!(first.status().as_u16(), 200, "the paid call went through");
    assert_eq!(
        first
            .headers()
            .get("X-DFS-Cache")
            .map(|v| v.to_str().expect("ascii")),
        Some("miss")
    );
    let bought_body = first.bytes().await.expect("bought body");
    assert_eq!(fake.paid_call_count(), 1, "one upstream call");

    // --- One backup cycle: snapshot, upload, verify. ---
    let service = backup_service(&store, bucket.clone(), &scratch_dir, &metrics);
    let report = service.run_cycle().await.expect("backup cycle");
    assert!(
        metrics.verified_timestamp() > 0,
        "a verified upload stamps the metric"
    );
    let keys = bucket.list().await.expect("bucket listing");
    assert_eq!(
        keys,
        vec![report.snapshot_key],
        "one snapshot in the bucket"
    );

    let spend_before = month_spend(&db_path);
    assert_eq!(
        spend_before, 40_000,
        "the settled call is month-to-date spend"
    );

    // Drop our handles; the spawned server keeps its own, which is harmless —
    // deleting the file leaves that connection on the orphaned inode.
    drop(ledger);
    drop(store);

    // --- The database disappears; the service starts again (EC-13). ---
    for suffix in ["", "-wal", "-shm"] {
        let path = std::path::PathBuf::from(format!("{}{suffix}", db_path.display()));
        let _ = std::fs::remove_file(&path);
    }
    let outcome = dataforseo_proxy::backup::ensure_database(&db_path, Some(&bucket))
        .await
        .expect("startup restore");
    assert!(
        matches!(outcome, StartupOutcome::Restored(_)),
        "the newest snapshot was restored: {outcome:?}"
    );

    // --- Second life: the scenario-1 request is a hit, spend matches. ---
    let restored = Store::open(&db_path, settings.reuse.default_days).expect("reopen store");
    let (responses, ledger_rows): (i64, i64) = {
        let db = restored.db();
        let conn = db.connection();
        (
            conn.query_row("SELECT COUNT(*) FROM responses", [], |r| r.get(0))
                .expect("count responses"),
            conn.query_row("SELECT COUNT(*) FROM ledger", [], |r| r.get(0))
                .expect("count ledger"),
        )
    };
    assert_eq!(
        responses, 1,
        "the bought answer came back with the snapshot"
    );
    assert_eq!(ledger_rows, 1, "the settled ledger row came back");
    assert_eq!(
        month_spend(&db_path),
        spend_before,
        "month-to-date spend matches the snapshot"
    );

    let budgets =
        dataforseo_proxy::ledger::Budgets::from_settings(&settings.budget).expect("budgets");
    let ledger = Ledger::new(restored.db(), budgets);
    let upstream = Upstream::new(
        settings.upstream.sandbox_base.clone(),
        settings.upstream.live_base.clone(),
        Some(common::credential()),
    )
    .expect("upstream client");
    let state = AppState {
        store: restored.clone(),
        ledger,
        upstream,
        endpoints: common::endpoint_routes(&settings),
        inflight: Arc::new(KeyLocks::default()),
        upstream_gate: UpstreamGate::default(),
        backup_metrics: metrics.clone(),
        reconcile_metrics: Arc::new(dataforseo_proxy::reconcile::ReconcileMetrics::default()),
        metrics: Arc::new(dataforseo_proxy::http::ProxyMetrics::default()),
        import_enabled: settings.import.enabled,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind app");
    let addr = listener.local_addr().expect("app addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router(state)).await;
    });

    let second = get_post_with_auth(addr, PATH, &request_body(), "demo").await;
    assert_eq!(second.status().as_u16(), 200);
    assert_eq!(
        second
            .headers()
            .get("X-DFS-Cache")
            .map(|v| v.to_str().expect("ascii")),
        Some("hit"),
        "the restored answer answers the scenario-1 request"
    );
    assert_eq!(
        second
            .headers()
            .get("X-DFS-Charge-USD")
            .map(|v| v.to_str().expect("ascii")),
        Some("0.000000"),
        "a hit charges nothing"
    );
    let served_body = second.bytes().await.expect("served body");
    assert_eq!(
        bought_body, served_body,
        "the restored answer is byte-identical to the bought one"
    );
    assert_eq!(
        fake.paid_call_count(),
        1,
        "the restore replaced the provider history: no second upstream call"
    );
}

/// A snapshot of a fresh store with one sandbox-shaped row round-trips
/// through the cycle and back out of the bucket.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snapshot_round_trips_a_stored_response() {
    let dir = tempfile::tempdir().expect("dir");
    let db_path = dir.path().join("proxy.db");
    let scratch = dir.path().join("scratch");
    std::fs::create_dir(&scratch).expect("scratch");
    let store = Store::open(&db_path, 30).expect("open");
    let body = br#"{"status_code":20000,"tasks":[]}"#;
    store
        .insert(&NewResponse {
            ledger_id: None,
            provider_id: Some("sandbox-task-1"),
            request_key: "key-roundtrip",
            endpoint: PATH,
            project: "example-project",
            request_json: r#"{"tasks":[{"keyword":"example keyword"}]}"#,
            called_at: &now_rfc3339(),
            http_status: 200,
            reusable: true,
            body,
        })
        .expect("insert");

    let bucket: Arc<dyn ObjectStore> = MemoryObjectStore::new();
    let metrics = Arc::new(BackupMetrics::default());
    let service = backup_service(&store, bucket.clone(), &scratch, &metrics);
    let report = service.run_cycle().await.expect("cycle");

    let restored_path = dir.path().join("restored.db");
    let key = dataforseo_proxy::backup::restore_newest(&bucket, &restored_path)
        .await
        .expect("restore");
    assert_eq!(key, report.snapshot_key, "the newest snapshot was restored");
    let restored = Store::open(&restored_path, 30).expect("open restored");
    let hit = restored.find_reusable("key-roundtrip").expect("hit");
    assert_eq!(hit.body, body, "the stored bytes survive the round trip");
}

fn backup_service(
    store: &Store,
    bucket: Arc<dyn ObjectStore>,
    scratch_dir: &std::path::Path,
    metrics: &Arc<BackupMetrics>,
) -> BackupService {
    BackupService::new(
        store.db(),
        bucket,
        scratch_dir.to_path_buf(),
        metrics.clone(),
    )
}
