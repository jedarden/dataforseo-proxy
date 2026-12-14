//! Save, find and list responses in SQLite (plan §6.1, §7.1, §7.2).
//!
//! Schema changes are numbered, forward-only migrations in `migrations/`,
//! recorded in `PRAGMA user_version`; this binary refuses a database newer
//! than it knows. Bodies are stored gzip-compressed with the SHA-256 of the
//! original bytes, and served bytes are verified against that hash before a
//! hit is returned.
//!
//! SQLite runs in WAL mode behind a single mutexed connection (plan §6.3).
//! The connection is owned by [`Db`] and shared with [`crate::ledger`], so
//! storing a response and settling its cost can be **one transaction**
//! (plan §6.4): `crate::ledger::Ledger` takes the same lock, inserts the
//! response row and updates the ledger row between one `BEGIN IMMEDIATE`
//! and its `COMMIT`.

use std::{
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use rusqlite::{Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/0001_responses.sql"),
    include_str!("../migrations/0002_ledger.sql"),
    include_str!("../migrations/0003_hits.sql"),
];

#[derive(Debug)]
pub enum StoreError {
    Sqlite(rusqlite::Error),
    Io(std::io::Error),
    TooNew(i64),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Sqlite(e) => write!(f, "sqlite error: {e}"),
            StoreError::Io(e) => write!(f, "compression error: {e}"),
            StoreError::TooNew(v) => write!(
                f,
                "database schema version {v} is newer than this binary knows ({})",
                MIGRATIONS.len()
            ),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError::Sqlite(e)
    }
}

/// Whether storage is (believed to be) unusable (plan §5 Scenario 5, EC-12).
///
/// The flag is set when a response write fails and cleared when a response
/// write or a probe write succeeds — *only* those: a tiny ledger-only update
/// succeeding proves nothing about room for a response body, so while the
/// flag is up the paid path refuses to buy answers it cannot store. Stored
/// answers keep working either way (they are only read).
#[derive(Default)]
pub struct StorageHealth {
    failed: AtomicBool,
    /// Test fault injection (plan §10.1): while set, every storage write
    /// fails as if the disk were full. Never set outside tests.
    injected: AtomicBool,
}

impl std::fmt::Debug for StorageHealth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageHealth")
            .field("failed", &self.failed.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl StorageHealth {
    pub fn is_failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }

    pub fn mark_failed(&self) {
        self.failed.store(true, Ordering::Relaxed);
    }

    pub fn mark_ok(&self) {
        self.failed.store(false, Ordering::Relaxed);
    }

    /// Test fault injection: make every storage write fail as `SQLITE_FULL`
    /// (a full disk) until switched off. Production never calls this.
    pub fn inject_failure(&self, on: bool) {
        self.injected.store(on, Ordering::Relaxed);
    }

    fn fault_injected(&self) -> bool {
        self.injected.load(Ordering::Relaxed)
    }
}

/// The SQLite database: one write connection behind a mutex (plan §6.3).
/// Shared by [`Store`] and [`crate::ledger::Ledger`] so a response insert
/// and its settlement share one transaction.
pub struct Db {
    conn: Mutex<Connection>,
    pub health: Arc<StorageHealth>,
}

impl std::fmt::Debug for Db {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Db").finish_non_exhaustive()
    }
}

impl Db {
    /// Open (creating if needed), apply pragmas and run forward-only
    /// migrations. `foreign_keys` is ON from here on: migration 0001's
    /// `responses.ledger_id` reference points at the ledger table migration
    /// 0002 creates, and both inserts happen in the ledger's transaction.
    pub fn open(path: &Path) -> Result<Arc<Self>, StoreError> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        // SQLite's temp files (sorter spills, materializations) default to a
        // directory on the root filesystem; the container runs with a
        // read-only root (plan §13.1), so temp space is memory.
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        pre_migration_copy(&conn, path)?;
        migrate(&conn)?;
        Ok(Arc::new(Db {
            conn: Mutex::new(conn),
            health: Arc::new(StorageHealth::default()),
        }))
    }

    /// The single write connection. Callers hold the guard for one logical
    /// operation (a statement or a whole transaction) and must not nest.
    pub fn connection(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().expect("database mutex is never poisoned")
    }

    /// The storage health this database's writers update.
    pub fn health(&self) -> &StorageHealth {
        &self.health
    }

    /// Guard for every response write: under test fault injection it fails
    /// with `SQLITE_FULL` — exactly the disk-full error the fault models.
    pub(crate) fn check_write_fault(&self) -> Result<(), rusqlite::Error> {
        if self.health.fault_injected() {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
                Some("injected storage fault: disk full".to_string()),
            ));
        }
        Ok(())
    }

    /// A small real write, as a probe (Scenario 5: paid calls are refused
    /// "until a write succeeds"; there is no shell in production, so the
    /// proxy must prove recovery itself). Writes the current `user_version`
    /// back — a header page write through the same WAL a response body
    /// would take, with no data residue. Marks storage health by outcome.
    pub fn probe_write(&self) -> Result<(), StoreError> {
        let result = (|| -> Result<(), StoreError> {
            self.check_write_fault()?;
            let conn = self.connection();
            let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            conn.pragma_update(None, "user_version", version)?;
            Ok(())
        })();
        match &result {
            Ok(()) => self.health.mark_ok(),
            Err(_) => self.health.mark_failed(),
        }
        result
    }
}

