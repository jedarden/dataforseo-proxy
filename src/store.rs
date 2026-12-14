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
    sync::{Arc, Mutex, MutexGuard},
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

/// The SQLite database: one write connection behind a mutex (plan §6.3).
/// Shared by [`Store`] and [`crate::ledger::Ledger`] so a response insert
/// and its settlement share one transaction.
pub struct Db {
    conn: Mutex<Connection>,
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
        migrate(&conn)?;
        Ok(Arc::new(Db {
            conn: Mutex::new(conn),
        }))
    }

    /// The single write connection. Callers hold the guard for one logical
    /// operation (a statement or a whole transaction) and must not nest.
    pub fn connection(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().expect("database mutex is never poisoned")
    }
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

    /// Newest reusable response for the key, inside the reuse window (§8.3
    /// invariant 3, EC-07). A future-dated or expired row is not reusable;
    /// served bytes are verified against the stored hash.
    pub fn find_reusable(&self, key: &str) -> Option<StoredResponse> {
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
        if now - called > self.reuse_window {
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
    /// lost.
    pub fn insert(&self, row: &NewResponse) -> Result<(), StoreError> {
        let (body_gz, body_sha256) = prepare_body(row.body).map_err(StoreError::Io)?;
        let conn = self.db.connection();
        insert_on(&conn, row, &body_gz, &body_sha256).map_err(StoreError::Sqlite)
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
}
