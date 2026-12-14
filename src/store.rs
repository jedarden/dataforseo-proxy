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
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/0001_responses.sql"),
    include_str!("../migrations/0002_ledger.sql"),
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

#[derive(Clone)]
pub struct Store {
    db: Arc<Db>,
    reuse_window: Duration,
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
}
