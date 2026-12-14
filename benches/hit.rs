//! Hit-latency benchmark (plan §12: `benches/hit.rs`).
//!
//! Reference condition: 100,000 stored responses in SQLite, a client sending
//! requests one after another over real HTTP to the real server. The metric
//! is the p99 latency of a served hit; the budget is 50 ms. A hit exercises
//! the whole serving path — auth, endpoint check, request-key computation,
//! per-key lock, storage lookup, gzip decompression and hash verification —
//! without touching the upstream (no credential is configured, and hits are
//! served before the credential gate, plan §8.1 EC-09).
//!
//! Run: `cargo bench --bench hit`
//! `DFS_BENCH_ROWS` (default 100000) and `DFS_BENCH_REQUESTS` (default 1000)
//! scale the stored set and the timed requests for quicker runs.
//!
//! Results are printed to stdout and the process exits 0 when serving
//! worked; the printed budget comparison is information for the release
//! record, not an automated stop-ship gate (§10.2 lists those).

use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{Value, json};

use dataforseo_proxy::{
    backup::BackupMetrics,
    config::Settings,
    http::{AppState, ProxyMetrics, router},
    ledger::{Budgets, Ledger},
    request::{HostKind, request_key},
    store::{NewResponse, Store},
    upstream::Upstream,
};

const PATH: &str = "/v3/serp/google/organic/live/advanced";
const PROJECT: &str = "bench-project";
/// The plan §12 hit-latency budget.
const BUDGET_P99: Duration = Duration::from_millis(50);

