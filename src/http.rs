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
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{MatchedPath, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::Engine as _;
use serde_json::{Value, json};
use tokio::{
    sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore, oneshot},
    time,
};

use crate::{
    backup::BackupMetrics,
    config::EndpointRoute,
    ledger::{BudgetKind, Ledger, SettleOutcome, crash_point},
    money::MicroUsd,
    request::{self, BodyError, HostKind},
    store::{NewResponse, Store, now_rfc3339},
    upstream::{Upstream, UpstreamError},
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
}

/// `/metrics` (plan §13.3, §14.2). Prometheus text; the metrics the backup
/// bead owns live here, later beads add theirs alongside.
async fn metrics(State(state): State<AppState>) -> impl IntoResponse {
    format!(
        "# HELP dfs_backup_verified_timestamp Unix time (seconds) of the last \
         backup upload that passed download-and-open verification (plan §13.3); \
         0 means never.\n\
         # TYPE dfs_backup_verified_timestamp gauge\n\
         dfs_backup_verified_timestamp {}\n",
        state.backup_metrics.verified_timestamp()
    )
}

pub fn router(state: AppState) -> Router {
    let mut app = Router::new()
        .route("/health", get(|| async { "ok\n" }))
        .route("/ready", get(ready))
        .route("/metrics", get(metrics));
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
            return hit_response(&state.ledger, project, hit);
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

/// A hit: the original body with `X-DFS-Charge-USD: 0.000000` (§14.1).
fn hit_response(ledger: &Ledger, project: &str, hit: crate::store::StoredResponse) -> Response {
    let remaining = ledger
        .budget_remaining(project)
        .unwrap_or_else(|_| ledger.budgets().account());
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
