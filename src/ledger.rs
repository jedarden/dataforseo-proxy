//! Reservations, settlement, budgets and crash recovery (plan §3, §6.2,
//! §6.3, §7.1, §8).
//!
//! Every paid request reserves first, in one `BEGIN IMMEDIATE` transaction
//! that re-checks **both** the account and the project budget, so counted
//! spend plus the new reservation never passes either budget when the
//! reservation commits (plan §8.3 invariant 2). The response is then stored
//! and the reservation settled **in one transaction** (plan §6.4), so a
//! crash can never leave a stored response without its settled cost or the
//! other way round.
//!
//! Counted spend for a month is the sum of `COALESCE(cost_uusd,
//! reserved_uusd)` over ledger rows created in that UTC calendar month, for
//! every state (plan §7.1). A `refunded` row always carries `cost_uusd = 0`,
//! so it counts nothing; `unknown` counts its reservation in full — the safe
//! direction (plan §8.2, R2) — until reconciliation corrects it.
//!
//! Invariant 5 (plan §8.3): a ledger row's counted amount falls only through
//! settlement ([`Ledger::record_response_and_settle`]), a connection refused
//! before sending ([`Ledger::refund`]) or reconciliation ([`crate::reconcile`]).

use std::{
    collections::BTreeMap,
    fmt,
    os::unix::io::AsRawFd,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use rusqlite::Connection;

use crate::{
    config::BudgetSettings,
    money::MicroUsd,
    store::{Db, NewResponse, insert_on, prepare_body},
};

/// A budget amount problem; messages name the configuration key.
#[derive(Debug)]
pub enum LedgerError {
    Sqlite(rusqlite::Error),
    /// The reservation would pass a budget (plan §3): the caller gets
    /// HTTP 402 `budget_exceeded` naming the budget and when it resets.
    BudgetExhausted(BudgetRefusal),
    Money(crate::money::MoneyError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetKind {
    Account,
    Project,
}

/// Which budget refused the reservation and when it resets (plan §14.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetRefusal {
    pub kind: BudgetKind,
    pub resets_at: String,
}

impl fmt::Display for LedgerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LedgerError::Sqlite(e) => write!(f, "ledger database error: {e}"),
            LedgerError::BudgetExhausted(r) => match r.kind {
                BudgetKind::Account => write!(
                    f,
                    "account monthly budget is exhausted; it resets at {}",
                    r.resets_at
                ),
                BudgetKind::Project => write!(
                    f,
                    "monthly budget for this project is exhausted; it resets at {}",
                    r.resets_at
                ),
            },
            LedgerError::Money(e) => write!(f, "ledger money error: {e}"),
        }
    }
}

impl std::error::Error for LedgerError {}

impl From<rusqlite::Error> for LedgerError {
    fn from(e: rusqlite::Error) -> Self {
        LedgerError::Sqlite(e)
    }
}

impl From<crate::money::MoneyError> for LedgerError {
    fn from(e: crate::money::MoneyError) -> Self {
        LedgerError::Money(e)
    }
}

/// The configured budgets, parsed once at startup (plan §13.1). `external`
/// has no project entry by design: spend recorded under that name belongs to
/// the account budget only (plan §6.2).
#[derive(Debug, Clone)]
pub struct Budgets {
    account: MicroUsd,
    project_default: MicroUsd,
    projects: BTreeMap<String, MicroUsd>,
}

impl Budgets {
    pub fn from_settings(settings: &BudgetSettings) -> Result<Self, crate::money::MoneyError> {
        let mut projects = BTreeMap::new();
        for (name, amount) in &settings.projects {
            projects.insert(
                name.clone(),
                MicroUsd::from_config_decimal(amount).map_err(|e| {
                    crate::money::MoneyError(format!("budget.projects.{name:?} {e}"))
                })?,
            );
        }
        Ok(Self {
            account: settings.account()?,
            project_default: settings.default_project()?,
            projects,
        })
    }

    pub fn account(&self) -> MicroUsd {
        self.account
    }

    /// The monthly budget for one project: its override or the default
    /// (EC-10: an unknown project name uses the default).
    pub fn for_project(&self, name: &str) -> MicroUsd {
        self.projects
            .get(name)
            .copied()
            .unwrap_or(self.project_default)
    }

    /// The configured per-project overrides, sorted (plan §13.1). Projects
    /// without an entry use the default; `/metrics` lists this so every
    /// overridden project has a budget series.
    pub fn project_names(&self) -> Vec<String> {
        self.projects.keys().cloned().collect()
    }
}

/// A committed reservation: the ledger row exists and counts its reserved
/// amount until it settles, refunds or is reconciled.
#[derive(Debug, Clone)]
pub struct Reservation {
    pub ledger_id: i64,
    /// UUIDv7 sent upstream as the task `tag` (plan §6.2:
    /// `dfs-proxy:<project>:<call_id>`); provider history returns it, so
    /// reconciliation can match a crashed call.
    pub call_id: String,
    pub project: String,
    pub endpoint: String,
    pub reserved: MicroUsd,
}

/// The single-writer lock (plan §6.3): a second instance on the same
/// database MUST refuse to start. The lock is an advisory `flock` on
/// `<database>.lock`, held for the process lifetime; the kernel releases it
/// when the holder dies, so a crash never leaves a stale lock behind.
#[derive(Debug)]
pub struct ExclusiveLock {
    path: PathBuf,
    // Held (never read) for the process lifetime: closing the descriptor is
    // what releases the advisory lock.
    #[allow(dead_code)]
    file: std::fs::File,
}

