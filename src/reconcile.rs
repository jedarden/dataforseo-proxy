//! Make the ledger agree with DataForSEO's own call history (plan §6.2,
//! §10.3, scenario 4), and watch the credential (EC-09).
//!
//! A run reads the last 35 days from the three free `id_list` endpoints and
//! only then, in one transaction, applies them: each provider call is matched
//! by the proxy's `tag` first and the provider task id second. A run whose
//! reads did not all succeed changes nothing, so a partial history can never
//! zero a row.
//!
//! DataForSEO returns request details (and so the `tag`) only for about the
//! last month, so the window is read as two slices: the older one without
//! metadata, matched by task id alone, and the newer one with it.

use std::{
    collections::HashSet,
    fmt,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use bytes::Bytes;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};

use crate::{
    ledger::{Ledger, LedgerError, WriteTx},
    money::MicroUsd,
    request::validate_project,
    upstream::{HISTORY_PATHS, Upstream, UpstreamError},
};

const DAY: Duration = Duration::from_secs(86_400);
/// How far back a run reads (plan §6.2).
const WINDOW: Duration = Duration::from_secs(35 * 86_400);
/// How far back metadata is requested. "One month" in DataForSEO's terms, and
/// 28 days is inside every calendar month.
const METADATA_WINDOW: Duration = Duration::from_secs(28 * 86_400);
/// An `unknown` row the provider never saw is zeroed after this (plan §6.2).
const UNMATCHED_AFTER: Duration = DAY;

/// How the history is read. The defaults are production's; tests shorten them.
#[derive(Debug, Clone)]
pub struct Options {
    /// Rows per page; the provider's maximum is 1,000.
    pub page_size: usize,
    /// `id_list` rejects times in the future, so ask up to this long ago.
    pub end_lag: Duration,
    /// Wait between calls to one `id_list` endpoint (10 a minute at most).
    pub page_pause: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            page_size: 1000,
            end_lag: Duration::from_secs(10),
            page_pause: Duration::from_secs(6),
        }
    }
}

/// What one run changed. A second run over the same history changes nothing.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    /// Ledger rows set to the provider's cost.
    pub corrected: usize,
    /// Tagged calls that had no row (after a restore).
    pub recovered: usize,
    /// Calls that did not come through this proxy, added under `external`.
    pub external: usize,
    /// `unknown` rows the provider never saw, set to $0.
    pub not_found: usize,
    /// History entries without a usable id, cost or time, left alone.
    pub unreadable: usize,
}

impl Report {
    pub fn changes(&self) -> usize {
        self.corrected + self.recovered + self.external + self.not_found
    }
}

#[derive(Debug)]
pub enum ReconcileError {
    Upstream(UpstreamError),
    /// The history endpoint answered, but not with a history page.
    Provider(String),
    Ledger(LedgerError),
}