/// The EC-12 startup probe size: a response may be up to 32 MiB, and the
/// measured SERP body is about 12 KiB compressed, so half the maximum is
/// the heuristic for "a response would fit".
pub const STORAGE_PROBE_BYTES: usize = 16 * 1024 * 1024;

/// Write `size_bytes` zeros to a temporary file in `dir` and delete it
/// (EC-12: the startup check for "a response would fit on this volume").
/// The file lands in the same directory (usually the same volume) as the
/// database, so a nearly full disk fails it.
pub fn storage_writable(dir: &Path, size_bytes: usize) -> Result<(), std::io::Error> {
    let probe = dir.join(format!(".dfs-storage-probe-{}", std::process::id()));
    let result = (|| -> Result<(), std::io::Error> {
        use std::io::Write as _;
        let zeros = vec![0u8; 64 * 1024];
        let mut file = std::fs::File::create(&probe)?;
        let mut left = size_bytes;
        while left > 0 {
            let n = left.min(zeros.len());
            file.write_all(&zeros[..n])?;
            left -= n;
        }
        file.sync_all()?;
        Ok(())
    })();
    let _ = std::fs::remove_file(&probe);
    result
}

/// One row of `GET /v1/responses` (plan §14.2): the stored metadata without
/// the body.
#[derive(Debug, Clone)]
pub struct ResponseRow {
    pub id: i64,
    pub ledger_id: Option<i64>,
    pub provider_id: Option<String>,
    pub endpoint: String,
    pub project: String,
    pub called_at: String,
    pub http_status: u16,
    pub reusable: bool,
    pub body_sha256: String,
}

/// `GET /v1/responses/{id}` (plan §14.2): a row plus the original request
/// and the decompressed, hash-verified body.
#[derive(Debug, Clone)]
pub struct ResponseDetail {
    pub row: ResponseRow,
    pub request_json: String,
    pub body: Vec<u8>,
}

/// The stored responses `/v1/responses` lists: filters, page size, and the
/// keyset cursor (`before` is the last id seen; rows with a smaller id come
/// back, newest first).
#[derive(Debug, Clone, Default)]
pub struct ResponseQuery<'a> {
    pub project: Option<&'a str>,
    pub endpoint: Option<&'a str>,
    /// Lower bound on `called_at`, compared to the second: a plain date or
    /// an RFC 3339 timestamp, both fine (fractional seconds are cut).
    pub since: Option<&'a str>,
    pub limit: usize,
    pub before: Option<i64>,
}

/// What `POST /v1/import` did with one saved response (plan §13.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportOutcome {
    /// Stored as a new row; the value is its id.
    Imported(i64),
    /// The same response was already stored (same provider task id, or the
    /// same bytes), so nothing new was written — re-running is safe.
    AlreadyStored,
}

#[derive(Clone)]
pub struct Store {
    db: Arc<Db>,
    reuse_window: Duration,
    db_path: std::path::PathBuf,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store").finish_non_exhaustive()
    }
}

/// A response to store. `body` holds the exact bytes the upstream sent;
/// they are gzipped on the way in and verified against `body_sha256` on the
/// way out.
pub struct NewResponse<'a> {
    pub ledger_id: Option<i64>,
    pub provider_id: Option<&'a str>,
    pub request_key: &'a str,
    pub endpoint: &'a str,
    pub project: &'a str,
    pub request_json: &'a str,
    pub called_at: &'a str,
    pub http_status: u16,
    pub reusable: bool,
    pub body: &'a [u8],
}

/// A stored response, served on a hit.
pub struct StoredResponse {
    pub called_at: String,
    pub body_sha256: String,
    pub body: Vec<u8>,
}

pub fn now_rfc3339() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .expect("RFC 3339 formatting of now cannot fail")
}

pub fn hex_sha256(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

fn gzip_compress(data: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data)?;
    encoder.finish()
}

fn gzip_decompress(data: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut decoder = GzDecoder::new(data);
    let mut out = Vec::new();
    decoder.read_to_end(&mut out)?;
    Ok(out)
}

