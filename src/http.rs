//! Routes, headers and error bodies (plan §6.1, §12, §14.1, §14.4).
//!
//! Every configured endpoint is registered as an **exact-match** route for
//! both host kinds: `/v3/…` (live) and `/sandbox/v3/…`. There is no prefix
//! or wildcard matching, so a crafted path cannot turn the proxy into a
//! relay (plan §3, §11). Everything else falls to the fallback and is
//! refused with 403 `endpoint_not_allowed`.
//!
//! Sandbox paid routes store and replay answers at no cost (EC-14). Live
//! **paid** routes are the only path to the live upstream, and every one of
//! them goes through the ledger (plan §3). The flow runs in a detached task
//! that holds the per-key lock (§6.3), so a disconnected caller does not
//! stop the call (EC-08) and identical arrivals share one paid call
//! (Scenario 3): look for a reusable answer — the window is the configured
//! one, or the caller's `X-DFS-Max-Age` (§14.1, EC-11; `0` bypasses the
//! lookup) — then refuse while storage is down and unprobed (Scenario 5),
//! wait for an upstream slot (§12: 10 at once, 60 s queue, then 503
//! `busy`), reserve in one transaction that checks both budgets, set the
//! task `tag` to `dfs-proxy:<project>:<call_id>`, call upstream, and store
//! the response and settle the reservation in one transaction. Live **free**
//! endpoints (`max_cost_usd = "0"`, here `appendix/user_data`) are
//! forwarded without storing, and `login` is removed from the response
//! (plan §13.1). Request bodies above 1 MiB are refused; response bodies
//! are returned exactly as DataForSEO sent them, with the §14.1 `X-DFS-*`
//! headers on every paid and sandbox answer.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use ::time::{OffsetDateTime, format_description::well_known::Rfc3339};
use axum::{
    Router,
    body::{Body, Bytes},
    extract::{MatchedPath, Path as AxumPath, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::Engine as _;
use flate2::read::GzDecoder;
use serde_json::{Value, json};
use std::io::Read as _;
use tokio::{
    sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore, oneshot},
    time,
};

use crate::{
    backup::BackupMetrics,
    config::EndpointRoute,
    ledger::{BudgetKind, Ledger, SettleOutcome, crash_point},
    money::MicroUsd,
    reconcile::ReconcileMetrics,
    request::{self, BodyError, HostKind},
    store::{ImportOutcome, NewResponse, ResponseQuery, Store, now_rfc3339},
    upstream::{CredentialState, Upstream, UpstreamError},
};

/// Request bodies above 1 MiB are refused (plan §14.4).
pub const BODY_LIMIT: usize = 1_048_576;

/// The task `tag` the proxy owns (plan §6.2): provider history returns it,
/// so reconciliation can match a call whose response never arrived.
pub fn proxy_tag(project: &str, call_id: &str) -> String {
    format!("dfs-proxy:{project}:{call_id}")
}

/// In-memory per-key locks (plan §6.3: sufficient with one process).
/// Identical requests single-flight: the first reserves and pays, the rest
/// then find its stored answer.
#[derive(Default)]
pub struct KeyLocks {
    map: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl KeyLocks {
    fn lock_for(&self, key: &str) -> Arc<AsyncMutex<()>> {
        let mut map = self.map.lock().expect("key-locks mutex is never poisoned");
        Arc::clone(
            map.entry(key.to_string())
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    /// Drop the entry once no request still holds it, so the map does not
    /// grow with every distinct request ever seen.
    fn release(&self, key: &str) {
        let mut map = self.map.lock().expect("key-locks mutex is never poisoned");
        if let Some(lock) = map.get(key)
            && Arc::strong_count(lock) == 1
        {
            map.remove(key);
        }
    }
}

/// The upstream-call admission gate (plan §12): at most 10 upstream calls
/// run at once; further calls queue for up to 60 s and then get 503 `busy`.
/// The numbers are the plan's budget; tests build a smaller gate to
/// exercise the queue without the wait.
#[derive(Clone)]
pub struct UpstreamGate {
    semaphore: Arc<Semaphore>,
    queue_timeout: Duration,
}

/// The queued wait outlived the budget (§12: then 503 busy).
#[derive(Debug)]
pub struct QueueTimeout;

impl UpstreamGate {
    pub fn new(max_concurrent: usize, queue_timeout: Duration) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(max_concurrent)),
            queue_timeout,
        }
    }

    /// Wait for an upstream-call slot within the queue budget. The permit
    /// is held across the whole upstream call, so more than
    /// `max_concurrent` calls are never in flight.
    pub async fn acquire(&self) -> Result<OwnedSemaphorePermit, QueueTimeout> {
        let acquire = self.semaphore.clone().acquire_owned();
        match time::timeout(self.queue_timeout, acquire).await {
            Ok(Ok(permit)) => Ok(permit),
            _ => Err(QueueTimeout),
        }
    }
}

impl Default for UpstreamGate {
    /// The plan §12 budget: 10 concurrent upstream calls, 60 s queue.
    fn default() -> Self {
        Self::new(10, Duration::from_secs(60))
    }
}

/// The in-memory counters `/metrics` exposes (plan §8.1 EC-03). Everything
/// else on `/metrics` is read live from the ledger, the store and the
/// upstream client, so a restart loses only these.
#[derive(Default, Debug)]
pub struct ProxyMetrics {
    /// Paid responses whose actual cost exceeded their reservation
    /// (plan §8.1 EC-03: log the endpoint, count the event).
    pub cost_over_reservation: AtomicU64,
}

impl ProxyMetrics {
    pub fn cost_over_reservation(&self) -> u64 {
        self.cost_over_reservation.load(Ordering::Relaxed)
    }

    fn count_over_reservation(&self) {
        self.cost_over_reservation.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Clone)]
pub struct AppState {
    pub store: Store,
    pub ledger: Ledger,
    pub upstream: Upstream,
    pub endpoints: Arc<Vec<EndpointRoute>>,
    pub inflight: Arc<KeyLocks>,
    pub upstream_gate: UpstreamGate,
    /// The backup metric the cycle worker stamps; `/metrics` exposes it
    /// (plan §13.3: alert when no verified backup in 13 h). Shared even when
    /// backup is unconfigured, so the gauge always exists (0 = never).
    pub backup_metrics: Arc<BackupMetrics>,
    /// The reconciliation metric the maintenance loop stamps (plan §13.3:
    /// alert when no successful reconciliation in 13 h; 0 = never).
    pub reconcile_metrics: Arc<ReconcileMetrics>,
    /// The EC-03 counter and any other in-memory counters.
    pub metrics: Arc<ProxyMetrics>,
    /// `POST /v1/import` exists only while import is enabled (plan §11,
    /// §13.2); with the default configuration the route answers 404.
    pub import_enabled: bool,
}

/// The Prometheus text exposition of the metrics the plan names (plan §13.3,
/// §14.2, §7.2, §8.1): `dfs_credential_ok`, `dfs_backup_verified_timestamp`,
/// `dfs_reconcile_last_success_timestamp`, `dfs_db_bytes`,
/// `dfs_cost_over_reservation_total`, and the spend and budget gauges the
/// §13.3 alerts compute from ("spend above 80% of the account budget", "any
/// `external` spend after cutover"). Spend gauges cover the current budget
/// month, the month the ledger counts.
async fn metrics(State(state): State<AppState>) -> Response {
    let month = month_prefix(&now_rfc3339());
    let spend = state.ledger.month_report(&month).unwrap_or_else(|e| {
        eprintln!("warning: /metrics cannot read the ledger month spend: {e}");
        crate::ledger::MonthSpend {
            total: MicroUsd::ZERO,
            projects: Vec::new(),
        }
    });
    let mut text = String::new();
    let credential = state.upstream.credential_state();
    push_gauge(
        &mut text,
        "dfs_credential_ok",
        "1 when the DataForSEO credential is loaded and accepted (plan §8.1 EC-09; \
         0 = missing or rejected; /ready stays 200 and stored answers keep working)",
        u64::from(credential == CredentialState::Ok),
    );
    push_gauge(
        &mut text,
        "dfs_backup_verified_timestamp",
        "Unix time (seconds) of the last backup upload that passed download-and-open \
         verification (plan §13.3); 0 means never.",
        state.backup_metrics.verified_timestamp(),
    );
    push_gauge(
        &mut text,
        "dfs_reconcile_last_success_timestamp",
        "Unix time (seconds) of the last successful reconciliation (plan §13.3: alert \
         when none in 13 h); 0 means never.",
        state.reconcile_metrics.last_success_timestamp(),
    );
    push_gauge(
        &mut text,
        "dfs_db_bytes",
        "Bytes of the SQLite database file and its WAL companions (plan §7.2 growth \
         signal; alert at 80% of the volume).",
        state.store.db_bytes(),
    );
    push_counter(
        &mut text,
        "dfs_cost_over_reservation_total",
        "Paid responses whose actual cost exceeded their reservation (plan §8.1 EC-03).",
        state.metrics.cost_over_reservation(),
    );
    push_gauge(
        &mut text,
        "dfs_account_month_spend_uusd",
        "Month-to-date counted spend in micro-dollars, every project and state (plan \
         §7.1, §13.3: alert above 80% of the account budget).",
        spend.total.as_micro(),
    );
    push_gauge(
        &mut text,
        "dfs_account_monthly_budget_uusd",
        "Configured account monthly budget in micro-dollars (plan §13.1).",
        state.ledger.budgets().account().as_micro(),
    );
    // One spend line per project with rows this month (zero-filled so the
    // per-project 80% alert has a series); one budget line per project that
    // has an override or rows.
    let mut seen: BTreeMap<String, ()> = BTreeMap::new();
    for (project, amount) in &spend.projects {
        push_labeled_gauge(
            &mut text,
            "dfs_project_month_spend_uusd",
            "Month-to-date counted spend per project in micro-dollars (plan §13.3: any \
             spend with project=\"external\" alerts after cutover).",
            project,
            amount.as_micro(),
        );
        seen.insert(project.clone(), ());
    }
    for project in state.ledger.budgets().project_names() {
        if seen.insert(project.clone(), ()).is_some() {
            continue;
        }
        push_labeled_gauge(
            &mut text,
            "dfs_project_month_spend_uusd",
            "Month-to-date counted spend per project in micro-dollars (plan §13.3: any \
             spend with project=\"external\" alerts after cutover).",
            &project,
            0,
        );
    }
    // Budget lines: every configured override, plus every project with rows
    // this month at its effective budget (override or default, plan §13.1).
    let mut budget_projects: BTreeMap<String, MicroUsd> = BTreeMap::new();
    for project in state.ledger.budgets().project_names() {
        let budget = state.ledger.budgets().for_project(&project);
        budget_projects.insert(project, budget);
    }
    for (project, _) in &spend.projects {
        let budget = state.ledger.budgets().for_project(project);
        budget_projects.insert(project.clone(), budget);
    }
    for (project, budget) in budget_projects {
        push_labeled_gauge(
            &mut text,
            "dfs_project_monthly_budget_uusd",
            "Configured monthly budget per project in micro-dollars: the override, or \
             the default (plan §13.1).",
            &project,
            budget.as_micro(),
        );
    }
    // Prometheus text exposition format, not JSON: scrapers read the
    // content type to pick their parser (plan §13.3).
    let mut response = Response::new(Body::from(text));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
    );
    response
}