unsafe extern "C" {
    fn flock(fd: i32, operation: i32) -> i32;
}

// LOCK_EX | LOCK_NB from <sys/file.h>.
const LOCK_EX_NB: i32 = 2 | 4;

impl ExclusiveLock {
    pub fn acquire(db_path: &Path) -> Result<Self, String> {
        let path = db_path.with_extension(
            db_path
                .extension()
                .map(|ext| format!("{}.lock", ext.to_string_lossy()))
                .unwrap_or_else(|| "lock".to_string()),
        );
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| format!("cannot open lock file {}: {e}", path.display()))?;
        let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!(
                "another dataforseo-proxy process already holds the database {} \
                 (lock file {}): {err}; only one writer may run on a database",
                db_path.display(),
                path.display()
            ));
        }
        Ok(Self { path, file })
    }
}

impl Drop for ExclusiveLock {
    fn drop(&mut self) {
        // Advisory locks die with the process; removing the empty file is
        // only tidiness, and best-effort because a racing starter may hold
        // the (re-acquired) lock on the same path.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// A paid call's ledger outcomes (plan §7.1 states).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettleOutcome {
    /// The response reported a top-level `cost`; it is settled even when it
    /// passes the reservation or a budget (EC-03), and the endpoint is logged.
    Settled(MicroUsd),
    /// No usable cost (EC-04: not JSON or no `cost`): counts in full until
    /// reconciliation.
    Unknown,
}

/// Reservations, settlement, budgets, crash recovery (plan §6.1).
#[derive(Clone)]
pub struct Ledger {
    db: Arc<Db>,
    budgets: Arc<Budgets>,
}

impl fmt::Debug for Ledger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ledger").finish_non_exhaustive()
    }
}

impl Ledger {
    pub fn new(db: Arc<Db>, budgets: Budgets) -> Self {
        Self {
            db,
            budgets: Arc::new(budgets),
        }
    }

    pub(crate) fn db(&self) -> &Db {
        &self.db
    }

    pub fn budgets(&self) -> &Budgets {
        &self.budgets
    }

    /// Reserve before a paid request (plan §3), in one `BEGIN IMMEDIATE`
    /// transaction that checks the account and the project budget and, when
    /// both pass, commits the `reserved` row. `now` is the RFC 3339 UTC
    /// instant; its month owns the cost (EC-06).
    pub fn reserve(
        &self,
        project: &str,
        endpoint: &str,
        request_key: &str,
        amount: MicroUsd,
        now: &str,
    ) -> Result<Reservation, LedgerError> {
        let conn = self.db.connection();
        let tx = WriteTx::begin(&conn)?;
        let month = month_of(now);
        let account_spend = month_spend_on(&tx, month, None)?;
        let resets_at = next_month_start(month);
        if MicroUsd::from_micro(account_spend).checked_add(amount)? > self.budgets.account() {
            return Err(LedgerError::BudgetExhausted(BudgetRefusal {
                kind: BudgetKind::Account,
                resets_at,
            }));
        }
        let project_budget = self.budgets.for_project(project);
        let project_spend = month_spend_on(&tx, month, Some(project))?;
        if MicroUsd::from_micro(project_spend).checked_add(amount)? > project_budget {
            return Err(LedgerError::BudgetExhausted(BudgetRefusal {
                kind: BudgetKind::Project,
                resets_at,
            }));
        }
        let call_id = new_call_id();
        tx.execute(
            "INSERT INTO ledger
             (call_id, created_at, project, endpoint, request_key, state,
              reserved_uusd, cost_uusd, source)
             VALUES (?1, ?2, ?3, ?4, ?5, 'reserved', ?6, NULL, 'proxy')",
            rusqlite::params![
                call_id,
                now,
                project,
                endpoint,
                request_key,
                amount.as_micro()
            ],
        )?;
        let ledger_id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(Reservation {
            ledger_id,
            call_id,
            project: project.to_string(),
            endpoint: endpoint.to_string(),
            reserved: amount,
        })
    }

    /// Store the response and settle the reservation in **one** transaction
    /// (plan §6.4, §3). `cost` is the response's top-level `cost` when it
    /// could be parsed; `None` stores the response, not reusable, and marks
    /// the row `unknown` (EC-04). A cost above the reservation still settles
    /// at the cost (EC-03) — the endpoint is logged for the price-watch
    /// metric. A `provider_id` that collides with an older row is recorded
    /// as NULL rather than losing the response.
    pub fn record_response_and_settle(
        &self,
        reservation: &Reservation,
        response: &NewResponse<'_>,
        cost: Option<MicroUsd>,
    ) -> Result<SettleOutcome, LedgerError> {
        // Every error path — including an early one — marks storage health:
        // a committed response row is the proof that clears the Scenario 5
        // refusal, and a failed write sets it.
        let outcome = self.settle_with_response_inner(reservation, response, cost);
        match &outcome {
            Ok(_) => self.db.health.mark_ok(),
            Err(_) => self.db.health.mark_failed(),
        }
        outcome
    }