impl fmt::Display for ReconcileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReconcileError::Upstream(e) => write!(f, "{e}"),
            ReconcileError::Provider(msg) => write!(f, "provider history: {msg}"),
            ReconcileError::Ledger(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ReconcileError {}

impl From<UpstreamError> for ReconcileError {
    fn from(e: UpstreamError) -> Self {
        ReconcileError::Upstream(e)
    }
}

impl From<LedgerError> for ReconcileError {
    fn from(e: LedgerError) -> Self {
        ReconcileError::Ledger(e)
    }
}

impl From<rusqlite::Error> for ReconcileError {
    fn from(e: rusqlite::Error) -> Self {
        ReconcileError::Ledger(LedgerError::from(e))
    }
}

/// One entry of the provider's history.
struct ProviderCall {
    id: String,
    cost: MicroUsd,
    posted: OffsetDateTime,
    tag: Option<String>,
    endpoint: String,
}

#[derive(Clone)]
pub struct Reconciler {
    upstream: Upstream,
    ledger: Ledger,
    options: Options,
}

impl Reconciler {
    pub fn new(upstream: Upstream, ledger: Ledger) -> Self {
        Self::with_options(upstream, ledger, Options::default())
    }

    pub fn with_options(upstream: Upstream, ledger: Ledger, options: Options) -> Self {
        Self {
            upstream,
            ledger,
            options,
        }
    }

    /// Read the history, then apply it.
    pub async fn run_once(&self) -> Result<Report, ReconcileError> {
        let now = OffsetDateTime::now_utc();
        let from = now - WINDOW;
        let split = now - METADATA_WINDOW;
        let to = now - self.options.end_lag;

        let mut calls = Vec::new();
        let mut unreadable = 0;
        let mut seen = HashSet::new();
        for path in HISTORY_PATHS {
            // The newer slice first: on the shared boundary the entry that
            // carries the tag wins.
            for (i, (start, end, metadata)) in [(split, to, true), (from, split, false)]
                .into_iter()
                .enumerate()
            {
                if i > 0 {
                    tokio::time::sleep(self.options.page_pause).await;
                }
                for item in self.read_slice(path, start, end, metadata).await? {
                    match parse_item(path, &item) {
                        Some(call) if seen.insert(call.id.clone()) => calls.push(call),
                        Some(_) => {}
                        None => unreadable += 1,
                    }
                }
            }
        }
        calls.sort_by(|a, b| (a.posted, &a.id).cmp(&(b.posted, &b.id)));
        let mut report = self.apply(&calls, from, now)?;
        report.unreadable = unreadable;
        Ok(report)
    }

    /// Every page of one endpoint between two instants.
    async fn read_slice(
        &self,
        path: &'static str,
        from: OffsetDateTime,
        to: OffsetDateTime,
        metadata: bool,
    ) -> Result<Vec<Value>, ReconcileError> {
        let mut items = Vec::new();
        loop {
            let request = json!([{
                "datetime_from": provider_time(from),
                "datetime_to": provider_time(to),
                "limit": self.options.page_size,
                "offset": items.len(),
                "sort": "asc",
                "include_metadata": metadata,
            }]);
            let reply = self
                .upstream
                .call_history(path, Bytes::from(request.to_string().into_bytes()))
                .await?;
            let page = history_page(path, reply.http_status, &reply.body)?;
            let full = page.len() >= self.options.page_size;
            items.extend(page);
            if !full {
                return Ok(items);
            }
            tokio::time::sleep(self.options.page_pause).await;
        }
    }

    /// Apply a complete history in one transaction.
    fn apply(
        &self,
        calls: &[ProviderCall],
        from: OffsetDateTime,
        now: OffsetDateTime,
    ) -> Result<Report, ReconcileError> {
        let conn = self.ledger.db().connection();
        let tx = WriteTx::begin(&conn)?;
        let mut report = Report::default();
        let mut matched = HashSet::new();
        for call in calls {
            let ours = call.tag.as_deref().and_then(parse_tag);
            match find_row(&tx, ours.map(|(_, call_id)| call_id), &call.id)? {
                Some(row) => {
                    matched.insert(row.id);
                    // A reserved row is a call still in flight; its own
                    // settlement comes first.
                    if row.state != "reserved"
                        && (row.state != "settled" || row.cost != Some(call.cost.as_micro()))
                    {
                        tx.execute(
                            "UPDATE ledger SET state='settled', cost_uusd=?2,
                                 provider_id=COALESCE(provider_id, ?3),
                                 note=COALESCE(note || '; ', '') || 'reconciled'
                             WHERE id=?1",
                            params![row.id, call.cost.as_micro(), call.id],
                        )?;
                        report.corrected += 1;
                    }
                }
                None => {
                    // A tag already used by another row cannot name a second
                    // call: that one is spend the proxy did not make.
                    let ours = match ours {
                        Some((_, call_id)) if call_id_taken(&tx, call_id)? => None,
                        other => other,
                    };
                    matched.insert(insert_row(&tx, call, ours)?);
                    if ours.is_some() {
                        report.recovered += 1;
                    } else {
                        report.external += 1;
                    }
                }
            }
        }
        report.not_found = zero_unmatched(&tx, &matched, from, now - UNMATCHED_AFTER)?;
        tx.commit()?;
        Ok(report)
    }
}

struct Row {
    id: i64,
    state: String,
    cost: Option<i64>,
}

/// By tag first, then by provider task id.
fn find_row(
    conn: &Connection,
    call_id: Option<&str>,
    provider_id: &str,
) -> Result<Option<Row>, rusqlite::Error> {
    let read = |r: &rusqlite::Row<'_>| {
        Ok(Row {
            id: r.get(0)?,
            state: r.get(1)?,
            cost: r.get(2)?,
        })
    };
    if let Some(call_id) = call_id {
        let row = conn
            .query_row(
                "SELECT id, state, cost_uusd FROM ledger
                 WHERE call_id=?1 AND (provider_id IS NULL OR provider_id=?2)",
                params![call_id, provider_id],
                read,
            )
            .optional()?;
        if row.is_some() {
            return Ok(row);
        }
    }
    conn.query_row(
        "SELECT id, state, cost_uusd FROM ledger WHERE provider_id=?1",
        params![provider_id],
        read,
    )
    .optional()
}

fn call_id_taken(conn: &Connection, call_id: &str) -> Result<bool, rusqlite::Error> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM ledger WHERE call_id=?1)",
        params![call_id],
        |r| r.get(0),
    )
}