/// Append one Prometheus gauge line with its HELP and TYPE headers.
fn push_gauge(text: &mut String, name: &str, help: &str, value: impl std::fmt::Display) {
    text.push_str(&format!(
        "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {value}\n"
    ));
}

/// Append one Prometheus counter line with its HELP and TYPE headers.
fn push_counter(text: &mut String, name: &str, help: &str, value: impl std::fmt::Display) {
    text.push_str(&format!(
        "# HELP {name} {help}\n# TYPE {name} counter\n{name} {value}\n"
    ));
}

/// Append one labeled gauge line, emitting the metric's HELP and TYPE block
/// only before its first sample.
fn push_labeled_gauge(text: &mut String, name: &str, help: &str, label: &str, value: i64) {
    if !text.contains(&format!("# TYPE {name} ")) {
        text.push_str(&format!("# HELP {name} {help}\n# TYPE {name} gauge\n"));
    }
    text.push_str(&format!(
        "{name}{{project={}}} {value}\n",
        prometheus_label(label)
    ));
}

/// Prometheus label values escape backslash, double quote and newline.
/// Project names cannot contain any of these (EC-10); imported or future
/// names still render safely.
fn prometheus_label(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// `2026-12-14T19:14:07.522Z` → `"2026-12"`: the UTC month prefix the ledger
/// and the hit table group by (plan §7.1, EC-06).
fn month_prefix(rfc3339: &str) -> String {
    rfc3339[..rfc3339.len().min(7)].to_string()
}

pub fn router(state: AppState) -> Router {
    let mut app = Router::new()
        .route("/health", get(|| async { "ok\n" }))
        .route("/ready", get(ready))
        .route("/metrics", get(metrics))
        // §14.2 proxy endpoints. These serve operators, not callers: no
        // Basic username is required (project names are self-declared and
        // not a security boundary, plan §2).
        .route("/v1/spend", get(spend_route))
        .route("/v1/responses", get(responses_route))
        .route("/v1/responses/{id}", get(response_detail_route))
        .route("/v1/status", get(status_route));
    // The import route exists only while import is enabled (plan §11, the
    // poisoned-stored-answers mitigation): registered as a real handler
    // then, and as a plain 404 otherwise — with the default configuration
    // the route is a 404, not a 403 refusal.
    if state.import_enabled {
        app = app.route("/v1/import", post(import_route));
    } else {
        app = app.route(
            "/v1/import",
            post(|| async {
                proxy_error(
                    StatusCode::NOT_FOUND,
                    "not_found",
                    "import is not enabled; set [import] enabled = true to turn it on",
                )
            }),
        );
    }
    for endpoint in state.endpoints.iter() {
        if endpoint.max_cost.is_paid() {
            // Paid: the sandbox route answers at no cost; the live route is
            // served only through the ledger's reserve-and-settle path.
            app = app
                .route(&format!("/sandbox{}", endpoint.path), post(sandbox_call))
                .route(&endpoint.path, post(live_paid_call));
        } else {
            // Free: forwarded against both hosts, never stored (§13.1).
            app = app.route(&endpoint.path, get(free_call_live)).route(
                &format!("/sandbox{}", endpoint.path),
                get(free_call_sandbox),
            );
        }
    }
    app.fallback(not_allowed).with_state(state)
}

async fn ready(State(state): State<AppState>) -> Response {
    if state.store.is_readable() {
        (StatusCode::OK, "ready\n").into_response()
    } else {
        proxy_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "storage_unavailable",
            "database is not readable",
        )
    }
}