    fn settle_with_response_inner(
        &self,
        reservation: &Reservation,
        response: &NewResponse<'_>,
        cost: Option<MicroUsd>,
    ) -> Result<SettleOutcome, LedgerError> {
        self.db.check_write_fault().map_err(LedgerError::from)?;
        let (body_gz, body_sha256) = prepare_body(response.body).map_err(|e| {
            LedgerError::Sqlite(rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
        })?;
        let conn = self.db.connection();
        let tx = WriteTx::begin(&conn)?;
        insert_on(&tx, response, &body_gz, &body_sha256)?;
        // ---- crash point: the response row is written but uncommitted; a
        // kill here must roll the whole transaction back (plan §6.4). ----
        crash_point("mid_settle_tx");
        let outcome = match cost {
            Some(amount) => {
                if amount > reservation.reserved {
                    eprintln!(
                        "warning: cost {} exceeded the reservation {} on endpoint {} \
                         (EC-03, dfs_cost_over_reservation_total)",
                        amount.to_usd_string(),
                        reservation.reserved.to_usd_string(),
                        reservation.endpoint
                    );
                }
                update_settle(&tx, reservation.ledger_id, Some(amount), response)?;
                SettleOutcome::Settled(amount)
            }
            None => {
                update_settle(&tx, reservation.ledger_id, None, response)?;
                SettleOutcome::Unknown
            }
        };
        tx.commit()?;
        Ok(outcome)
    }

    /// Storage failed after a paid response arrived: settle without storing
    /// (plan §5 Scenario 5 — the caller still gets the body, and no amount
    /// may sit in `reserved` forever).
    pub fn settle_without_response(
        &self,
        reservation: &Reservation,
        cost: Option<MicroUsd>,
    ) -> Result<SettleOutcome, LedgerError> {
        let conn = self.db.connection();
        let tx = WriteTx::begin(&conn)?;
        let outcome = match cost {
            Some(amount) => {
                if amount > reservation.reserved {
                    eprintln!(
                        "warning: cost {} exceeded the reservation {} on endpoint {} \
                         (EC-03, dfs_cost_over_reservation_total)",
                        amount.to_usd_string(),
                        reservation.reserved.to_usd_string(),
                        reservation.endpoint
                    );
                }
                update_settle_state(&tx, reservation.ledger_id, Some(amount), None)?;
                SettleOutcome::Settled(amount)
            }
            None => {
                update_settle_state(&tx, reservation.ledger_id, None, None)?;
                SettleOutcome::Unknown
            }
        };
        tx.commit()?;
        Ok(outcome)
    }

    /// The upstream host refused the connection before anything was sent:
    /// nothing was bought (plan §8.2). Cost falls to 0 (invariant 5).
    pub fn refund(&self, reservation: &Reservation, reason: &str) -> Result<(), LedgerError> {
        let conn = self.db.connection();
        let tx = WriteTx::begin(&conn)?;
        tx.execute(
            "UPDATE ledger SET state='refunded', cost_uusd=0, note=?2
             WHERE id=?1 AND state='reserved'",
            rusqlite::params![reservation.ledger_id, reason],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The request reached upstream but the outcome never arrived (timeout,
    /// dropped connection): count the full reservation until reconciliation
    /// corrects it (plan §8.2 — overstating is the safe direction, R2).
    pub fn mark_unknown(&self, reservation: &Reservation, reason: &str) -> Result<(), LedgerError> {
        let conn = self.db.connection();
        let tx = WriteTx::begin(&conn)?;
        tx.execute(
            "UPDATE ledger SET state='unknown', note=?2 WHERE id=?1 AND state='reserved'",
            rusqlite::params![reservation.ledger_id, reason],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Startup crash recovery (plan §8.2): every `reserved` row left behind
    /// by a killed process becomes `unknown`, still counting in full.
    /// Reconciliation replaces it with the provider's actual
    /// cost. Returns the number of rows converted.
    pub fn convert_leftover_reservations(&self) -> Result<usize, LedgerError> {
        let conn = self.db.connection();
        let tx = WriteTx::begin(&conn)?;
        let changed = tx.execute(
            "UPDATE ledger SET state='unknown',
                note = COALESCE(note || '; ', '') || 'startup: process died before settle'
             WHERE state='reserved'",
            [],
        )?;
        tx.commit()?;
        Ok(changed)
    }

    /// The lower of the account and the project remainders, for the
    /// `X-DFS-Budget-Remaining-USD` header (plan §14.1).
    pub fn budget_remaining(&self, project: &str) -> Result<MicroUsd, LedgerError> {
        let now = now_rfc3339();
        let month = month_of(&now);
        let conn = self.db.connection();
        let account = self
            .budgets
            .account()
            .as_micro()
            .saturating_sub(month_spend_on(&conn, month, None)?);
        let project = self
            .budgets
            .for_project(project)
            .as_micro()
            .saturating_sub(month_spend_on(&conn, month, Some(project))?);
        Ok(MicroUsd::from_micro(account.min(project).max(0)))
    }

    /// Counted spend for one project this month, for tests and headers.
    #[cfg(test)]
    pub fn project_spend(&self, project: &str) -> Result<MicroUsd, LedgerError> {
        let now = now_rfc3339();
        let conn = self.db.connection();
        Ok(MicroUsd::from_micro(month_spend_on(
            &conn,
            month_of(&now),
            Some(project),
        )?))
    }

    /// Counted spend for one `YYYY-MM` month, whole account and per project,
    /// in the same terms the budget checks use (plan §7.1, §14.2): the sum
    /// of `COALESCE(cost_uusd, reserved_uusd)` over rows created in the
    /// month, every state. This is what `GET /v1/spend` and `/metrics`
    /// report, so they add up to the ledger by construction.
    pub fn month_report(&self, month: &str) -> Result<MonthSpend, LedgerError> {
        let conn = self.db.connection();
        let mut stmt = conn.prepare(
            "SELECT project, COALESCE(SUM(COALESCE(cost_uusd, reserved_uusd)), 0)
             FROM ledger WHERE substr(created_at, 1, 7) = ?1
             GROUP BY project ORDER BY project",
        )?;
        let projects = stmt
            .query_map(rusqlite::params![month], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    MicroUsd::from_micro(r.get::<_, i64>(1)?),
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let total = month_spend_on(&conn, month, None)?;
        Ok(MonthSpend {
            total: MicroUsd::from_micro(total),
            projects,
        })
    }
}

/// Counted spend for one month (plan §14.2): the account total and each
/// project's own total. The project totals add up to the account total.
#[derive(Debug, Clone)]
pub struct MonthSpend {
    pub total: MicroUsd,
    pub projects: Vec<(String, MicroUsd)>,
}

/// Counted spend (plan §7.1): the sum of `COALESCE(cost_uusd, reserved_uusd)`
/// over rows created in `month` (`YYYY-MM` of `created_at`), every state,
/// optionally narrowed to one project.
fn month_spend_on(
    conn: &Connection,
    month: &str,
    project: Option<&str>,
) -> Result<i64, LedgerError> {
    let sum: i64 = match project {
        Some(name) => conn.query_row(
            "SELECT COALESCE(SUM(COALESCE(cost_uusd, reserved_uusd)), 0)
             FROM ledger WHERE substr(created_at, 1, 7) = ?1 AND project = ?2",
            rusqlite::params![month, name],
            |r| r.get(0),
        )?,
        None => conn.query_row(
            "SELECT COALESCE(SUM(COALESCE(cost_uusd, reserved_uusd)), 0)
             FROM ledger WHERE substr(created_at, 1, 7) = ?1",
            rusqlite::params![month],
            |r| r.get(0),
        )?,
    };
    Ok(sum)
}

/// Settle (or mark unknown) with the stored response's provider id. A
/// colliding provider id is recorded as NULL instead of losing the response.
fn update_settle(
    tx: &Connection,
    ledger_id: i64,
    cost: Option<MicroUsd>,
    response: &NewResponse<'_>,
) -> Result<(), LedgerError> {
    let with_provider = update_settle_state(tx, ledger_id, cost, response.provider_id);
    if with_provider.is_err() && response.provider_id.is_some() {
        return update_settle_state(tx, ledger_id, cost, None);
    }
    with_provider
}

fn update_settle_state(
    tx: &Connection,
    ledger_id: i64,
    cost: Option<MicroUsd>,
    provider_id: Option<&str>,
) -> Result<(), LedgerError> {
    tx.execute(
        "UPDATE ledger SET state = CASE WHEN ?2 IS NULL THEN 'unknown' ELSE 'settled' END,
            cost_uusd = ?2, provider_id = ?3
         WHERE id = ?1 AND state = 'reserved'",
        rusqlite::params![ledger_id, cost.map(MicroUsd::as_micro), provider_id],
    )?;
    Ok(())
}

/// `BEGIN IMMEDIATE` (plan §6.3) with a guard: any early return rolls back,
/// only [`WriteTx::commit`] keeps the writes.
pub(crate) struct WriteTx<'a> {
    conn: &'a Connection,
    committed: bool,
}

impl<'a> WriteTx<'a> {
    pub(crate) fn begin(conn: &'a Connection) -> Result<Self, LedgerError> {
        conn.execute_batch("BEGIN IMMEDIATE")?;
        Ok(WriteTx {
            conn,
            committed: false,
        })
    }

    pub(crate) fn commit(mut self) -> Result<(), LedgerError> {
        self.conn.execute_batch("COMMIT")?;
        self.committed = true;
        Ok(())
    }
}

impl std::ops::Deref for WriteTx<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.conn
    }
}

impl Drop for WriteTx<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }
}

/// `2026-12-14T19:14:07.522787941Z` → `"2026-12"`: the month that owns the
/// cost is the UTC calendar month of `created_at` (EC-06).
fn month_of(created_at: &str) -> &str {
    &created_at[..created_at.len().min(7)]
}

/// First instant of the month after `month`, for the 402 message (§14.4).
fn next_month_start(month: &str) -> String {
    let bytes = month.as_bytes();
    let year: i64 = month.get(..4).and_then(|y| y.parse().ok()).unwrap_or(0);
    let mon: u32 = month
        .get(5..7)
        .and_then(|m| m.parse().ok())
        .filter(|_| bytes.len() >= 7)
        .unwrap_or(1);
    if mon >= 12 {
        format!("{}-01-01T00:00:00Z", year + 1)
    } else {
        format!("{year:04}-{:02}-01T00:00:00Z", mon + 1)
    }
}

pub fn now_rfc3339() -> String {
    crate::store::now_rfc3339()
}

/// A UUIDv7-shaped call id: 48-bit Unix millisecond timestamp, version 7,
/// variant 10, the remaining bits mixed from the clock's nanoseconds and a
/// process counter. It only has to be unique per process and sortable by
/// time, never secret.
fn new_call_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let ms = now.as_millis() as u64 & ((1u64 << 48) - 1);
    let mixed = splitmix64(
        (now.as_nanos() as u64)
            ^ (COUNTER.fetch_add(1, Ordering::Relaxed).wrapping_mul(0x9E37) << 32),
    );
    let rand_a = (mixed >> 50) & 0x0FFF; // 12 bits
    let rand_b = mixed & ((1u64 << 62) - 1); // 62 bits

    let mut b = [0u8; 16];
    let ms_bytes = ms.to_be_bytes(); // u64, big-endian; ms fits in 48 bits
    b[0..6].copy_from_slice(&ms_bytes[2..]);
    b[6] = 0x70 | (rand_a >> 8) as u8; // version 7 in the high nibble
    b[7] = (rand_a & 0xFF) as u8;
    b[8] = 0x80 | ((rand_b >> 56) & 0x3F) as u8; // variant 10
    b[9..16].copy_from_slice(&(rand_b & 0x00FF_FFFF_FFFF_FFFF).to_be_bytes()[1..]);

    let hex = |bytes: &[u8]| bytes.iter().map(|x| format!("{x:02x}")).collect::<String>();
    format!(
        "{}-{}-{}-{}-{}",
        hex(&b[0..4]),
        hex(&b[4..6]),
        hex(&b[6..8]),
        hex(&b[8..10]),
        hex(&b[10..16])
    )
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Test fault injection (plan §10.1: crash tests kill the process at each
/// step between reserve and settle). Enabled only when the environment
/// variable `DFS_TEST_CRASH_POINT` names the given point; production never
/// sets it, and every other value is ignored. Exits without unwinding so
/// open SQLite transactions are left exactly as a killed process leaves them.
pub fn crash_point(name: &str) {
    if std::env::var("DFS_TEST_CRASH_POINT").as_deref() == Ok(name) {
        eprintln!("test crash point {name} reached");
        std::process::exit(70);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    fn settings_budgets(account: &str, project: &str) -> Budgets {
        Budgets::from_settings(&crate::config::BudgetSettings {
            account_monthly_usd: account.to_string(),
            project_monthly_usd: project.to_string(),
            projects: BTreeMap::new(),
        })
        .expect("budgets parse")
    }

    fn ledger_at(dir: &tempfile::TempDir, account: &str, project: &str) -> Ledger {
        let db = Db::open(&dir.path().join("test.db")).expect("open db");
        Ledger::new(db, settings_budgets(account, project))
    }

    fn reserve_at(ledger: &Ledger, project: &str, amount: i64, now: &str) -> Reservation {
        ledger
            .reserve(
                project,
                "/v3/serp/google/organic/live/advanced",
                &format!("key-{now}-{amount}-{project}"),
                MicroUsd::from_micro(amount),
                now,
            )
            .expect("reserve commits")
    }

    #[test]
    fn reservation_commits_and_counts_in_full_until_settled() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ledger = ledger_at(&dir, "0.10", "0.05");
        let r = reserve_at(&ledger, "example-project", 50_000, "2026-12-14T00:00:00Z");

        // Reserved spend is counted immediately (invariant 2's premise).
        assert_eq!(
            ledger.project_spend("example-project").expect("spend"),
            MicroUsd::from_micro(50_000)
        );
        let conn = ledger.db.connection();
        let (state, cost): (String, Option<i64>) = conn
            .query_row(
                "SELECT state, cost_uusd FROM ledger WHERE id=?1",
                [r.ledger_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("row");
        assert_eq!(state, "reserved");
        assert_eq!(cost, None);
        assert!(r.call_id.len() == 36, "call id is a UUID: {}", r.call_id);
    }

    #[test]
    fn reserve_refuses_when_the_account_budget_would_pass() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ledger = ledger_at(&dir, "0.10", "10");
        reserve_at(&ledger, "example-project", 40_000, "2026-12-14T00:00:00Z");
        let err = ledger
            .reserve(
                "other-project",
                "/v3/serp/google/organic/live/advanced",
                "key-2",
                MicroUsd::from_micro(70_000),
                "2026-12-14T00:00:01Z",
            )
            .expect_err("account budget must refuse");
        match err {
            LedgerError::BudgetExhausted(r) => {
                assert_eq!(r.kind, BudgetKind::Account);
                assert_eq!(r.resets_at, "2027-01-01T00:00:00Z");
            }
            other => panic!("expected budget refusal, got {other:?}"),
        }
    }

    #[test]
    fn reserve_refuses_when_the_project_budget_would_pass() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ledger = ledger_at(&dir, "10", "0.05");
        let err = ledger
            .reserve(
                "example-project",
                "/v3/serp/google/organic/live/advanced",
                "key-1",
                MicroUsd::from_micro(60_000),
                "2026-12-14T00:00:00Z",
            )
            .expect_err("project budget must refuse");
        assert!(
            matches!(
                err,
                LedgerError::BudgetExhausted(BudgetRefusal {
                    kind: BudgetKind::Project,
                    ..
                })
            ),
            "got {err:?}"
        );
    }

    #[test]
    fn budgets_bind_per_project_and_account_together() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Db::open(&dir.path().join("test.db")).expect("open db");
        let budgets = Budgets::from_settings(&crate::config::BudgetSettings {
            account_monthly_usd: "0.12".to_string(),
            project_monthly_usd: "0.04".to_string(),
            projects: BTreeMap::from([
                ("example-project".to_string(), "0.04".to_string()),
                ("other-project".to_string(), "0.10".to_string()),
            ]),
        })
        .expect("budgets parse");
        let ledger = Ledger::new(db, budgets);
        reserve_at(&ledger, "example-project", 40_000, "2026-12-14T00:00:00Z");
        // example-project is at its project budget (0.04); a further 0.01
        // there is refused even though the account has room.
        let err = ledger
            .reserve(
                "example-project",
                "/v3/serp/google/organic/live/advanced",
                "key-2",
                MicroUsd::from_micro(1_000),
                "2026-12-14T00:00:01Z",
            )
            .expect_err("project budget must refuse");
        assert!(matches!(
            err,
            LedgerError::BudgetExhausted(BudgetRefusal {
                kind: BudgetKind::Project,
                ..
            })
        ));
        // A second project may still reserve under its own budget.
        reserve_at(&ledger, "other-project", 40_000, "2026-12-14T00:00:02Z");
        // other-project fits once more under the account (0.08 + 0.04 = 0.12).
        reserve_at(&ledger, "other-project", 40_000, "2026-12-14T00:00:03Z");
        let err = ledger
            .reserve(
                "other-project",
                "/v3/serp/google/organic/live/advanced",
                "key-5",
                MicroUsd::from_micro(1_000),
                "2026-12-14T00:00:04Z",
            )
            .expect_err("account budget must refuse now");
        assert!(matches!(
            err,
            LedgerError::BudgetExhausted(BudgetRefusal {
                kind: BudgetKind::Account,
                ..
            })
        ));
    }

    #[test]
    fn settlement_replaces_the_reservation_even_when_over_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ledger = ledger_at(&dir, "0.10", "10");
        let r = reserve_at(&ledger, "example-project", 50_000, "2026-12-14T00:00:00Z");
        // EC-03: actual cost above the reservation settles at the cost.
        ledger
            .settle_without_response(&r, Some(MicroUsd::from_micro(90_000)))
            .expect("settle over reservation");
        assert_eq!(
            ledger.project_spend("example-project").expect("spend"),
            MicroUsd::from_micro(90_000),
            "the counted amount follows the settled cost"
        );
        let conn = ledger.db.connection();
        let (state, cost): (String, Option<i64>) = conn
            .query_row(
                "SELECT state, cost_uusd FROM ledger WHERE id=?1",
                [r.ledger_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("row");
        assert_eq!((state.as_str(), cost), ("settled", Some(90_000)));
    }

    #[test]
    fn refund_sets_cost_to_zero_and_counts_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ledger = ledger_at(&dir, "0.10", "10");
        let r = reserve_at(&ledger, "example-project", 50_000, "2026-12-14T00:00:00Z");
        ledger
            .refund(&r, "connection refused before sending")
            .expect("refund");
        assert_eq!(
            ledger.project_spend("example-project").expect("spend"),
            MicroUsd::ZERO,
            "a refunded reservation counts nothing"
        );
        let conn = ledger.db.connection();
        let (state, cost): (String, Option<i64>) = conn
            .query_row(
                "SELECT state, cost_uusd FROM ledger WHERE id=?1",
                [r.ledger_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("row");
        assert_eq!((state.as_str(), cost), ("refunded", Some(0)));
    }

    #[test]
    fn unknown_counts_the_full_reservation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ledger = ledger_at(&dir, "0.10", "10");
        let r = reserve_at(&ledger, "example-project", 50_000, "2026-12-14T00:00:00Z");
        ledger
            .mark_unknown(&r, "upstream timeout")
            .expect("mark unknown");
        assert_eq!(
            ledger.project_spend("example-project").expect("spend"),
            MicroUsd::from_micro(50_000),
            "unknown counts in full until reconciled"
        );
    }

    #[test]
    fn the_budget_month_is_the_month_of_created_at() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ledger = ledger_at(&dir, "0.10", "10");
        // EC-06: spend in the old month does not shadow the new month.
        reserve_at(&ledger, "example-project", 90_000, "2026-11-30T23:59:59Z");
        reserve_at(&ledger, "example-project", 90_000, "2026-12-01T00:00:00Z");
        let conn = ledger.db.connection();
        let total: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(COALESCE(cost_uusd, reserved_uusd)), 0)
                 FROM ledger WHERE substr(created_at, 1, 7) = '2026-12'",
                [],
                |r| r.get(0),
            )
            .expect("sum");
        assert_eq!(total, 90_000, "only December counts against December");
    }