/// A provider call with no row: recovered under its tag's project, or
/// recorded as `external`. The month of its provider time owns the cost.
fn insert_row(
    conn: &Connection,
    call: &ProviderCall,
    ours: Option<(&str, &str)>,
) -> Result<i64, rusqlite::Error> {
    let (project, call_id, source) = match ours {
        Some((project, call_id)) => (project, Some(call_id), "proxy"),
        None => ("external", None, "external"),
    };
    let created_at = call
        .posted
        .format(&Rfc3339)
        .expect("a parsed time formats again");
    conn.execute(
        "INSERT INTO ledger
         (call_id, created_at, project, endpoint, request_key, state,
          reserved_uusd, cost_uusd, provider_id, source, note)
         VALUES (?1, ?2, ?3, ?4, NULL, 'settled', ?5, ?5, ?6, ?7,
                 'from provider history')",
        params![
            call_id,
            created_at,
            project,
            call.endpoint,
            call.cost.as_micro(),
            call.id,
            source
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// `unknown` rows older than 24 hours that no provider call matched. Rows
/// older than the window are left alone: the history read says nothing
/// about them.
fn zero_unmatched(
    conn: &Connection,
    matched: &HashSet<i64>,
    from: OffsetDateTime,
    before: OffsetDateTime,
) -> Result<usize, rusqlite::Error> {
    let unknown: Vec<(i64, String)> = conn
        .prepare("SELECT id, created_at FROM ledger WHERE state='unknown'")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut zeroed = 0;
    for (id, created_at) in unknown {
        let Ok(created) = OffsetDateTime::parse(&created_at, &Rfc3339) else {
            continue;
        };
        if matched.contains(&id) || created < from || created > before {
            continue;
        }
        conn.execute(
            "UPDATE ledger SET state='settled', cost_uusd=0,
                 note=COALESCE(note || '; ', '') || 'not_found_at_provider'
             WHERE id=?1",
            params![id],
        )?;
        zeroed += 1;
    }
    Ok(zeroed)
}

/// `dfs-proxy:<project>:<call_id>` (plan §6.2).
fn parse_tag(tag: &str) -> Option<(&str, &str)> {
    let (project, call_id) = tag.strip_prefix("dfs-proxy:")?.split_once(':')?;
    (validate_project(project).is_ok() && !call_id.is_empty()).then_some((project, call_id))
}

/// The entries of one `id_list` reply: `tasks[0].result`, `null` when empty.
fn history_page(path: &str, status: u16, body: &[u8]) -> Result<Vec<Value>, ReconcileError> {
    let fail = |what: String| ReconcileError::Provider(format!("{path}: {what}"));
    if status != 200 {
        return Err(fail(format!("HTTP {status}")));
    }
    let mut reply: Value =
        serde_json::from_slice(body).map_err(|_| fail("reply is not JSON".to_string()))?;
    let top = reply["status_code"].as_i64();
    let task = reply["tasks"][0]["status_code"].as_i64();
    if top != Some(20_000) || task != Some(20_000) {
        return Err(fail(format!("status_code {top:?}, task {task:?}")));
    }
    match reply["tasks"][0]["result"].take() {
        Value::Array(items) => Ok(items),
        Value::Null => Ok(Vec::new()),
        _ => Err(fail("result is not a list".to_string())),
    }
}

fn parse_item(path: &str, item: &Value) -> Option<ProviderCall> {
    let id = item["id"].as_str()?.to_string();
    let cost = MicroUsd::from_json_number(item["cost"].as_number()?).ok()?;
    let posted = parse_provider_time(item["datetime_posted"].as_str()?)?;
    let tag = item["metadata"]["tag"].as_str().map(str::to_owned);
    // The history does not name the endpoint; the family is what is known.
    let endpoint = path.trim_end_matches("/id_list").to_string();
    Some(ProviderCall {
        id,
        cost,
        posted,
        tag,
        endpoint,
    })
}

/// `2026-12-14 19:14:07 +00:00`, the form `id_list` takes and returns.
pub fn provider_time(at: OffsetDateTime) -> String {
    let at = at.to_offset(UtcOffset::UTC);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} +00:00",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second()
    )
}

fn parse_provider_time(text: &str) -> Option<OffsetDateTime> {
    let (date, rest) = text.split_once(' ')?;
    let (time, offset) = rest.split_once(' ')?;
    OffsetDateTime::parse(&format!("{date}T{time}{offset}"), &Rfc3339)
        .ok()
        .map(|t| t.to_offset(UtcOffset::UTC))
}

/// When the maintenance loop does its work (plan §6.2, EC-09).
#[derive(Debug, Clone)]
pub struct Schedule {
    /// Re-read the credential files.
    pub reload_every: Duration,
    /// Test the credential even though its files did not change.
    pub check_every: Duration,
    pub reconcile_every: Duration,
    /// Try again after a run that failed.
    pub retry_after: Duration,
}

impl Default for Schedule {
    fn default() -> Self {
        Self {
            reload_every: Duration::from_secs(30),
            check_every: Duration::from_secs(300),
            reconcile_every: Duration::from_secs(6 * 3600),
            retry_after: Duration::from_secs(600),
        }
    }
}

/// The reconciliation metric (plan §13.3): the Unix time of the last
/// successful run; `0` means never. The §13.3 alert fires when it stays
/// stale for 13 hours.
#[derive(Default, Debug)]
pub struct ReconcileMetrics {
    last_success_unix: AtomicU64,
}

impl ReconcileMetrics {
    pub fn last_success_timestamp(&self) -> u64 {
        self.last_success_unix.load(Ordering::Relaxed)
    }

    /// Stamp with the current time — called only after a run that committed.
    pub fn set_success_now(&self) {
        let now = OffsetDateTime::now_utc().unix_timestamp().max(0) as u64;
        self.last_success_unix.store(now, Ordering::Relaxed);
    }
}

/// Watch the credential and reconcile, forever. Reconciliation runs at once
/// and then on schedule, and again when the credential files change. It waits
/// while the credential is missing or rejected. A succeeded run stamps
/// `metrics` (plan §13.3: `/v1/status` and the 13 h staleness alert).
pub async fn maintain(
    reconciler: Reconciler,
    credential_files: Option<(PathBuf, PathBuf)>,
    schedule: Schedule,
    metrics: std::sync::Arc<ReconcileMetrics>,
) {
    let upstream = reconciler.upstream.clone();
    let mut checked: Option<Instant> = None;
    let mut due = Instant::now();
    // Reconciliation runs beside the watch, so a long history read never
    // delays noticing a rotated credential.
    let mut running: Option<tokio::task::JoinHandle<bool>> = None;
    loop {
        let changed = credential_files.as_ref().is_some_and(|(login, password)| {
            upstream.reload_credential(login, password).unwrap_or(false)
        });
        if changed || checked.is_none_or(|at| at.elapsed() >= schedule.check_every) {
            match upstream.check_credential().await {
                Ok(()) | Err(UpstreamError::CredentialMissing) => {}
                Err(e) => eprintln!("warning: credential check failed: {e}"),
            }
            checked = Some(Instant::now());
        }

        if let Some(task) = running.take_if(|task| task.is_finished()) {
            let succeeded = task.await.unwrap_or(false);
            if succeeded {
                metrics.set_success_now();
            }
            let wait = if succeeded {
                schedule.reconcile_every
            } else {
                schedule.retry_after
            };
            due = Instant::now() + wait;
        }
        if running.is_none() && upstream.credential_ok() && (changed || Instant::now() >= due) {
            let reconciler = reconciler.clone();
            running = Some(tokio::spawn(async move {
                match reconciler.run_once().await {
                    Ok(r) => {
                        eprintln!(
                            "reconciliation: corrected {}, recovered {}, external {}, \
                             not found {}, unreadable {}",
                            r.corrected, r.recovered, r.external, r.not_found, r.unreadable
                        );
                        true
                    }
                    Err(e) => {
                        eprintln!("warning: reconciliation failed, nothing changed: {e}");
                        false
                    }
                }
            }));
        }
        tokio::time::sleep(schedule.reload_every).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_times_round_trip() {
        let at = parse_provider_time("2026-12-01 00:30:05 +02:00").expect("parses");
        assert_eq!(provider_time(at), "2026-11-30 22:30:05 +00:00");
    }

    #[test]
    fn only_well_formed_proxy_tags_name_a_project() {
        assert_eq!(
            parse_tag("dfs-proxy:example-project:abc"),
            Some(("example-project", "abc"))
        );
        for tag in [
            "mine",
            "dfs-proxy:x",
            "dfs-proxy:external:abc",
            "dfs-proxy:UP:abc",
            "dfs-proxy:example-project:",
        ] {
            assert_eq!(parse_tag(tag), None, "{tag}");
        }
    }

    #[test]
    fn a_failed_history_reply_is_an_error_not_an_empty_page() {
        for body in [
            r#"{"status_code":40100,"tasks":[]}"#,
            r#"{"status_code":20000,"tasks":[{"status_code":40501,"result":null}]}"#,
            "not json",
        ] {
            assert!(history_page("/p", 200, body.as_bytes()).is_err(), "{body}");
        }
        assert!(history_page("/p", 500, b"{}").is_err());
    }
}