fn env_count(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// A synthetic reply body in the shape of a SERP answer, unique per stored
/// row so compression behaves like real data (plan §6.4: about 12 KB
/// compressed per response). Nothing here is real research data.
fn reply_body(i: usize) -> Vec<u8> {
    let results: Vec<Value> = (0..100)
        .map(|j| {
            json!({
                "rank": j + 1,
                "type": "organic",
                "title": format!("example result {i}-{j} for the benchmark fixture"),
                "url": format!("https://example-site-{j}.invalid/page/{i}"),
                "description": format!(
                    "synthetic benchmark description {i}-{j}; dummy data only, no charge"
                ),
            })
        })
        .collect();
    json!({
        "status_code": 20000,
        "status_message": "Ok.",
        "cost": 0.002,
        "tasks": [{
            "id": format!("bench-task-{i}"),
            "status_code": 20000,
            "status_message": "Ok.",
            "cost": 0.002,
            "result_count": 100,
            "result": results
        }]
    })
    .to_string()
    .into_bytes()
}

fn task_for(i: usize) -> Value {
    // One task per request (plan §8.1 EC-01); the offset makes every key
    // distinct, matching the plan's §7.3 normalization (no other
    // normalization, so these stay 100,000 different requests).
    json!([{
        "keyword": format!("benchmark keyword {i}"),
        "location_code": 2840,
        "language_code": "en"
    }])
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let rows = env_count("DFS_BENCH_ROWS", 100_000);
    let timed = env_count("DFS_BENCH_REQUESTS", 1_000);
    println!("dataforseo-proxy hit-latency benchmark (plan §12)");
    println!("  stored responses: {rows}");
    println!("  timed requests:   {timed} (sequential, keep-alive)");
    println!("  budget:           p99 < 50 ms");

    let dir = tempfile::tempdir().expect("temp dir for the benchmark database");
    let store = Store::open(&dir.path().join("bench.db"), 30).expect("open store");

    // The 100,000-row set is throwaway benchmark data: WAL commits may skip
    // the per-commit fsync (synchronous=NORMAL keeps crash safety against
    // process death, which is all a benchmark needs). Production keeps the
    // SQLite default; only this connection is relaxed.
    {
        let db = store.db();
        let conn = db.connection();
        let normal = "NORMAL";
        conn.pragma_update(None, "synchronous", normal)
            .expect("set synchronous");
    }
    let seed = Instant::now();
    for i in 0..rows {
        let task = task_for(i);
        // The key covers the single task (the request body is an array with
        // exactly one task, plan §8.1 EC-01) — the same shape the route
        // hashes (§7.3).
        let key = request_key(HostKind::Live, PATH, task.get(0).expect("one task"));
        let body = reply_body(i);
        store
            .insert(&NewResponse {
                ledger_id: None,
                provider_id: Some(&format!("bench-task-{i}")),
                request_key: &key,
                endpoint: PATH,
                project: PROJECT,
                request_json: &task.to_string(),
                called_at: &dataforseo_proxy::store::now_rfc3339(),
                http_status: 200,
                reusable: true,
                body: &body,
            })
            .expect("insert stored response");
        if rows >= 10_000 && (i + 1) % (rows / 10) == 0 {
            let secs = seed.elapsed().as_secs_f64();
            println!("  stored {}/{} ({:.1}s)", i + 1, rows, secs);
        }
    }
    println!(
        "  stored {} responses ({:.1}s, db {} MiB)",
        rows,
        seed.elapsed().as_secs_f64(),
        store.db_bytes() / (1024 * 1024)
    );

    // The server the requests land on: the real router, the real settings —
    // only the credential is absent, and hits are served without one.
    let settings = Settings::default();
    let budgets = Budgets::from_settings(&settings.budget).expect("budgets");
    let state = AppState {
        store: store.clone(),
        ledger: Ledger::new(store.db(), budgets),
        upstream: Upstream::new(
            settings.upstream.sandbox_base.clone(),
            settings.upstream.live_base.clone(),
            None,
        )
        .expect("build upstream"),
        endpoints: settings
            .endpoint_routes()
            .expect("default settings validate")
            .into(),
        inflight: std::sync::Arc::new(dataforseo_proxy::http::KeyLocks::default()),
        upstream_gate: dataforseo_proxy::http::UpstreamGate::default(),
        backup_metrics: std::sync::Arc::new(BackupMetrics::default()),
        reconcile_metrics: std::sync::Arc::new(
            dataforseo_proxy::reconcile::ReconcileMetrics::default(),
        ),
        metrics: std::sync::Arc::new(ProxyMetrics::default()),
        import_enabled: false,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind benchmark server");
    let addr = listener.local_addr().expect("server address");
    tokio::spawn(async move {
        axum::serve(listener, router(state))
            .await
            .expect("benchmark server");
    });

    let client = reqwest::Client::new();
    let auth = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD
            .encode(format!("{PROJECT}:bench-password-ignored"))
    );

    // Warm-up: connections, page cache and the auth/endpoint paths.
    for i in 0..20 {
        let response = client
            .post(format!("http://{addr}{PATH}"))
            .header(reqwest::header::AUTHORIZATION, &auth)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&task_for(i)).expect("serialize task"))
            .send()
            .await
            .expect("warm-up request");
        assert_eq!(response.status(), 200, "warm-up request must be a hit");
        assert_eq!(response.headers()["X-DFS-Cache"], "hit");
    }

    let mut durations = Vec::with_capacity(timed);
    let started = Instant::now();
    for i in 0..timed {
        // Cycle through the stored set: every timed request must be a hit.
        let task = task_for(i % rows);
        let request = client
            .post(format!("http://{addr}{PATH}"))
            .header(reqwest::header::AUTHORIZATION, &auth)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&task).expect("serialize task"));
        let began = Instant::now();
        let response = request.send().await.expect("timed request");
        let took = began.elapsed();
        assert_eq!(response.status(), 200, "timed request must succeed");
        assert_eq!(
            response.headers()["X-DFS-Cache"],
            "hit",
            "timed request must be served from storage"
        );
        durations.push(took);
    }
    let wall = started.elapsed();

    durations.sort();
    let pick = |quantile: f64| -> Duration {
        let rank = ((durations.len() as f64) * quantile).ceil() as usize;
        durations[rank.saturating_sub(1).min(durations.len() - 1)]
    };
    let ms = |d: Duration| d.as_secs_f64() * 1_000.0;
    println!(
        "  served {timed} hits in {:.2}s ({:.0} req/s)",
        wall.as_secs_f64(),
        timed as f64 / wall.as_secs_f64()
    );
    println!("  p50 {:>8.2} ms", ms(pick(0.50)));
    println!("  p90 {:>8.2} ms", ms(pick(0.90)));
    println!(
        "  p99 {:>8.2} ms   (budget {} ms)",
        ms(pick(0.99)),
        BUDGET_P99.as_millis()
    );
    println!(
        "  max {:>8.2} ms",
        ms(*durations.last().expect("at least one request"))
    );
    if pick(0.99) <= BUDGET_P99 {
        println!("  result: PASS — p99 inside the §12 hit-latency budget");
    } else {
        println!("  result: OVER BUDGET — p99 above 50 ms on this host");
    }
}