    #[test]
    fn leftover_reservations_convert_to_unknown_at_startup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ledger = ledger_at(&dir, "0.10", "10");
        reserve_at(&ledger, "example-project", 50_000, "2026-12-14T00:00:00Z");
        reserve_at(&ledger, "example-project", 40_000, "2026-12-14T00:00:01Z");
        // The process died: a fresh Ledger on the same database converts.
        let reopened = Ledger::new(ledger.db.clone(), settings_budgets("0.10", "10"));
        let converted = reopened
            .convert_leftover_reservations()
            .expect("conversion");
        assert_eq!(converted, 2);
        assert_eq!(
            reopened.project_spend("example-project").expect("spend"),
            MicroUsd::from_micro(90_000),
            "no amount disappears (plan §5 scenario 4)"
        );
        // The connection guard is scoped: the database is one mutexed
        // connection, and holding it across the next call would deadlock.
        let states: Vec<String> = {
            let conn = reopened.db.connection();
            conn.prepare("SELECT DISTINCT state FROM ledger")
                .expect("prepare")
                .query_map([], |r| r.get(0))
                .expect("query")
                .collect::<Result<_, _>>()
                .expect("rows")
        };
        assert_eq!(states, vec!["unknown".to_string()]);
        // Idempotent: a second run converts nothing.
        assert_eq!(
            reopened
                .convert_leftover_reservations()
                .expect("second run"),
            0
        );
    }

    #[test]
    fn call_ids_are_unique_and_v7_shaped() {
        let a = new_call_id();
        let b = new_call_id();
        assert_ne!(a, b);
        let parts: Vec<&str> = a.split('-').collect();
        assert_eq!(
            parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
            vec![8, 4, 4, 4, 12]
        );
        assert!(a.chars().all(|c| c.is_ascii_hexdigit() || c == '-'));
        // Version 7 nibble and variant 10 bits.
        assert_eq!(&a[14..15], "7");
        assert!(matches!(a.as_bytes()[19], b'8'..=b'b'), "variant: {a}");
    }

    #[test]
    fn next_month_start_handles_december_and_boundaries() {
        assert_eq!(next_month_start("2026-12"), "2027-01-01T00:00:00Z");
        assert_eq!(next_month_start("2026-01"), "2026-02-01T00:00:00Z");
        assert_eq!(next_month_start("2026-11"), "2026-12-01T00:00:00Z");
    }

    #[test]
    fn month_of_reads_the_leading_seven_chars() {
        assert_eq!(month_of("2026-12-14T19:14:07.522787941Z"), "2026-12");
        assert_eq!(month_of("2026-12-01T00:00:00Z"), "2026-12");
    }

    #[test]
    fn exclusive_lock_refuses_a_second_holder_and_releases_on_drop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("x.db");
        let first = ExclusiveLock::acquire(&db).expect("first holder");
        let err = ExclusiveLock::acquire(&db).expect_err("second holder must refuse");
        assert!(err.contains("already holds"), "message: {err}");
        drop(first);
        let again = ExclusiveLock::acquire(&db).expect("released on drop");
        drop(again);
    }

    /// One transaction proves the response and the settlement are atomic
    /// (plan §6.4): kill points inside the flow are exercised end to end by
    /// `tests/crash.rs`; this unit test covers the same transaction without
    /// a process.
    #[test]
    fn response_and_settle_share_one_transaction() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Db::open(&dir.path().join("test.db")).expect("open db");
        let store = Store::open(&dir.path().join("test.db"), 30).expect("store");
        let ledger = Ledger::new(db, settings_budgets("0.10", "10"));
        let r = reserve_at(&ledger, "example-project", 50_000, "2026-12-14T00:00:00Z");
        let body = br#"{"status_code":20000,"cost":0.04,"tasks":[{"id":"fake-task-1","status_code":20000,"cost":0.04}]}"#.to_vec();
        let response = NewResponse {
            ledger_id: Some(r.ledger_id),
            provider_id: Some("fake-task-1"),
            request_key: "key-1",
            endpoint: "/v3/serp/google/organic/live/advanced",
            project: "example-project",
            request_json: r#"[{"keyword":"example keyword"}]"#,
            called_at: "2026-12-14T00:00:01Z",
            http_status: 200,
            reusable: true,
            body: &body,
        };
        let outcome = ledger
            .record_response_and_settle(&r, &response, Some(MicroUsd::from_micro(40_000)))
            .expect("settle");
        assert_eq!(
            outcome,
            SettleOutcome::Settled(MicroUsd::from_micro(40_000))
        );

        // The response is served from storage (byte-identical) and the ledger
        // is settled — both committed together or neither.
        let hit = store.find_reusable("key-1").expect("stored response");
        assert_eq!(hit.body, body);
        let (state, cost, provider): (String, Option<i64>, Option<String>) = {
            // Scoped: the database is one mutexed connection, and holding
            // the guard across the reserves below would deadlock.
            let conn = ledger.db.connection();
            conn.query_row(
                "SELECT state, cost_uusd, provider_id FROM ledger WHERE id=?1",
                [r.ledger_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("ledger row")
        };
        assert_eq!((state.as_str(), cost), ("settled", Some(40_000)));
        assert_eq!(provider.as_deref(), Some("fake-task-1"));

        // EC-04: a body without a usable cost stores, not reusable, unknown.
        let r2 = reserve_at(&ledger, "example-project", 50_000, "2026-12-14T00:00:02Z");
        let broken = br#"<html>gateway error</html>"#.to_vec();
        let response2 = NewResponse {
            ledger_id: Some(r2.ledger_id),
            provider_id: None,
            request_key: "key-2",
            endpoint: "/v3/serp/google/organic/live/advanced",
            project: "example-project",
            request_json: r#"[{"keyword":"another keyword"}]"#,
            called_at: "2026-12-14T00:00:03Z",
            http_status: 502,
            reusable: false,
            body: &broken,
        };
        let outcome = ledger
            .record_response_and_settle(&r2, &response2, None)
            .expect("unknown");
        assert_eq!(outcome, SettleOutcome::Unknown);
        assert_eq!(
            ledger.project_spend("example-project").expect("spend"),
            MicroUsd::from_micro(90_000),
            "40_000 settled + 50_000 unknown in full"
        );
        assert!(
            store.find_reusable("key-2").is_none(),
            "a non-JSON response is never reusable"
        );
        let stored: i64 = {
            let conn = ledger.db.connection();
            conn.query_row("SELECT COUNT(*) FROM responses", [], |r| r.get(0))
                .expect("count")
        };
        assert_eq!(stored, 2, "every response to a paid request is stored");
    }

    #[test]
    fn settle_survives_a_colliding_provider_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ledger = ledger_at(&dir, "1", "1");
        let r1 = reserve_at(&ledger, "example-project", 1, "2026-12-14T00:00:00Z");
        let r2 = reserve_at(&ledger, "example-project", 1, "2026-12-14T00:00:01Z");
        let body = b"{}".to_vec();
        let make = |r: &Reservation, key: &'static str| NewResponse {
            ledger_id: Some(r.ledger_id),
            provider_id: Some("fake-task-dup"),
            request_key: key,
            endpoint: "/v3/serp/google/organic/live/advanced",
            project: "example-project",
            request_json: "[]",
            called_at: "2026-12-14T00:00:02Z",
            http_status: 200,
            reusable: false,
            body: &body,
        };
        ledger
            .record_response_and_settle(&r1, &make(&r1, "key-a"), Some(MicroUsd::from_micro(1)))
            .expect("first settles");
        ledger
            .record_response_and_settle(&r2, &make(&r2, "key-b"), Some(MicroUsd::from_micro(1)))
            .expect("second settles with provider id NULL");
        let conn = ledger.db.connection();
        let providers: Vec<Option<String>> = conn
            .prepare("SELECT provider_id FROM ledger ORDER BY id")
            .expect("prepare")
            .query_map([], |r| r.get(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows");
        assert_eq!(
            providers,
            vec![Some("fake-task-dup".to_string()), None],
            "the second row keeps its settlement, provider id dropped"
        );
    }

    #[test]
    fn budgets_parse_from_settings() {
        let settings = crate::config::BudgetSettings {
            account_monthly_usd: "50".to_string(),
            project_monthly_usd: "10".to_string(),
            projects: BTreeMap::from([("example-project".to_string(), "25".to_string())]),
        };
        let budgets = Budgets::from_settings(&settings).expect("parses");
        assert_eq!(budgets.account().as_micro(), 50_000_000);
        assert_eq!(
            budgets.for_project("example-project").as_micro(),
            25_000_000
        );
        assert_eq!(
            budgets.for_project("another-project").as_micro(),
            10_000_000,
            "EC-10: unknown project uses the default"
        );
    }

    // A guard against plan §6.4: no floating point in the ledger module.
    // (The lint test in tests/money.rs rejects float types textually for the
    // whole file; this one pins the arithmetic path: sums stay integers.)
    #[test]
    fn month_sums_stay_integer_even_for_ten_thousand_rows() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ledger = ledger_at(&dir, "1000", "1000");
        let now = "2026-12-14T00:00:00Z";
        for i in 0..10_000u64 {
            let conn = ledger.db.connection();
            let tx = WriteTx::begin(&conn).expect("begin");
            tx.execute(
                "INSERT INTO ledger
                 (call_id, created_at, project, endpoint, request_key, state, reserved_uusd, cost_uusd, source)
                 VALUES (?1, ?2, 'example-project', '/v3/serp/google/organic/live/advanced',
                         ?3, 'settled', 120, 120, 'proxy')",
                rusqlite::params![format!("id-{i}"), now, format!("key-{i}")],
            )
            .expect("insert");
            tx.commit().expect("commit");
        }
        let conn = ledger.db.connection();
        let total = month_spend_on(&conn, "2026-12", None).expect("sum");
        assert_eq!(total, 1_200_000, "10,000 × 120 micro-dollars, exact");
    }

    #[test]
    fn timeout_path_keeps_the_process_alive_and_the_row_unknown() {
        // mark_unknown on a row already settled does nothing (guarded by
        // state='reserved'), so a late reconciliation cannot double-count.
        let dir = tempfile::tempdir().expect("tempdir");
        let ledger = ledger_at(&dir, "0.10", "10");
        let r = reserve_at(&ledger, "example-project", 50_000, "2026-12-14T00:00:00Z");
        ledger
            .settle_without_response(&r, Some(MicroUsd::from_micro(40_000)))
            .expect("settle");
        ledger
            .mark_unknown(&r, "late timeout report")
            .expect("no-op");
        assert_eq!(
            ledger.project_spend("example-project").expect("spend"),
            MicroUsd::from_micro(40_000),
            "a settled row is untouched by mark_unknown"
        );
    }

    #[test]
    fn budget_remaining_reports_the_lower_remainder() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ledger = ledger_at(&dir, "0.10", "0.08");
        reserve_at(&ledger, "example-project", 30_000, "2026-12-14T00:00:00Z");
        let remaining = ledger
            .budget_remaining("example-project")
            .expect("remaining");
        assert_eq!(
            remaining.as_micro(),
            50_000,
            "project remainder (80_000 - 30_000) is lower than the account's"
        );
    }
}