/// `GET /v1/spend?month=YYYY-MM` (plan §14.2): the account and per-project
/// counted spend for the month, each project's budget, and the hits served
/// with the money they saved. Spend comes from [`Ledger::month_report`] —
/// the same query the budget checks run — so the report adds up to the
/// ledger by construction. No month parameter means the current budget
/// month (EC-06).
async fn spend_route(State(state): State<AppState>, uri: axum::http::Uri) -> Response {
    let params = match parse_query(&uri) {
        Ok(params) => params,
        Err(()) => {
            return invalid_parameter("the query string is malformed");
        }
    };
    let month = match params.get("month") {
        None => month_prefix(&now_rfc3339()),
        Some(m) => {
            if !is_month_prefix(m) {
                return proxy_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_parameter",
                    "month must look like YYYY-MM",
                );
            }
            m.clone()
        }
    };
    let report = match state.ledger.month_report(&month) {
        Ok(report) => report,
        Err(e) => {
            eprintln!("warning: /v1/spend cannot read the ledger: {e}");
            return proxy_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "storage_unavailable",
                "the ledger could not be read",
            );
        }
    };
    let hits = match state.store.month_hits_by_project(&month) {
        Ok(hits) => hits,
        Err(e) => {
            eprintln!("warning: /v1/spend cannot read the hit table: {e}");
            return proxy_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "storage_unavailable",
                "the hit table could not be read",
            );
        }
    };
    let budgets = state.ledger.budgets();
    let mut per_project: BTreeMap<String, (MicroUsd, i64, i64)> = BTreeMap::new();
    for (project, amount) in &report.projects {
        per_project.insert(project.clone(), (*amount, 0, 0));
    }
    for (project, count, saved) in hits {
        let entry = per_project.entry(project).or_insert((MicroUsd::ZERO, 0, 0));
        entry.1 += count;
        entry.2 += saved;
    }
    let mut projects = Vec::new();
    for (project, (spend, hits, saved_uusd)) in per_project {
        let budget = budgets.for_project(&project);
        projects.push(json!({
            "project": project,
            "spend_uusd": spend.as_micro(),
            "spend_usd": spend.to_usd_string(),
            "budget_uusd": budget.as_micro(),
            "budget_usd": budget.to_usd_string(),
            "hits": hits,
            "saved_uusd": saved_uusd,
            "saved_usd": MicroUsd::from_micro(saved_uusd).to_usd_string(),
        }));
    }
    let body = json!({
        "month": month,
        "account": {
            "spend_uusd": report.total.as_micro(),
            "spend_usd": report.total.to_usd_string(),
            "budget_uusd": budgets.account().as_micro(),
            "budget_usd": budgets.account().to_usd_string(),
            "hits": projects.iter().filter_map(|p| p["hits"].as_i64()).sum::<i64>(),
            "saved_uusd": projects.iter().filter_map(|p| p["saved_uusd"].as_i64()).sum::<i64>(),
            "saved_usd": MicroUsd::from_micro(
                projects.iter().filter_map(|p| p["saved_uusd"].as_i64()).sum::<i64>(),
            ).to_usd_string(),
        },
        "projects": projects,
    });
    json_response(body)
}

/// `GET /v1/responses` (plan §14.2): stored responses, newest first, with
/// `project`, `endpoint`, `since` and `before` filters and a `limit` capped
/// at 200. `before` is the last id seen, for keyset pagination.
async fn responses_route(State(state): State<AppState>, uri: axum::http::Uri) -> Response {
    let params = match parse_query(&uri) {
        Ok(params) => params,
        Err(()) => {
            return invalid_parameter("the query string is malformed");
        }
    };
    let limit = match params.get("limit") {
        None => DEFAULT_LIST_LIMIT,
        Some(text) => match text.parse::<usize>() {
            Ok(n @ 1..=MAX_LIST_LIMIT) => n,
            _ => {
                return proxy_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_parameter",
                    &format!("limit must be a whole number from 1 to {MAX_LIST_LIMIT}"),
                );
            }
        },
    };
    let before = match optional_id(&params, "before") {
        Ok(before) => before,
        Err(message) => return invalid_parameter(&message),
    };
    let since = match params.get("since").map(String::as_str) {
        None => None,
        Some(since) => match parse_since(since) {
            Ok(()) => Some(since),
            Err(()) => {
                return invalid_parameter(
                    "since must be a date (YYYY-MM-DD) or an RFC 3339 timestamp",
                );
            }
        },
    };
    let query = ResponseQuery {
        project: params.get("project").map(String::as_str),
        endpoint: params.get("endpoint").map(String::as_str),
        since,
        limit,
        before,
    };
    let rows = match state.store.list_responses(&query) {
        Ok(rows) => rows,
        Err(e) => {
            eprintln!("warning: /v1/responses cannot list the store: {e}");
            return proxy_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "storage_unavailable",
                "the store could not be read",
            );
        }
    };
    let items: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "id": row.id,
                "ledger_id": row.ledger_id,
                "provider_id": row.provider_id,
                "endpoint": row.endpoint,
                "project": row.project,
                "called_at": row.called_at,
                "http_status": row.http_status,
                "reusable": row.reusable,
                "body_sha256": row.body_sha256,
            })
        })
        .collect();
    json_response(json!({"responses": items}))
}

/// `GET /v1/responses/{id}` (plan §14.2): the stored response's metadata,
/// original request and body. A body that no longer decompresses or fails
/// its hash answers 404 rather than corrupted bytes.
async fn response_detail_route(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    let detail = match state.store.get_response(id) {
        Ok(Some(detail)) => detail,
        Ok(None) => {
            return proxy_error(
                StatusCode::NOT_FOUND,
                "not_found",
                "no stored response with that id",
            );
        }
        Err(e) => {
            eprintln!("warning: /v1/responses/{id} cannot be read: {e}");
            return proxy_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "storage_unavailable",
                "the store could not be read",
            );
        }
    };
    let row = &detail.row;
    let body: Value = serde_json::from_slice(&detail.body)
        .unwrap_or_else(|_| json!(String::from_utf8_lossy(&detail.body).into_owned()));
    let request: Value =
        serde_json::from_str(&detail.request_json).unwrap_or_else(|_| json!(detail.request_json));
    json_response(json!({
        "id": row.id,
        "ledger_id": row.ledger_id,
        "provider_id": row.provider_id,
        "endpoint": row.endpoint,
        "project": row.project,
        "called_at": row.called_at,
        "http_status": row.http_status,
        "reusable": row.reusable,
        "body_sha256": row.body_sha256,
        "request": request,
        "body": body,
    }))
}