impl Store {
    pub fn open(path: &Path, reuse_days: u64) -> Result<Self, StoreError> {
        let db = Db::open(path)?;
        Ok(Self {
            db,
            reuse_window: Duration::from_secs(reuse_days.saturating_mul(86_400)),
            db_path: path.to_path_buf(),
        })
    }

    /// The shared database, so the ledger can write its rows and, in one
    /// transaction with them, the response row (plan §6.4).
    pub fn db(&self) -> Arc<Db> {
        Arc::clone(&self.db)
    }

    /// The configured reuse window, when the call does not override it with
    /// `X-DFS-Max-Age` (plan §14.1).
    pub fn default_reuse_window(&self) -> Duration {
        self.reuse_window
    }

    /// Newest reusable response for the key, inside the configured reuse
    /// window (§8.3 invariant 3, EC-07).
    pub fn find_reusable(&self, key: &str) -> Option<StoredResponse> {
        self.find_reusable_in_window(key, self.reuse_window)
    }

    /// Newest reusable response for the key, inside `window` — the per-call
    /// window `X-DFS-Max-Age` narrows or widens (plan §14.1, EC-11). A
    /// future-dated or expired row is not reusable (EC-07: reuse compares
    /// stored UTC times); served bytes are verified against the stored hash.
    pub fn find_reusable_in_window(&self, key: &str, window: Duration) -> Option<StoredResponse> {
        let conn = self.db.connection();
        let row = conn
            .query_row(
                "SELECT called_at, body_sha256, body_gz FROM responses
                 WHERE request_key = ?1 AND reusable = 1
                 ORDER BY called_at DESC LIMIT 1",
                rusqlite::params![key],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Vec<u8>>(2)?,
                    ))
                },
            )
            .ok()?;
        drop(conn);

        let called = OffsetDateTime::parse(&row.0, &Rfc3339).ok()?;
        let now = OffsetDateTime::now_utc();
        if called > now {
            return None; // a response dated in the future is not reusable
        }
        if now - called > window {
            return None;
        }
        let body = match gzip_decompress(&row.2) {
            Ok(b) => b,
            Err(_) => {
                eprintln!(
                    "warning: stored body for key {} does not decompress",
                    &key[..8]
                );
                return None;
            }
        };
        let sha = hex_sha256(&body);
        if sha != row.1 {
            eprintln!(
                "warning: stored body for key {} fails its SHA-256",
                &key[..8]
            );
            return None;
        }
        Some(StoredResponse {
            called_at: row.0,
            body_sha256: sha,
            body,
        })
    }

    /// Insert one response. Sandbox rows (no ledger row) use this path;
    /// paid responses are inserted by [`crate::ledger`] in the same
    /// transaction as their settlement. A duplicate provider id (impossible
    /// in normal flow, guarded anyway) is stored with a NULL id rather than
    /// lost. Storage health follows the outcome: a success is the proof
    /// that clears the Scenario 5 refusal.
    pub fn insert(&self, row: &NewResponse) -> Result<(), StoreError> {
        if let Err(e) = self.db.check_write_fault() {
            self.db.health.mark_failed();
            return Err(e.into());
        }
        let result = (|| -> Result<(), StoreError> {
            let (body_gz, body_sha256) = prepare_body(row.body).map_err(StoreError::Io)?;
            let conn = self.db.connection();
            insert_on(&conn, row, &body_gz, &body_sha256).map_err(StoreError::Sqlite)
        })();
        match &result {
            Ok(()) => self.db.health.mark_ok(),
            Err(_) => self.db.health.mark_failed(),
        }
        result
    }

    /// Whether storage is currently believed unusable (Scenario 5, EC-12):
    /// paid calls are refused until a write succeeds; stored answers are
    /// read-only and keep working.
    pub fn storage_failed(&self) -> bool {
        self.db.health.is_failed()
    }

    /// Mark storage unusable at startup (EC-12: the 16 MiB probe write
    /// failed) — the service starts in stored-answers-only mode.
    pub fn mark_storage_failed(&self) {
        self.db.health.mark_failed();
    }

    /// Test fault injection (plan §10.1): every storage write fails as a
    /// full disk until switched off. Production never calls this.
    pub fn inject_storage_fault(&self, on: bool) {
        self.db.health.inject_failure(on);
    }

    /// `/ready` checks the database is readable (plan §13.3).
    pub fn is_readable(&self) -> bool {
        let conn = self.db.connection();
        conn.query_row("SELECT 1", [], |_| Ok(())).is_ok()
    }

    /// The size of the SQLite file plus its WAL and shared-memory companions,
    /// in bytes — the `dfs_db_bytes` growth signal (plan §7.2: alert at 80%
    /// of the volume). Files that do not exist count as zero, so a freshly
    /// checkpointed database reports only its own size.
    pub fn db_bytes(&self) -> u64 {
        [wal_path(&self.db_path), shm_path(&self.db_path)]
            .iter()
            .chain(std::iter::once(&self.db_path))
            .filter_map(|p| std::fs::metadata(p).ok())
            .map(|m| m.len())
            .sum()
    }

    /// Record one served hit for `/v1/spend` (plan §14.2: hits, money
    /// saved). A failure here must not fail the hit itself — the answer is
    /// already on its way to the caller — so callers log and carry on.
    pub fn record_hit(
        &self,
        project: &str,
        saved_uusd: i64,
        served_at: &str,
    ) -> Result<(), StoreError> {
        let conn = self.db.connection();
        conn.execute(
            "INSERT INTO hits (served_at, project, saved_uusd) VALUES (?1, ?2, ?3)",
            rusqlite::params![served_at, project, saved_uusd],
        )?;
        Ok(())
    }

    /// Hit count and saved micro-dollars for one `YYYY-MM` month, per
    /// project (plan §14.2).
    pub fn month_hits_by_project(
        &self,
        month: &str,
    ) -> Result<Vec<(String, i64, i64)>, StoreError> {
        let conn = self.db.connection();
        let mut stmt = conn.prepare(
            "SELECT project, COUNT(*), COALESCE(SUM(saved_uusd), 0)
             FROM hits WHERE substr(served_at, 1, 7) = ?1
             GROUP BY project ORDER BY project",
        )?;
        let rows = stmt
            .query_map(rusqlite::params![month], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// List stored responses for `/v1/responses` (plan §14.2): newest first,
    /// keyset-paged with `before`, filtered by project, endpoint and the
    /// `since` lower bound (compared to the second, see [`ResponseQuery`]).
    pub fn list_responses(
        &self,
        query: &ResponseQuery<'_>,
    ) -> Result<Vec<ResponseRow>, StoreError> {
        let mut sql = String::from(
            "SELECT id, ledger_id, provider_id, endpoint, project, called_at,
                    http_status, reusable, body_sha256
             FROM responses WHERE 1=1",
        );
        let mut params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if let Some(project) = query.project {
            params.push(Box::new(project.to_string()));
            sql.push_str(&format!(" AND project = ?{}", params.len()));
        }
        if let Some(endpoint) = query.endpoint {
            params.push(Box::new(endpoint.to_string()));
            sql.push_str(&format!(" AND endpoint = ?{}", params.len()));
        }
        if let Some(since) = query.since {
            // Compare only to the second: `called_at` carries fractional
            // seconds of varying length, so raw text order is unreliable.
            params.push(Box::new(&since[..since.len().min(19)]));
            sql.push_str(&format!(
                " AND substr(called_at, 1, 19) >= substr(?{}, 1, 19)",
                params.len()
            ));
        }
        if let Some(before) = query.before {
            params.push(Box::new(before));
            sql.push_str(&format!(" AND id < ?{}", params.len()));
        }
        sql.push_str(" ORDER BY id DESC LIMIT ?");
        params.push(Box::new(query.limit as i64));

        let conn = self.db.connection();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(
                rusqlite::params_from_iter(params.iter().map(|p| p.as_ref())),
                |r| {
                    Ok(ResponseRow {
                        id: r.get(0)?,
                        ledger_id: r.get(1)?,
                        provider_id: r.get(2)?,
                        endpoint: r.get(3)?,
                        project: r.get(4)?,
                        called_at: r.get(5)?,
                        http_status: r.get::<_, i64>(6)? as u16,
                        reusable: r.get::<_, i64>(7)? != 0,
                        body_sha256: r.get(8)?,
                    })
                },
            )?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// One stored response with its original request and decompressed,
    /// hash-verified body, for `/v1/responses/{id}` (plan §14.2). A body
    /// that no longer decompresses or fails its hash is reported as missing,
    /// like [`Store::find_reusable_in_window`] does — the caller gets 404
    /// rather than corrupted bytes.
    pub fn get_response(&self, id: i64) -> Result<Option<ResponseDetail>, StoreError> {
        let fetched = {
            let conn = self.db.connection();
            conn.query_row(
                "SELECT ledger_id, provider_id, endpoint, project, request_json,
                        called_at, http_status, reusable, body_gz, body_sha256
                 FROM responses WHERE id = ?1",
                rusqlite::params![id],
                |r| {
                    Ok((
                        r.get::<_, Option<i64>>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, i64>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, Vec<u8>>(8)?,
                        r.get::<_, String>(9)?,
                    ))
                },
            )
            .optional()?
        };
        let Some((
            ledger_id,
            provider_id,
            endpoint,
            project,
            request_json,
            called_at,
            http_status,
            reusable,
            body_gz,
            body_sha256,
        )) = fetched
        else {
            return Ok(None);
        };
        let body = match gzip_decompress(&body_gz) {
            Ok(b) => b,
            Err(_) => {
                eprintln!("warning: stored body {id} does not decompress");
                return Ok(None);
            }
        };
        if hex_sha256(&body) != body_sha256 {
            eprintln!("warning: stored body {id} fails its SHA-256");
            return Ok(None);
        }
        Ok(Some(ResponseDetail {
            row: ResponseRow {
                id,
                ledger_id,
                provider_id,
                endpoint,
                project,
                called_at,
                http_status: http_status as u16,
                reusable: reusable != 0,
                body_sha256,
            },
            request_json,
            body,
        }))
    }

    /// Store one imported saved response (plan §13.2). Idempotent: a row
    /// with the same provider task id, or the same body bytes, makes the
    /// import a no-op (`AlreadyStored`), and so does a concurrent insert of
    /// the same provider id — the provider task id is unique (plan §13.2).
    /// Imported rows carry no ledger row (plan §7.1); their original cost
    /// arrives through reconciliation (§6.2).
    pub fn import_response(&self, row: &NewResponse<'_>) -> Result<ImportOutcome, StoreError> {
        let (body_gz, body_sha256) = prepare_body(row.body).map_err(StoreError::Io)?;
        let conn = self.db.connection();
        let exists = |sql: &str, value: &str| -> Result<bool, StoreError> {
            Ok(conn
                .query_row(sql, rusqlite::params![value], |_| Ok(()))
                .optional()?
                .is_some())
        };
        if let Some(provider_id) = row.provider_id
            && exists(
                "SELECT 1 FROM responses WHERE provider_id = ?1",
                provider_id,
            )?
        {
            return Ok(ImportOutcome::AlreadyStored);
        }
        if exists(
            "SELECT 1 FROM responses WHERE body_sha256 = ?1",
            &body_sha256,
        )? {
            return Ok(ImportOutcome::AlreadyStored);
        }
        let inserted = conn.execute(
            "INSERT INTO responses
             (ledger_id, provider_id, request_key, endpoint, project, request_json,
              called_at, http_status, reusable, body_gz, body_sha256)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            rusqlite::params![
                row.ledger_id,
                row.provider_id,
                row.request_key,
                row.endpoint,
                row.project,
                row.request_json,
                row.called_at,
                i64::from(row.http_status),
                i64::from(row.reusable),
                body_gz,
                body_sha256,
            ],
        );
        match inserted {
            Ok(_) => Ok(ImportOutcome::Imported(conn.last_insert_rowid())),
            Err(e) => {
                let unique_conflict = matches!(
                    &e,
                    rusqlite::Error::SqliteFailure(inner, _)
                        if inner.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
                );
                if unique_conflict {
                    Ok(ImportOutcome::AlreadyStored)
                } else {
                    Err(e.into())
                }
            }
        }
    }
}

/// `<database>-wal` and `<database>-shm`, the WAL companions [`Store::db_bytes`]
/// counts.
fn wal_path(path: &Path) -> std::path::PathBuf {
    append_suffix(path, "-wal")
}

fn shm_path(path: &Path) -> std::path::PathBuf {
    append_suffix(path, "-shm")
}

fn append_suffix(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    std::path::PathBuf::from(os)
}

/// Compress a response body for storage and hash the original bytes.
/// `(gzip bytes, sha-256 hex)`. Used by [`Store::insert`] and by
/// [`crate::ledger`] inside its store-and-settle transaction.
pub(crate) fn prepare_body(body: &[u8]) -> std::io::Result<(Vec<u8>, String)> {
    let gz = gzip_compress(body)?;
    Ok((gz, hex_sha256(body)))
}

/// Insert one response row on an open connection (transaction-neutral: the
/// caller decides the transaction). A duplicate provider id is stored with a
/// NULL id rather than lost.
pub(crate) fn insert_on(
    conn: &Connection,
    row: &NewResponse,
    body_gz: &[u8],
    body_sha256: &str,
) -> Result<(), rusqlite::Error> {
    let write = |provider_id: Option<&str>| -> Result<usize, rusqlite::Error> {
        conn.execute(
            "INSERT INTO responses
             (ledger_id, provider_id, request_key, endpoint, project, request_json,
              called_at, http_status, reusable, body_gz, body_sha256)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            rusqlite::params![
                row.ledger_id,
                provider_id,
                row.request_key,
                row.endpoint,
                row.project,
                row.request_json,
                row.called_at,
                i64::from(row.http_status),
                i64::from(row.reusable),
                body_gz,
                body_sha256,
            ],
        )
    };
    match write(row.provider_id) {
        Ok(_) => Ok(()),
        Err(e) => {
            let unique_conflict = matches!(
                &e,
                rusqlite::Error::SqliteFailure(inner, _)
                    if inner.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
            );
            if unique_conflict && row.provider_id.is_some() {
                write(None).map(|_| ())
            } else {
                Err(e)
            }
        }
    }
}

/// Rollback support (plan §8.4): before any migration runs, write
/// `pre-migration-<version>.db` next to the database — a consistent copy of
/// the database at the version it is migrating *from*, so the previous
/// binary can still open it. Only the two newest copies are kept.
fn pre_migration_copy(conn: &Connection, db_path: &Path) -> Result<(), StoreError> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version as usize >= MIGRATIONS.len() {
        return Ok(()); // nothing will migrate
    }
    let dir = db_path.parent().unwrap_or_else(|| Path::new("."));
    let dest_path = dir.join(format!("pre-migration-{version}.db"));
    let mut dest = Connection::open(&dest_path)?;
    let backup = rusqlite::backup::Backup::new(conn, &mut dest)?;
    backup.run_to_completion(64, Duration::from_millis(2), None)?;
    drop(backup);
    drop(dest);
    keep_two_newest_pre_migration_copies(dir);
    Ok(())
}

/// Best-effort housekeeping: keep the two newest `pre-migration-<n>.db`
/// files (plan §8.4). A copy that cannot be removed is left in place.
fn keep_two_newest_pre_migration_copies(dir: &Path) {
    let mut copies: Vec<(i64, std::path::PathBuf)> = match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let version = name
                    .strip_prefix("pre-migration-")?
                    .strip_suffix(".db")?
                    .parse::<i64>()
                    .ok()?;
                Some((version, entry.path()))
            })
            .collect(),
        Err(_) => return,
    };
    copies.sort_by_key(|(version, _)| std::cmp::Reverse(*version));
    for (_, path) in copies.into_iter().skip(2) {
        if let Err(e) = std::fs::remove_file(&path) {
            eprintln!("warning: cannot remove old {}: {e}", path.display());
        }
    }
}