/// `GET /v1/status` (plan §14.2): version, credential state, last successful
/// reconciliation, last verified backup, database size. Nothing here names a
/// credential value — only its standing (plan §3, §11).
async fn status_route(State(state): State<AppState>) -> Response {
    let stamp = |unix: u64| {
        if unix == 0 {
            Value::Null
        } else {
            match OffsetDateTime::from_unix_timestamp(unix as i64) {
                Ok(at) => json!(at.format(&Rfc3339).unwrap_or_default()),
                Err(_) => Value::Null,
            }
        }
    };
    json_response(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "credential": state.upstream.credential_state().as_str(),
        "last_reconciliation": stamp(state.reconcile_metrics.last_success_timestamp()),
        "last_verified_backup": stamp(state.backup_metrics.verified_timestamp()),
        "db_bytes": state.store.db_bytes(),
    }))
}

/// `POST /v1/import` (plan §13.2, §14.2): store one saved response
/// `{called_at_utc, endpoint, request, response}`, gzipped or plain, at most
/// 32 MiB. Re-running is safe: the provider task id (or, failing that, the
/// body bytes) is unique. Imported rows cost nothing new (plan §13.2); their
/// original cost arrives through reconciliation (§6.2).
async fn import_route(State(state): State<AppState>, body: Body) -> Response {
    let bytes: Bytes = match axum::body::to_bytes(body, IMPORT_BODY_LIMIT).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return proxy_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
                "import body is above 32 MiB",
            );
        }
    };
    import_saved_response(&state, &bytes)
}

/// The import work, synchronous once the body is read, so tests can call it
/// directly.
fn import_saved_response(state: &AppState, bytes: &[u8]) -> Response {
    // scripts/import.sh posts the saved `*.json.gz` bytes as they are; a
    // gzip payload is detected by its magic and opened here. Plain JSON from
    // a hand-rolled curl works the same.
    let plain: Vec<u8> = if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        match GzDecoder::new(bytes).read_to_end(&mut out) {
            Ok(_) => out,
            Err(e) => {
                return proxy_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_body",
                    &format!("import body is gzip but does not open: {e}"),
                );
            }
        }
    } else {
        bytes.to_vec()
    };
    let record: Value = match serde_json::from_slice(&plain) {
        Ok(record) => record,
        Err(e) => {
            return proxy_error(
                StatusCode::BAD_REQUEST,
                "invalid_body",
                &format!("import body is not valid JSON: {e}"),
            );
        }
    };
    let Some(map) = record.as_object() else {
        return proxy_error(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "import body must be a JSON object with called_at_utc, endpoint, request and response",
        );
    };
    const KNOWN: [&str; 5] = [
        "called_at_utc",
        "endpoint",
        "request",
        "response",
        "project",
    ];
    let unknown: Vec<&String> = map
        .keys()
        .filter(|k| !KNOWN.contains(&k.as_str()))
        .collect();
    if !unknown.is_empty() {
        return proxy_error(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            &format!(
                "unknown import fields: {}",
                unknown
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        );
    }
    let Some(endpoint) = map.get("endpoint").and_then(Value::as_str) else {
        return proxy_error(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "import field endpoint must be a string",
        );
    };
    // The proxy refuses every endpoint that is not in its configuration
    // (plan §3); imports are bound by the same list, and only paid
    // endpoints are ever stored (plan §13.1).
    let configured = state
        .endpoints
        .iter()
        .any(|e| e.path == endpoint && e.max_cost.is_paid());
    if !configured {
        return proxy_error(
            StatusCode::FORBIDDEN,
            "endpoint_not_allowed",
            &format!("endpoint {endpoint} is not a configured paid endpoint"),
        );
    }
    let Some(called_at) = map.get("called_at_utc").and_then(Value::as_str) else {
        return proxy_error(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "import field called_at_utc must be an RFC 3339 timestamp",
        );
    };
    let called_at = match OffsetDateTime::parse(called_at, &Rfc3339) {
        Ok(at) => match at.format(&Rfc3339) {
            Ok(text) => text,
            Err(_) => {
                return proxy_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_body",
                    "import field called_at_utc cannot be written as RFC 3339",
                );
            }
        },
        Err(_) => {
            return proxy_error(
                StatusCode::BAD_REQUEST,
                "invalid_body",
                "import field called_at_utc is not an RFC 3339 timestamp",
            );
        }
    };
    // The saved `request` is one task object, or the single-element array
    // the API was sent. Callbacks are not refused here: the request is
    // historical and will never be sent anywhere.
    let request_value = map.get("request").cloned().unwrap_or(Value::Null);
    let task = match single_task_of(&request_value) {
        Ok(task) => task,
        Err(err) => return body_error_response(&err),
    };
    let Some(response_value) = map.get("response") else {
        return proxy_error(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "import field response is required",
        );
    };
    if !response_value.is_object() {
        return proxy_error(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "import field response must be a JSON object",
        );
    }
    let project = match map.get("project") {
        None => "external".to_string(),
        Some(Value::String(name)) => {
            if let Err(message) = request::validate_project(name) {
                return proxy_error(StatusCode::BAD_REQUEST, "invalid_project", &message);
            }
            name.clone()
        }
        Some(_) => {
            return proxy_error(
                StatusCode::BAD_REQUEST,
                "invalid_body",
                "import field project must be a string",
            );
        }
    };

    let key = request::request_key(HostKind::Live, endpoint, &task);
    let response_bytes: Bytes = match serde_json::to_vec(response_value) {
        Ok(bytes) => Bytes::from(bytes),
        Err(_) => unreachable!("a parsed Value always serializes"),
    };
    let inspection = request::inspect_response(&response_bytes);
    let request_json = serde_json::to_string(&request_value).unwrap_or_else(|_| "null".to_string());
    let row = NewResponse {
        ledger_id: None, // imported rows carry no ledger row (plan §7.1)
        provider_id: inspection.provider_id.as_deref(),
        request_key: &key,
        endpoint,
        project: &project,
        request_json: &request_json,
        called_at: &called_at,
        http_status: 200,
        reusable: inspection.reusable,
        body: &response_bytes,
    };
    match state.store.import_response(&row) {
        Ok(ImportOutcome::Imported(id)) => json_response(json!({
            "status": "imported",
            "id": id,
        })),
        Ok(ImportOutcome::AlreadyStored) => json_response(json!({
            "status": "already_imported",
        })),
        Err(e) => {
            eprintln!("warning: import could not store the response: {e}");
            proxy_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "storage_unavailable",
                "the imported response could not be stored",
            )
        }
    }
}

/// The task a saved `request` holds: the object itself, or the
/// single-element array the API takes (EC-01: exactly one task).
fn single_task_of(request_value: &Value) -> Result<Value, BodyError> {
    let task = match request_value {
        Value::Array(items) => {
            if items.len() != 1 {
                return Err(BodyError {
                    status: "400",
                    code: "one_task_required",
                    message: format!("request must hold exactly one task, found {}", items.len()),
                });
            }
            &items[0]
        }
        other => other,
    };
    if !task.is_object() {
        return Err(BodyError {
            status: "400",
            code: "invalid_body",
            message: "request task must be a JSON object".to_string(),
        });
    }
    Ok(task.clone())
}

/// `limit` default for `/v1/responses` (plan §14.2: at most 200).
const DEFAULT_LIST_LIMIT: usize = 50;
const MAX_LIST_LIMIT: usize = 200;

/// The import body budget (plan §14.2: "32 MiB at most").
pub const IMPORT_BODY_LIMIT: usize = 32 * 1024 * 1024;

fn invalid_parameter(message: &str) -> Response {
    proxy_error(StatusCode::BAD_REQUEST, "invalid_parameter", message)
}

/// `before` must be a whole id when present.
fn optional_id(params: &HashMap<String, String>, name: &str) -> Result<Option<i64>, String> {
    match params.get(name) {
        None => Ok(None),
        Some(text) => text
            .parse::<i64>()
            .map(Some)
            .map_err(|_| format!("{name} must be a whole number")),
    }
}

/// A `since` filter may be a date or a full RFC 3339 timestamp; both are
/// compared to the second, so fractional precision never matters.
fn parse_since(since: &str) -> Result<(), ()> {
    if is_month_prefix(since)
        || OffsetDateTime::parse(&format!("{since}T00:00:00Z"), &Rfc3339).is_ok()
        || OffsetDateTime::parse(since, &Rfc3339).is_ok()
    {
        return Ok(());
    }
    Err(())
}

/// `YYYY-MM`, e.g. `2026-12`, with real month numbers.
fn is_month_prefix(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() == 7
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && match (b[5], b[6]) {
            (b'0', d) => (b'1'..=b'9').contains(&d),
            (b'1', d) => (b'0'..=b'2').contains(&d),
            _ => false,
        }
}

/// The query string of a URI as decoded key–value pairs: `%XX` decoded,
/// `+` meaning space. A missing value parses as an empty string; a broken
/// escape rejects the whole string so the caller answers 400 rather than
/// guessing. Hand-rolled because the proxy's query parameters are a
/// handful of dates, numbers and names, and this keeps the dependency
/// surface to what §6.4 names.
fn parse_query(uri: &axum::http::Uri) -> Result<HashMap<String, String>, ()> {
    let mut map = HashMap::new();
    let Some(query) = uri.query() else {
        return Ok(map);
    };
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = match pair.split_once('=') {
            Some((key, value)) => (key, value),
            None => (pair, ""),
        };
        map.insert(percent_decode(key)?, percent_decode(value)?);
    }
    Ok(map)
}

fn percent_decode(text: &str) -> Result<String, ()> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let hex = bytes.get(i + 1..i + 3).ok_or(())?;
                let hi = (hex[0] as char).to_digit(16).ok_or(())?;
                let lo = (hex[1] as char).to_digit(16).ok_or(())?;
                out.push(((hi << 4) | lo) as u8);
                i += 2;
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8(out).map_err(|_| ())
}

fn json_response(body: Value) -> Response {
    json_body(
        StatusCode::OK,
        Bytes::from(serde_json::to_vec(&body).expect("a parsed Value always serializes")),
        Vec::new(),
    )
}

/// Every path that is not in the configuration is refused (plan §3).
async fn not_allowed(uri: axum::http::Uri) -> Response {
    proxy_error(
        StatusCode::FORBIDDEN,
        "endpoint_not_allowed",
        &format!("endpoint {} is not in the configuration", uri.path()),
    )
}

/// A live paid call (plan §6.2 data flow). Everything after parsing runs in
/// a detached task (EC-08: the caller may disconnect, but the upstream call
/// finishes and its response is stored and settled). Every step is ordered
/// so that no paid request can exist without an earlier committed ledger
/// row (§8.3 invariant 1), and the response is stored and the reservation
/// settled in one transaction (§6.4).
async fn live_paid_call(
    State(state): State<AppState>,
    matched: MatchedPath,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let body: Bytes = match read_body_limited(body).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    // The registered route is the configured upstream path itself.
    let path = matched.as_str();

    let project = match basic_username(&headers) {
        Some(name) => name,
        None => {
            return proxy_error(
                StatusCode::UNAUTHORIZED,
                "project_required",
                "send the project name as the Basic username",
            );
        }
    };
    if let Err(message) = request::validate_project(&project) {
        return proxy_error(StatusCode::BAD_REQUEST, "invalid_project", &message);
    }
    let max_age = match parse_max_age(&headers) {
        Ok(max_age) => max_age,
        Err(()) => return invalid_max_age_response(),
    };
    let task = match request::extract_single_task(&body) {
        Ok(task) => task,
        Err(err) => return body_error_response(&err),
    };
    let key = request::request_key(HostKind::Live, path, &task);
    let max_cost = match state.endpoints.iter().find(|e| e.path == path) {
        Some(endpoint) => endpoint.max_cost,
        None => {
            return proxy_error(
                StatusCode::FORBIDDEN,
                "endpoint_not_allowed",
                &format!("endpoint {path} is not in the configuration"),
            );
        }
    };

    // Single-flight per key (§6.3) and EC-08 together: the detached task
    // holds the per-key lock for the whole reserve-call-store flow, so
    // identical requests queue behind it and share its paid call — and when
    // this handler is dropped by a disconnected caller, the task (and its
    // lock) lives on and still stores the answer.
    let key_lock = state.inflight.lock_for(&key);
    let (send, receive) = oneshot::channel();
    let flow = PaidFlow {
        state,
        path: path.to_string(),
        project,
        task,
        key: key.clone(),
        max_cost,
        max_age,
        key_lock,
    };
    tokio::spawn(async move {
        let response = flow.run().await;
        // The receiver is gone only when the caller disconnected: the
        // response was already stored and settled inside `run`.
        let _ = send.send(response);
    });
    receive.await.unwrap_or_else(|_| {
        proxy_error(
            StatusCode::BAD_GATEWAY,
            "upstream_unreachable",
            "the paid call task did not complete",
        )
    })
}

/// The paid flow the detached task runs: reuse → storage gate → admission
/// gate → reserve → call → store+settle, all under the per-key lock.
struct PaidFlow {
    state: AppState,
    path: String,
    project: String,
    task: Value,
    key: String,
    max_cost: MicroUsd,
    max_age: Option<Duration>,
    key_lock: Arc<AsyncMutex<()>>,
}

impl PaidFlow {
    async fn run(self) -> Response {
        // Wait behind any identical in-flight request; when it finishes, its
        // stored answer is found below. Holding the lock to the end of the
        // flow is what makes 20 identical arrivals one paid call (§5
        // Scenario 3).
        let guard = self.key_lock.lock().await;
        let response = paid_request_locked(
            &self.state,
            &self.path,
            &self.project,
            &self.task,
            &self.key,
            self.max_cost,
            self.max_age,
        )
        .await;
        drop(guard);
        // Drop the task's own Arc first so `release` can see the map is the
        // only holder left, then remove the (now unreferenced) entry.
        drop(self.key_lock);
        self.state.inflight.release(&self.key);
        response
    }
}