fn migrate(conn: &Connection) -> Result<(), StoreError> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version as usize > MIGRATIONS.len() {
        return Err(StoreError::TooNew(version));
    }
    for (index, sql) in MIGRATIONS.iter().enumerate() {
        let target = (index + 1) as i64;
        if version >= target {
            continue;
        }
        conn.execute_batch(&format!(
            "BEGIN;\n{sql}\nPRAGMA user_version={target};\nCOMMIT;"
        ))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn temp_db(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir();
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("clock is after epoch")
            .as_nanos();
        dir.join(format!(
            "dfs-proxy-test-{tag}-{}-{nanos}.db",
            std::process::id()
        ))
    }

    fn sample<'a>(key: &'a str, called_at: &'a str, body: &'a [u8]) -> NewResponse<'a> {
        NewResponse {
            ledger_id: None, // sandbox rows carry no ledger row (EC-14)
            provider_id: Some("sandbox-task-1"),
            request_key: key,
            endpoint: "/v3/serp/google/organic/live/advanced",
            project: "example-project",
            request_json: r#"{"tasks":[{"keyword":"example keyword"}]}"#,
            called_at,
            http_status: 200,
            reusable: true,
            body,
        }
    }

    #[test]
    fn roundtrip_stores_and_replays() {
        let path = temp_db("roundtrip");
        let store = Store::open(&path, 30).expect("open");
        let body = br#"{"status_code":20000,"tasks":[]}"#.to_vec();
        store
            .insert(&sample("key-a", &now_rfc3339(), &body))
            .expect("insert");

        let hit = store.find_reusable("key-a").expect("hit");
        assert_eq!(hit.body, body);
        assert_eq!(hit.body_sha256, hex_sha256(&body));

        assert!(
            store.find_reusable("key-b").is_none(),
            "different key misses"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn newest_row_wins() {
        let path = temp_db("newest");
        let store = Store::open(&path, 30).expect("open");
        let first = br#"{"v":1}"#.to_vec();
        let second = br#"{"v":2}"#.to_vec();
        store
            .insert(&sample("key", "2026-12-01T00:00:00Z", &first))
            .expect("insert 1");
        store
            .insert(&NewResponse {
                provider_id: Some("sandbox-task-2"),
                ..sample("key", "2026-12-14T00:00:00Z", &second)
            })
            .expect("insert 2");
        let hit = store.find_reusable("key").expect("hit");
        assert_eq!(hit.body, second);
        assert_eq!(hit.called_at, "2026-12-14T00:00:00Z");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn expired_rows_are_not_reusable() {
        let path = temp_db("expired");
        let store = Store::open(&path, 30).expect("open");
        let body = br#"{"v":1}"#.to_vec();
        store
            .insert(&sample("key", "2026-01-01T00:00:00Z", &body))
            .expect("insert old row");
        assert!(
            store.find_reusable("key").is_none(),
            "older than 30 days misses"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn future_dated_rows_are_not_reusable() {
        let path = temp_db("future");
        let store = Store::open(&path, 30).expect("open");
        let body = br#"{"v":1}"#.to_vec();
        store
            .insert(&sample("key", "2099-01-01T00:00:00Z", &body))
            .expect("insert future row");
        assert!(
            store.find_reusable("key").is_none(),
            "EC-07: future row misses"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn non_reusable_rows_are_never_served() {
        let path = temp_db("nonreusable");
        let store = Store::open(&path, 30).expect("open");
        let body = br#"{"status_code":40501}"#.to_vec();
        let called_at = now_rfc3339();
        let mut row = sample("key", &called_at, &body);
        row.reusable = false;
        store.insert(&row).expect("insert");
        assert!(store.find_reusable("key").is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn refuses_a_newer_schema() {
        let path = temp_db("toonew");
        {
            let conn = Connection::open(&path).expect("open raw");
            conn.execute_batch("PRAGMA user_version=99;")
                .expect("set version");
        }
        let err = Store::open(&path, 30).expect_err("must refuse");
        assert!(matches!(err, StoreError::TooNew(99)));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn duplicate_provider_id_is_stored_with_null() {
        let path = temp_db("dupe");
        let store = Store::open(&path, 30).expect("open");
        let body = br#"{"v":1}"#.to_vec();
        let called_at = now_rfc3339();
        store
            .insert(&sample("key-1", &called_at, &body))
            .expect("insert 1");
        let mut second = sample("key-2", &called_at, &body);
        second.provider_id = Some("sandbox-task-1"); // collides with the first row
        store
            .insert(&second)
            .expect("second insert must not lose the response");
        assert!(store.find_reusable("key-2").is_some());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn reuse_window_is_days() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(&dir.path().join("w.db"), 5).expect("open");
        assert_eq!(store.reuse_window, Duration::from_secs(5 * 86_400));
    }

    #[test]
    fn per_call_window_narrows_and_widens() {
        let path = temp_db("window");
        let store = Store::open(&path, 30).expect("open");
        let body = br#"{"v":1}"#.to_vec();
        store
            .insert(&sample("key", "2026-11-20T00:00:00Z", &body))
            .expect("insert");
        // About 24 days old at the time of writing: inside 30 days, outside
        // one day, inside 40. (The tests only ever compare UTC stored times,
        // EC-07.)
        let one_day = Duration::from_secs(86_400);
        let forty_days = Duration::from_secs(40 * 86_400);
        assert!(
            store.find_reusable_in_window("key", one_day).is_none(),
            "narrowed window misses an older row"
        );
        assert!(
            store.find_reusable_in_window("key", forty_days).is_some(),
            "widened window hits"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn injected_fault_fails_writes_and_marks_health() {
        let path = temp_db("fault");
        let store = Store::open(&path, 30).expect("open");
        let body = br#"{"v":1}"#.to_vec();
        store.inject_storage_fault(true);
        let error = store
            .insert(&sample("key", &now_rfc3339(), &body))
            .expect_err("faulted write must fail");
        let text = error.to_string();
        assert!(text.contains("disk full"), "models a full disk: {text}");
        assert!(store.storage_failed(), "health marked failed");

        store.inject_storage_fault(false);
        store
            .insert(&sample("key", &now_rfc3339(), &body))
            .expect("a successful write");
        assert!(
            !store.storage_failed(),
            "a successful write clears the flag"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn probe_write_marks_health_by_outcome() {
        let path = temp_db("probe");
        let store = Store::open(&path, 30).expect("open");
        store.mark_storage_failed();
        store
            .db
            .probe_write()
            .expect("a small write succeeds on a writable volume");
        assert!(
            !store.storage_failed(),
            "a succeeded probe write clears the flag"
        );
        store.inject_storage_fault(true);
        store
            .db
            .probe_write()
            .expect_err("the probe fails under the fault too");
        assert!(store.storage_failed());
        store.inject_storage_fault(false);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn storage_probe_write_checks_the_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        storage_writable(dir.path(), 1024).expect("a writable directory accepts a small probe");
        storage_writable(dir.path(), STORAGE_PROBE_BYTES)
            .expect("a writable directory accepts the 16 MiB probe");
        storage_writable(&dir.path().join("missing"), 1024)
            .expect_err("a missing directory fails the probe");
    }

    #[test]
    fn import_is_idempotent_by_provider_id_and_by_body() {
        let path = temp_db("import");
        let store = Store::open(&path, 30).expect("open");
        let body =
            br#"{"status_code":20000,"tasks":[{"id":"fake-task-1","status_code":20000}]}"#.to_vec();
        let called_at = now_rfc3339();
        let mut row = NewResponse {
            ledger_id: None,
            provider_id: Some("fake-task-1"),
            request_key: "key-live",
            endpoint: "/v3/serp/google/organic/live/advanced",
            project: "example-project",
            request_json: r#"{"tasks":[{"keyword":"example keyword"}]}"#,
            called_at: &called_at,
            http_status: 200,
            reusable: true,
            body: &body,
        };

        // First import stores a row and reports its id.
        let imported = store.import_response(&row).expect("import");
        assert!(matches!(imported, ImportOutcome::Imported(_)));

        // The same provider id, even in a differently keyed row, is a no-op.
        row.request_key = "key-other";
        assert_eq!(
            store.import_response(&row).expect("re-import"),
            ImportOutcome::AlreadyStored,
            "plan §13.2: the provider task id is unique"
        );

        // The same bytes without any provider id dedupe on the body hash.
        row.provider_id = None;
        row.request_key = "key-live";
        assert_eq!(
            store.import_response(&row).expect("hash dedupe"),
            ImportOutcome::AlreadyStored
        );
        assert_eq!(count_rows_of(&path, "responses"), 1, "still one row");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn listed_responses_are_newest_first_and_paged_by_before() {
        let path = temp_db("list");
        let store = Store::open(&path, 30).expect("open");
        let body = br#"{"v":1}"#.to_vec();
        for (key, at) in [
            ("k-1", "2026-12-01T00:00:00Z"),
            ("k-2", "2026-12-02T00:00:00Z"),
            ("k-3", "2026-12-03T00:00:00Z"),
        ] {
            store.insert(&sample(key, at, &body)).expect("insert");
        }

        let all = store
            .list_responses(&ResponseQuery {
                limit: 10,
                ..ResponseQuery::default()
            })
            .expect("list");
        let ids: Vec<i64> = all.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![3, 2, 1], "newest first");

        let page = store
            .list_responses(&ResponseQuery {
                limit: 1,
                before: Some(3),
                ..ResponseQuery::default()
            })
            .expect("page");
        assert_eq!(page.iter().map(|r| r.id).collect::<Vec<_>>(), vec![2]);

        let filtered = store
            .list_responses(&ResponseQuery {
                project: Some("no-such-project"),
                limit: 10,
                ..ResponseQuery::default()
            })
            .expect("filter");
        assert!(filtered.is_empty());

        let since = store
            .list_responses(&ResponseQuery {
                since: Some("2026-12-02"),
                limit: 10,
                ..ResponseQuery::default()
            })
            .expect("since");
        assert_eq!(since.iter().map(|r| r.id).collect::<Vec<_>>(), vec![3, 2]);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_fetched_response_carries_its_request_and_verified_body() {
        let path = temp_db("detail");
        let store = Store::open(&path, 30).expect("open");
        let body = br#"{"v":"detail"}"#.to_vec();
        store
            .insert(&sample("k", &now_rfc3339(), &body))
            .expect("insert");

        let id = store
            .list_responses(&ResponseQuery {
                limit: 1,
                ..ResponseQuery::default()
            })
            .expect("list")[0]
            .id;
        let detail = store.get_response(id).expect("read").expect("exists");
        assert_eq!(detail.body, body);
        assert_eq!(detail.request_json, sample("k", "", &body).request_json);
        assert_eq!(detail.row.body_sha256, hex_sha256(&body));

        assert!(store.get_response(99_999).expect("read").is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn recorded_hits_sum_by_month_and_project() {
        let path = temp_db("hits");
        let store = Store::open(&path, 30).expect("open");
        store
            .record_hit("demo", 40_000, "2026-12-01T00:00:00Z")
            .expect("hit 1");
        store
            .record_hit("demo", 10_000, "2026-12-05T00:00:00Z")
            .expect("hit 2");
        store
            .record_hit("other-demo", 5_000, "2026-12-05T00:00:00Z")
            .expect("hit 3");
        store
            .record_hit("demo", 1_000, "2026-11-30T23:59:59Z")
            .expect("last month");

        let rows = store.month_hits_by_project("2026-12").expect("month hits");
        assert_eq!(
            rows,
            vec![
                ("demo".to_string(), 2, 50_000),
                ("other-demo".to_string(), 1, 5_000),
            ]
        );
        let empty = store.month_hits_by_project("2025-01").expect("empty month");
        assert!(empty.is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn db_bytes_counts_the_database_and_its_wal() {
        let path = temp_db("bytes");
        let store = Store::open(&path, 30).expect("open");
        let body = br#"{"v":1}"#.to_vec();
        store
            .insert(&sample("k", &now_rfc3339(), &body))
            .expect("insert");
        let bytes = store.db_bytes();
        let main = std::fs::metadata(&path).expect("db file").len();
        assert!(
            bytes >= main,
            "db_bytes {bytes} covers the main file {main}"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// Row count in a store file, for assertions on what import wrote.
    fn count_rows_of(path: &Path, table: &str) -> usize {
        let conn = Connection::open(path).expect("open store database");
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| {
            r.get::<_, i64>(0)
        })
        .expect("count") as usize
    }
}