/// The flow under the per-key lock: reuse → reserve → call → store+settle.
async fn paid_request_locked(
    state: &AppState,
    path: &str,
    project: &str,
    task: &Value,
    key: &str,
    max_cost: MicroUsd,
    max_age: Option<Duration>,
) -> Response {
    // A stored answer inside the reuse window costs nothing (§5 Scenario 1).
    // `X-DFS-Max-Age: 0` skips the lookup entirely (EC-11); any other value
    // narrows or widens the window for this one call (§14.1).
    let bypass = max_age == Some(Duration::ZERO);
    if !bypass {
        let window = max_age.unwrap_or_else(|| state.store.default_reuse_window());
        if let Some(hit) = state.store.find_reusable_in_window(key, window) {
            return hit_response(state, project, hit);
        }
    }

    // Storage refused after a failed write (Scenario 5, EC-12): stored
    // answers are served above, but nothing new is paid for until a write
    // succeeds — the proxy proves that itself, there is no shell (§14.1 of
    // constraints).
    if state.store.storage_failed() && state.store.db().probe_write().is_err() {
        return proxy_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "storage_unavailable",
            "storage is unavailable; stored answers are still served",
        );
    }

    // EC-09: a missing or rejected credential refuses paid calls before any
    // reservation and without trying upstream; hits were served above.
    if !state.upstream.credential_ok() {
        return proxy_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "credential_invalid",
            "the API credential is missing or rejected; stored answers are still served",
        );
    }

    // Admission gate (§12): 10 upstream calls at once, then a 60 s queue,
    // then 503 busy. Waiting happens before the reservation, so a timed-out
    // queue never leaves a reserved row behind.
    let _permit = match state.upstream_gate.acquire().await {
        Ok(permit) => permit,
        Err(QueueTimeout) => {
            return proxy_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "busy",
                "the upstream call queue waited past 60 s; try again shortly",
            );
        }
    };

    let reservation = match state
        .ledger
        .reserve(project, path, key, max_cost, &now_rfc3339())
    {
        Ok(reservation) => reservation,
        Err(refusal) => return budget_refusal_response(&refusal),
    };
    // ---- crash point: reservation committed, request not yet sent ----
    crash_point("after_reserve");

    // The proxy owns the `tag` field (plan §6.2); the caller's is dropped.
    let tagged_task = set_task_tag(task, &proxy_tag(project, &reservation.call_id));
    let sent_json = match serde_json::to_string(&json!([tagged_task])) {
        Ok(text) => text,
        Err(e) => {
            return proxy_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "invalid_body",
                &format!("cannot serialize the upstream request: {e}"),
            );
        }
    };
    let reply = match state
        .upstream
        .call_live(path, Bytes::from(sent_json.clone().into_bytes()))
        .await
    {
        Ok(reply) => reply,
        Err(e) => {
            // Connect refused before sending: nothing was bought (§8.2).
            // Everything else (timeout, dropped connection) counts the
            // reservation in full until reconciliation (§8.2, R2).
            let refund = matches!(e, UpstreamError::Connect(_));
            let reason = if refund {
                "upstream connection refused before sending"
            } else {
                "upstream did not answer (timeout or dropped connection)"
            };
            let outcome = if refund {
                state.ledger.refund(&reservation, reason)
            } else {
                state.ledger.mark_unknown(&reservation, reason)
            };
            if let Err(le) = outcome {
                eprintln!("warning: could not update ledger after upstream error: {le}");
            }
            let charge = if refund {
                MicroUsd::ZERO
            } else {
                max_cost // an unknown counts the reservation until reconciled
            };
            let remaining = state
                .ledger
                .budget_remaining(project)
                .unwrap_or(MicroUsd::ZERO);
            return paid_upstream_error_response(
                &e,
                charge.to_usd_string(),
                remaining.to_usd_string(),
                &now_rfc3339(),
            );
        }
    };

    // ---- crash point: upstream answered, nothing stored or settled ----
    crash_point("after_response");

    let inspection = request::inspect_response(&reply.body);
    let cost = top_level_cost(&reply.body);
    let called_at = now_rfc3339();
    let row = NewResponse {
        ledger_id: Some(reservation.ledger_id),
        provider_id: inspection.provider_id.as_deref(),
        request_key: key,
        endpoint: path,
        project,
        request_json: &sent_json,
        called_at: &called_at,
        http_status: reply.http_status,
        reusable: inspection.reusable,
        body: &reply.body,
    };
    let mut stored_header = "true".to_string();
    let outcome = match state
        .ledger
        .record_response_and_settle(&reservation, &row, cost)
    {
        Ok(outcome) => outcome,
        Err(e) => {
            // Storage failed after the response arrived: the caller still
            // gets the body with X-DFS-Stored: false, and the reservation
            // settles without a stored row (plan §5 Scenario 5).
            eprintln!("warning: could not store response and settle: {e}");
            stored_header = "false".to_string();
            match state.ledger.settle_without_response(&reservation, cost) {
                Ok(outcome) => outcome,
                Err(e) => {
                    eprintln!("warning: ledger row stays reserved after settle failure: {e}");
                    SettleOutcome::Unknown
                }
            }
        }
    };
    let charge = match outcome {
        SettleOutcome::Settled(amount) => amount,
        SettleOutcome::Unknown => max_cost, // counted in full until reconciled
    };
    // EC-03: the actual cost passed the reservation. The response is still
    // returned and stored and the ledger settles at the actual cost; the
    // event is counted for /metrics (plan §8.1).
    if cost.is_some_and(|actual| actual > max_cost) {
        state.metrics.count_over_reservation();
    }
    let remaining = state
        .ledger
        .budget_remaining(project)
        .unwrap_or(MicroUsd::ZERO);
    let cache = if bypass { "bypass" } else { "miss" };
    json_body(
        StatusCode::from_u16(reply.http_status).unwrap_or(StatusCode::BAD_GATEWAY),
        reply.body,
        [
            ("X-DFS-Cache", cache.to_string()),
            ("X-DFS-Called-At", called_at),
            ("X-DFS-Charge-USD", charge.to_usd_string()),
            ("X-DFS-Budget-Remaining-USD", remaining.to_usd_string()),
            ("X-DFS-Stored", stored_header),
        ]
        .into(),
    )
}

/// `X-DFS-Max-Age: <seconds>` (§14.1, EC-11): `None` when the header is
/// absent; `Some(0)` forces a fresh call. Anything unparsable is a 400.
fn parse_max_age(headers: &HeaderMap) -> Result<Option<Duration>, ()> {
    let Some(value) = headers.get("x-dfs-max-age") else {
        return Ok(None);
    };
    let text = value.to_str().map_err(|_| ())?;
    let seconds: u64 = text.trim().parse().map_err(|_| ())?;
    Ok(Some(Duration::from_secs(seconds)))
}

fn invalid_max_age_response() -> Response {
    proxy_error(
        StatusCode::BAD_REQUEST,
        "invalid_max_age",
        "X-DFS-Max-Age must be a whole number of seconds, 0 or more",
    )
}

/// Set `tag` on the task object (plan §6.2: the proxy owns the field).
fn set_task_tag(task: &Value, tag: &str) -> Value {
    let mut task = task.clone();
    if let Value::Object(map) = &mut task {
        map.insert("tag".to_string(), Value::String(tag.to_string()));
    }
    task
}

/// The response's top-level `cost` (plan §4: settle replaces the
/// reservation with the actual cost reported there). `None` when the body is
/// not JSON or has no numeric `cost` (EC-04).
fn top_level_cost(body: &[u8]) -> Option<MicroUsd> {
    let parsed: Value = serde_json::from_slice(body).ok()?;
    parsed
        .get("cost")?
        .as_number()
        .and_then(|n| MicroUsd::from_json_number(n).ok())
}

/// A hit: the original body with `X-DFS-Charge-USD: 0.000000` (§14.1). The
/// served hit is recorded for `/v1/spend`'s "hits, money saved" (plan
/// §14.2): the saved amount is the original `cost` in the body — what the
/// reuse window did not spend. A failed record must not fail the hit, so it
/// is logged and carried.
fn hit_response(state: &AppState, project: &str, hit: crate::store::StoredResponse) -> Response {
    let saved = top_level_cost(&hit.body).unwrap_or(MicroUsd::ZERO);
    if let Err(e) = state
        .store
        .record_hit(project, saved.as_micro(), &now_rfc3339())
    {
        eprintln!("warning: served a hit but could not record it: {e}");
    }
    let remaining = state
        .ledger
        .budget_remaining(project)
        .unwrap_or_else(|_| state.ledger.budgets().account());
    json_body(
        StatusCode::OK,
        hit.body.into(),
        [
            ("X-DFS-Cache", "hit".to_string()),
            ("X-DFS-Called-At", hit.called_at),
            ("X-DFS-Charge-USD", "0.000000".to_string()),
            ("X-DFS-Budget-Remaining-USD", remaining.to_usd_string()),
            ("X-DFS-Stored", "true".to_string()),
        ]
        .into(),
    )
}

/// 402 `budget_exceeded`, naming which budget and when it resets (§14.4).
fn budget_refusal_response(refusal: &crate::ledger::LedgerError) -> Response {
    let message = match refusal {
        crate::ledger::LedgerError::BudgetExhausted(r) => match r.kind {
            BudgetKind::Account => format!(
                "the account monthly budget is exhausted; it resets at {}",
                r.resets_at
            ),
            BudgetKind::Project => format!(
                "the monthly budget for this project is exhausted; it resets at {}",
                r.resets_at
            ),
        },
        other => format!("reservation refused: {other}"),
    };
    proxy_error(StatusCode::PAYMENT_REQUIRED, "budget_exceeded", &message)
}

async fn read_body_limited(body: Body) -> Result<Bytes, Response> {
    match axum::body::to_bytes(body, BODY_LIMIT).await {
        Ok(bytes) => Ok(bytes),
        Err(_) => Err(proxy_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "body_too_large",
            "request body is above 1 MiB",
        )),
    }
}

async fn free_call_live(
    State(state): State<AppState>,
    matched: MatchedPath,
    headers: HeaderMap,
) -> Response {
    // The registered route for the live host is the upstream path itself.
    free_call(state, matched.as_str().to_string(), HostKind::Live, headers).await
}

async fn free_call_sandbox(
    State(state): State<AppState>,
    matched: MatchedPath,
    headers: HeaderMap,
) -> Response {
    let upstream_path = matched
        .as_str()
        .strip_prefix("/sandbox")
        .expect("sandbox routes always carry the /sandbox prefix")
        .to_string();
    free_call(state, upstream_path, HostKind::Sandbox, headers).await
}

/// Forward a free call and drop `login` from the response. Free calls are
/// never stored and never write a ledger row (plan §13.1).
async fn free_call(
    state: AppState,
    upstream_path: String,
    kind: HostKind,
    headers: HeaderMap,
) -> Response {
    let project = match basic_username(&headers) {
        Some(name) => name,
        None => {
            return proxy_error(
                StatusCode::UNAUTHORIZED,
                "project_required",
                "send the project name as the Basic username",
            );
        }
    };
    if let Err(message) = request::validate_project(&project) {
        return proxy_error(StatusCode::BAD_REQUEST, "invalid_project", &message);
    }

    // Admission gate (§12): a free call is an upstream call too.
    let _permit = match state.upstream_gate.acquire().await {
        Ok(permit) => permit,
        Err(QueueTimeout) => {
            return proxy_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "busy",
                "the upstream call queue waited past 60 s; try again shortly",
            );
        }
    };

    match state.upstream.call_free(kind, &upstream_path).await {
        Ok(reply) => {
            let body = remove_login_field(&reply.body);
            json_body(
                StatusCode::from_u16(reply.http_status).unwrap_or(StatusCode::BAD_GATEWAY),
                body,
                Vec::new(),
            )
        }
        Err(e) => upstream_error_response(&e),
    }
}

async fn sandbox_call(
    State(state): State<AppState>,
    matched: MatchedPath,
    headers: HeaderMap,
    body: Body,
) -> Response {
    // Bodies above 1 MiB are refused with the §14.4 shape (413
    // body_too_large). Reading is bounded here rather than by an extractor
    // default limit, so the error is a proxy error, not a plain rejection.
    let body: Bytes = match read_body_limited(body).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    // The registered route is /sandbox + the configured upstream path.
    let upstream_path = matched
        .as_str()
        .strip_prefix("/sandbox")
        .expect("sandbox routes always carry the /sandbox prefix");

    // Callers send the project name as the Basic username; any password is
    // ignored and never forwarded (plan §14.1).
    let project = match basic_username(&headers) {
        Some(name) => name,
        None => {
            return proxy_error(
                StatusCode::UNAUTHORIZED,
                "project_required",
                "send the project name as the Basic username",
            );
        }
    };
    if let Err(message) = request::validate_project(&project) {
        return proxy_error(StatusCode::BAD_REQUEST, "invalid_project", &message);
    }

    if let Some(len) = content_length(&headers)
        && len > BODY_LIMIT
    {
        return proxy_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "body_too_large",
            "request body is above 1 MiB",
        );
    }

    let max_age = match parse_max_age(&headers) {
        Ok(max_age) => max_age,
        Err(()) => return invalid_max_age_response(),
    };
    let task = match request::extract_single_task(&body) {
        Ok(task) => task,
        Err(err) => return body_error_response(&err),
    };
    let key = request::request_key(HostKind::Sandbox, upstream_path, &task);

    // A stored answer inside the reuse window costs nothing (EC-14); the
    // reuse window is per-call overridable exactly as on the live route.
    let bypass = max_age == Some(Duration::ZERO);
    if !bypass {
        let window = max_age.unwrap_or_else(|| state.store.default_reuse_window());
        if let Some(hit) = state.store.find_reusable_in_window(&key, window) {
            let remaining = state
                .ledger
                .budget_remaining(&project)
                .unwrap_or(MicroUsd::ZERO);
            return json_body(
                StatusCode::OK,
                hit.body.into(),
                [
                    ("X-DFS-Cache", "hit".to_string()),
                    ("X-DFS-Called-At", hit.called_at),
                    ("X-DFS-Charge-USD", "0.000000".to_string()),
                    ("X-DFS-Budget-Remaining-USD", remaining.to_usd_string()),
                    ("X-DFS-Stored", "true".to_string()),
                ]
                .into(),
            );
        }
    }

    // Admission gate (§12): sandbox calls are upstream calls too.
    let _permit = match state.upstream_gate.acquire().await {
        Ok(permit) => permit,
        Err(QueueTimeout) => {
            return proxy_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "busy",
                "the upstream call queue waited past 60 s; try again shortly",
            );
        }
    };

    // Miss: call the sandbox, store the exact body, replay it later.
    let sent_body = body.clone();
    match state.upstream.call_sandbox(upstream_path, body).await {
        Ok(reply) => {
            let inspection = request::inspect_response(&reply.body);
            let called_at = now_rfc3339();
            let row = NewResponse {
                ledger_id: None, // sandbox rows carry no ledger row (EC-14)
                provider_id: inspection.provider_id.as_deref(),
                request_key: &key,
                endpoint: upstream_path,
                project: &project,
                request_json: &String::from_utf8_lossy(&sent_body),
                called_at: &called_at,
                http_status: reply.http_status,
                reusable: inspection.reusable,
                body: &reply.body,
            };
            let mut stored_header = "true".to_string();
            if let Err(e) = state.store.insert(&row) {
                // The caller still gets the body; the failure is loud
                // (Scenario 5 keeps serving, storage problems are visible).
                eprintln!("warning: could not store response: {e}");
                stored_header = "false".to_string();
            }
            let remaining = state
                .ledger
                .budget_remaining(&project)
                .unwrap_or(MicroUsd::ZERO);
            let cache = if bypass { "bypass" } else { "miss" };
            json_body(
                StatusCode::from_u16(reply.http_status).unwrap_or(StatusCode::BAD_GATEWAY),
                reply.body,
                [
                    ("X-DFS-Cache", cache.to_string()),
                    ("X-DFS-Called-At", called_at),
                    ("X-DFS-Charge-USD", "0.000000".to_string()),
                    ("X-DFS-Budget-Remaining-USD", remaining.to_usd_string()),
                    ("X-DFS-Stored", stored_header),
                ]
                .into(),
            )
        }
        Err(e) => upstream_error_response(&e),
    }
}

/// Remove every `login` field from a JSON body (plan §13.1: user_data is
/// returned with `login` removed). A body that is not JSON passes through
/// unchanged; when nothing is removed the original bytes are returned so
/// responses stay byte-exact.
fn remove_login_field(body: &[u8]) -> Bytes {
    let mut value: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return Bytes::copy_from_slice(body),
    };
    if remove_login(&mut value) {
        match serde_json::to_vec(&value) {
            Ok(bytes) => Bytes::from(bytes),
            Err(_) => Bytes::copy_from_slice(body),
        }
    } else {
        Bytes::copy_from_slice(body)
    }
}

fn remove_login(value: &mut Value) -> bool {
    match value {
        Value::Object(map) => {
            let mut removed = map.remove("login").is_some();
            for item in map.values_mut() {
                removed |= remove_login(item);
            }
            removed
        }
        Value::Array(items) => items
            .iter_mut()
            .fold(false, |any, item| remove_login(item) | any),
        _ => false,
    }
}

fn content_length(headers: &HeaderMap) -> Option<usize> {
    headers
        .get(header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

fn basic_username(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let encoded = raw
        .strip_prefix("Basic ")
        .or_else(|| raw.strip_prefix("basic "))?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let (user, _ignored_password) = text.split_once(':')?;
    Some(user.to_string())
}

fn body_error_response(err: &BodyError) -> Response {
    let status = match err.status {
        "400" => StatusCode::BAD_REQUEST,
        other => {
            eprintln!("warning: unmapped body error status {other}");
            StatusCode::BAD_REQUEST
        }
    };
    proxy_error(status, err.code, &err.message)
}

/// A free or sandbox upstream error: the §14.4 shape with
/// `X-DFS-Proxy-Error`. No charge headers — nothing was bought.
fn upstream_error_response(err: &UpstreamError) -> Response {
    let (status, code, message) = classify_upstream_error(err);
    proxy_error(status, code, message)
}

/// A paid upstream error: the §14.4 shape with `X-DFS-Proxy-Error`, plus
/// the §14.1 charge headers — the ledger effect of the call is already
/// decided (refunded at 0, or `unknown` counting the reservation).
fn paid_upstream_error_response(
    err: &UpstreamError,
    charge: String,
    remaining: String,
    called_at: &str,
) -> Response {
    let (status, code, message) = classify_upstream_error(err);
    let body = json!({"error": {"code": code, "message": message, "retryable": false}});
    let mut response = (status, axum::Json(body)).into_response();
    if let Ok(value) = header::HeaderValue::from_str(code) {
        response.headers_mut().insert("X-DFS-Proxy-Error", value);
    }
    for (name, value) in [
        ("X-DFS-Cache", "miss".to_string()),
        ("X-DFS-Called-At", called_at.to_string()),
        ("X-DFS-Charge-USD", charge),
        ("X-DFS-Budget-Remaining-USD", remaining),
        ("X-DFS-Stored", "false".to_string()),
    ] {
        if let (Ok(name), Ok(value)) = (
            header::HeaderName::from_bytes(name.as_bytes()),
            header::HeaderValue::from_str(&value),
        ) {
            response.headers_mut().insert(name, value);
        }
    }
    response
}

fn classify_upstream_error(err: &UpstreamError) -> (StatusCode, &'static str, &'static str) {
    match err {
        UpstreamError::CredentialMissing | UpstreamError::CredentialUnreadable(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "credential_invalid",
            "the API credential is missing or unreadable",
        ),
        UpstreamError::Connect(_) => (
            StatusCode::BAD_GATEWAY,
            "upstream_unreachable",
            "the upstream host could not be reached",
        ),
        UpstreamError::Timeout(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            "upstream_timeout",
            "the upstream host did not answer in time",
        ),
        UpstreamError::Other(_) => (
            StatusCode::BAD_GATEWAY,
            "upstream_unreachable",
            "the upstream call failed",
        ),
    }
}

/// §14.4: proxy errors are JSON with an `X-DFS-Proxy-Error` header, so a
/// proxy error is never mistaken for a DataForSEO one.
fn proxy_error(status: StatusCode, code: &str, message: &str) -> Response {
    let body = json!({"error": {"code": code, "message": message, "retryable": false}});
    let mut response = (status, axum::Json(body)).into_response();
    if let Ok(value) = header::HeaderValue::from_str(code) {
        response.headers_mut().insert("X-DFS-Proxy-Error", value);
    }
    response
}

fn json_body(status: StatusCode, body: Bytes, headers: Vec<(&'static str, String)>) -> Response {
    let mut response = Response::new(axum::body::Body::from(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    for (name, value) in headers {
        if let (Ok(name), Ok(value)) = (
            header::HeaderName::from_bytes(name.as_bytes()),
            header::HeaderValue::from_str(&value),
        ) {
            response.headers_mut().insert(name, value);
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_is_removed_wherever_it_appears() {
        let body = br#"{"status_code":20000,"cost":0,"login":"user@example.invalid","money":{"balance":5000},"price":{"serp":0.002},"tasks":[{"login":"nested"}]}"#;
        let cleaned = remove_login_field(body);
        let text = String::from_utf8(cleaned.to_vec()).expect("utf8");
        assert!(!text.contains("login"), "login must be gone: {text}");
        assert!(text.contains("balance"), "the rest of the body stays");
        assert!(text.contains("serp"), "nested numbers stay");
    }

    #[test]
    fn a_body_without_login_is_returned_byte_for_byte() {
        let body = br#"{"status_code":20000,"cost":0}"#;
        assert_eq!(remove_login_field(body), Bytes::from_static(body));
        // Non-JSON bodies pass through untouched.
        assert_eq!(remove_login_field(b"oops"), Bytes::from_static(b"oops"));
    }
}
