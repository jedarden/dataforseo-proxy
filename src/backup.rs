//! Snapshot, upload, prune, verify and restore (plan §6.1, §8.1 EC-13, §8.2,
//! §8.4, §13.3).
//!
//! One cycle — 5 minutes after start and then every 6 hours (plan §13.3):
//! an SQLite **online backup** into a scratch file (the live database keeps
//! serving; the copy is the committed state at that moment), an
//! `integrity_check` on the copy, gzip, and an upload to the configured
//! S3-compatible bucket. After the upload the snapshot is **downloaded
//! again**, opened, checked, and its row counts compared with the live
//! database; only then is `dfs_backup_verified_timestamp` set. Snapshots are
//! pruned to the 28 newest six-hourly ones and the 12 newest monthly ones
//! (the first snapshot of each UTC month); **the newest snapshot is never
//! removed**.
//!
//! Startup restore (EC-13): a missing database is restored from the newest
//! snapshot; an empty bucket starts empty; an unreachable bucket is a fatal
//! startup error, because starting empty would forget this month's spend. A
//! corrupt database (failed `PRAGMA quick_check`, plan §8.2) is renamed
//! `corrupt-<time>.db` and then follows the same restore path.
//! `dataforseo-proxy restore --to PATH` does it by hand and refuses to
//! overwrite an existing file.
//!
//! Bucket credentials come from `DFS_S3_ACCESS_KEY_FILE` and
//! `DFS_S3_SECRET_KEY_FILE` — file *names* in the environment, never values
//! (plan §11); they are read into wiped memory only. The client speaks the
//! path-style S3 REST API and signs requests with AWS Signature Version 4
//! (HMAC-SHA256 built on the `sha2` crate, no other dependency), so any
//! S3-compatible bucket works. Tests run against an in-memory store and a
//! local fake.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use time::{OffsetDateTime, PrimitiveDateTime, macros::format_description};
use zeroize::Zeroize;

use crate::{store::Db, upstream::Secret};

/// The first cycle runs this long after start (plan §13.3).
pub const FIRST_BACKUP_DELAY: Duration = Duration::from_secs(5 * 60);
/// One cycle per six hours (plan §13.3).
pub const BACKUP_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
/// Six-hourly snapshots kept (plan §13.3).
pub const KEEP_SIX_HOURLY: usize = 28;
/// Monthly snapshots kept (plan §13.3).
pub const KEEP_MONTHLY: usize = 12;

/// Timestamp shape used in snapshot keys and corrupt-file names:
/// `YYYYMMDDTHHMMSSZ` — sorts lexicographically by time.
const STAMP: &[time::format_description::FormatItem<'static>] =
    format_description!("[year][month][day]T[hour][minute][second]Z");
/// The same shape without the zone, for *parsing*: an `OffsetDateTime`
/// cannot be parsed without an offset component, so snapshot stamps are
/// parsed as a plain datetime and assumed UTC.
const STAMP_BODY: &[time::format_description::FormatItem<'static>] =
    format_description!("[year][month][day]T[hour][minute][second]");
const SNAPSHOT_STEM: &str = "snapshot-";
const SNAPSHOT_SUFFIX: &str = ".db.gz";

#[derive(Debug)]
pub enum BackupError {
    Io(std::io::Error),
    Sqlite(rusqlite::Error),
    /// An object-store operation failed (upload, download, list, delete).
    Object(String),
    /// The bucket cannot be reached at all (connect failure or timeout).
    Unreachable(String),
    /// A snapshot does not survive its check (integrity, gzip, row counts).
    Integrity(String),
    /// The bucket holds no snapshot to restore.
    NoSnapshot,
    /// Restore was asked to write over an existing file.
    Overwrite(PathBuf),
    /// A background worker stopped unexpectedly.
    Internal(String),
}

impl fmt::Display for BackupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BackupError::Io(e) => write!(f, "backup I/O error: {e}"),
            BackupError::Sqlite(e) => write!(f, "backup sqlite error: {e}"),
            BackupError::Object(m) => write!(f, "object storage error: {m}"),
            BackupError::Unreachable(m) => write!(f, "bucket unreachable: {m}"),
            BackupError::Integrity(m) => write!(f, "snapshot failed verification: {m}"),
            BackupError::NoSnapshot => write!(f, "the bucket holds no snapshot"),
            BackupError::Overwrite(p) => {
                write!(f, "refusing to overwrite the existing file {}", p.display())
            }
            BackupError::Internal(m) => write!(f, "backup worker error: {m}"),
        }
    }
}

impl std::error::Error for BackupError {}

impl From<std::io::Error> for BackupError {
    fn from(e: std::io::Error) -> Self {
        BackupError::Io(e)
    }
}

impl From<rusqlite::Error> for BackupError {
    fn from(e: rusqlite::Error) -> Self {
        BackupError::Sqlite(e)
    }
}

fn now_stamp() -> String {
    OffsetDateTime::now_utc()
        .format(&STAMP)
        .expect("compact timestamp formatting cannot fail")
}

/// The object key for a snapshot taken now: `snapshot-<stamp>.db.gz` under
/// whatever prefix the store applies.
fn snapshot_key() -> String {
    format!("{SNAPSHOT_STEM}{}{SNAPSHOT_SUFFIX}", now_stamp())
}

/// Parse a snapshot key into its timestamp. Keys with any prefix work; keys
/// that are not ours (or not parseable) return `None` and are never pruned.
fn parse_snapshot_key(key: &str) -> Option<OffsetDateTime> {
    let pos = key.rfind(SNAPSHOT_STEM)?;
    let rest = &key[pos + SNAPSHOT_STEM.len()..];
    let stem = rest.strip_suffix(SNAPSHOT_SUFFIX)?;
    if stem.len() != 16 || !stem.ends_with('Z') {
        return None;
    }
    PrimitiveDateTime::parse(&stem[..15], &STAMP_BODY)
        .ok()
        .map(|dt| dt.assume_utc())
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// HMAC-SHA256, built directly on `sha2` (RFC 2104).
fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut padded = [0u8; BLOCK];
    if key.len() > BLOCK {
        let mut hasher = Sha256::new();
        hasher.update(key);
        padded[..32].copy_from_slice(&hasher.finalize());
    } else {
        padded[..key.len()].copy_from_slice(key);
    }
    let inner_input: Vec<u8> = padded.iter().map(|b| b ^ 0x36).collect();
    let mut inner = Sha256::new();
    inner.update(&inner_input);
    inner.update(data);
    let inner = inner.finalize();
    let outer_input: Vec<u8> = padded.iter().map(|b| b ^ 0x5c).collect();
    let mut outer = Sha256::new();
    outer.update(&outer_input);
    outer.update(inner);
    outer.finalize().into()
}

/// An object store for snapshots: the S3-compatible bucket in production, a
/// local fake or in-memory map in tests (plan §13.3, §10.1).
pub trait ObjectStore: Send + Sync + 'static {
    /// Every object key we can see. Snapshots we cannot parse are ignored by
    /// callers, never deleted.
    fn list<'a>(&'a self) -> StoreFuture<'a, Result<Vec<String>, BackupError>>;
    /// One object's bytes.
    fn get<'a>(&'a self, key: &'a str) -> StoreFuture<'a, Result<Vec<u8>, BackupError>>;
    /// Store an object.
    fn put<'a>(&'a self, key: &'a str, body: &'a [u8]) -> StoreFuture<'a, Result<(), BackupError>>;
    /// Delete one object (pruning only; never the newest).
    fn delete<'a>(&'a self, key: &'a str) -> StoreFuture<'a, Result<(), BackupError>>;
}

/// Boxed future: keeps the trait object-safe (`dyn ObjectStore`) and the
/// futures `Send` across threads.
pub type StoreFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// In-memory object store for tests (plan §10.1: "a local S3-compatible or
/// in-memory store").
#[derive(Default)]
pub struct MemoryObjectStore {
    objects: Mutex<BTreeMap<String, Vec<u8>>>,
}

impl MemoryObjectStore {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Put without the trait, so tests can seed or corrupt objects.
    pub fn insert_raw(&self, key: &str, body: Vec<u8>) {
        self.objects
            .lock()
            .expect("memory store mutex is never poisoned")
            .insert(key.to_string(), body);
    }
}

impl ObjectStore for MemoryObjectStore {
    fn list<'a>(&'a self) -> StoreFuture<'a, Result<Vec<String>, BackupError>> {
        Box::pin(async move {
            Ok(self
                .objects
                .lock()
                .expect("memory store mutex is never poisoned")
                .keys()
                .cloned()
                .collect())
        })
    }

    fn get<'a>(&'a self, key: &'a str) -> StoreFuture<'a, Result<Vec<u8>, BackupError>> {
        Box::pin(async move {
            self.objects
                .lock()
                .expect("memory store mutex is never poisoned")
                .get(key)
                .cloned()
                .ok_or_else(|| BackupError::Object(format!("no object {key:?}")))
        })
    }

    fn put<'a>(&'a self, key: &'a str, body: &'a [u8]) -> StoreFuture<'a, Result<(), BackupError>> {
        Box::pin(async move {
            self.objects
                .lock()
                .expect("memory store mutex is never poisoned")
                .insert(key.to_string(), body.to_vec());
            Ok(())
        })
    }

    fn delete<'a>(&'a self, key: &'a str) -> StoreFuture<'a, Result<(), BackupError>> {
        Box::pin(async move {
            self.objects
                .lock()
                .expect("memory store mutex is never poisoned")
                .remove(key);
            Ok(())
        })
    }
}

/// Percent-encoding for URI path and query parts. Unreserved characters and
/// (for paths) `/` survive; everything else is escaped.
fn uri_encode(text: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        let keep = byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'.' | b'_' | b'~')
            || (keep_slash && byte == b'/');
        if keep {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The two bucket signing values, read from the files named by
/// `DFS_S3_ACCESS_KEY_FILE` and `DFS_S3_SECRET_KEY_FILE` (plan §13.3). They
/// land in wiped memory and never in a log, an error message or an argument
/// list.
#[derive(Debug)]
pub struct S3Credentials {
    access_id: Secret,
    signing_value: Secret,
}

impl S3Credentials {
    /// Read the two signing files named by the environment (plan §13.3).
    pub fn from_env_files() -> Result<Self, BackupError> {
        let id_path = std::env::var("DFS_S3_ACCESS_KEY_FILE")
            .map_err(|_| BackupError::Object("DFS_S3_ACCESS_KEY_FILE is not set".to_string()))?;
        let value_path = std::env::var("DFS_S3_SECRET_KEY_FILE")
            .map_err(|_| BackupError::Object("DFS_S3_SECRET_KEY_FILE is not set".to_string()))?;
        Self::from_files(Path::new(&id_path), Path::new(&value_path))
    }

    /// Read the two signing files by explicit path. `from_env_files`
    /// delegates here; tests name temporary files directly.
    pub fn from_files(id_path: &Path, value_path: &Path) -> Result<Self, BackupError> {
        Ok(Self {
            access_id: Secret::new(read_key_file(
                id_path.to_string_lossy().as_ref(),
                "DFS_S3_ACCESS_KEY_FILE",
            )?),
            signing_value: Secret::new(read_key_file(
                value_path.to_string_lossy().as_ref(),
                "DFS_S3_SECRET_KEY_FILE",
            )?),
        })
    }
}

/// Read one signing file. The value is trimmed of trailing newlines and
/// never logged; only the environment variable that named the file is.
fn read_key_file(path: &str, env_name: &str) -> Result<String, BackupError> {
    let bytes = std::fs::read(path)
        .map_err(|e| BackupError::Object(format!("{env_name}: cannot read its file: {e}")))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| BackupError::Object(format!("{env_name}: its file is not UTF-8")))?
        .trim_end_matches(['\n', '\r'])
        .to_string();
    if text.is_empty() {
        return Err(BackupError::Object(format!(
            "{env_name}: its file is empty"
        )));
    }
    Ok(text)
}

/// The path-style S3-compatible client (plan §13.3). Works against any
/// S3-compatible bucket — AWS S3, MinIO, or a local fake.
pub struct S3ObjectStore {
    client: reqwest::Client,
    endpoint: String,
    host: String,
    bucket: String,
    region: String,
    prefix: String,
    signing: S3Credentials,
}

impl std::fmt::Debug for S3ObjectStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3ObjectStore")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("prefix", &self.prefix)
            .finish_non_exhaustive()
    }
}

impl S3ObjectStore {
    /// `endpoint_url` is `scheme://host[:port]` (path-style addressing);
    /// `prefix` ends up in front of every key.
    pub fn new(
        endpoint_url: &str,
        bucket: &str,
        region: &str,
        prefix: &str,
        signing: S3Credentials,
    ) -> Result<Self, BackupError> {
        let authority = endpoint_url
            .split("://")
            .nth(1)
            .and_then(|rest| rest.split('/').next())
            .ok_or_else(|| {
                BackupError::Object("backup.endpoint_url is not scheme://host".to_string())
            })?;
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|e| BackupError::Object(format!("cannot build HTTP client: {e}")))?;
        Ok(Self {
            client,
            endpoint: endpoint_url.trim_end_matches('/').to_string(),
            host: authority.to_string(),
            bucket: bucket.to_string(),
            region: region.to_string(),
            prefix: prefix.trim_start_matches('/').to_string(),
            signing,
        })
    }

    /// The encoded URI path for one object key.
    fn object_path(&self, key: &str) -> String {
        format!(
            "/{}/{}",
            uri_encode(&self.bucket, false),
            uri_encode(&format!("{}{key}", self.prefix), true)
        )
    }

    /// Send one signed request and reject non-success statuses.
    async fn signed_request(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &str,
        body: Vec<u8>,
        what: &str,
    ) -> Result<reqwest::Response, BackupError> {
        let url = if query.is_empty() {
            format!("{}{}", self.endpoint, path)
        } else {
            format!("{}{}?{}", self.endpoint, path, query)
        };
        let payload_hash = hex_sha256(&body);
        let amz_date = now_stamp();
        let authorization = sigv4_authorization(
            &SigV4Request {
                method: method.as_str(),
                canonical_uri: path,
                canonical_query: query,
                host: &self.host,
                payload_sha256_hex: &payload_hash,
                amz_date: &amz_date,
            },
            &self.region,
            self.signing.access_id.expose(),
            self.signing.signing_value.expose(),
        );
        let response = self
            .client
            .request(method, &url)
            .header("x-amz-date", &amz_date)
            .header("x-amz-content-sha256", &payload_hash)
            .header(reqwest::header::AUTHORIZATION, authorization)
            .body(body)
            .send()
            .await
            .map_err(|e| {
                if e.is_connect() || e.is_timeout() {
                    BackupError::Unreachable(format!("{what}: {e}"))
                } else {
                    BackupError::Object(format!("{what}: {e}"))
                }
            })?;
        if !response.status().is_success() {
            let status = response.status();
            let detail = response
                .text()
                .await
                .unwrap_or_default()
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(200)
                .collect::<String>();
            return Err(BackupError::Object(format!(
                "{what} failed with HTTP {status}: {detail}"
            )));
        }
        Ok(response)
    }
}

fn hex_sha256(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex(&hasher.finalize())
}

impl ObjectStore for S3ObjectStore {
    fn list<'a>(&'a self) -> StoreFuture<'a, Result<Vec<String>, BackupError>> {
        Box::pin(async move {
            let query = format!(
                "list-type=2&max-keys=1000&prefix={}",
                uri_encode(&self.prefix, false)
            );
            let path = format!("/{}", uri_encode(&self.bucket, false));
            let response = self
                .signed_request(
                    reqwest::Method::GET,
                    &path,
                    &query,
                    Vec::new(),
                    "list snapshots",
                )
                .await?;
            let xml = response
                .text()
                .await
                .map_err(|e| BackupError::Object(format!("list snapshots: {e}")))?;
            // S3 lists full object keys; the ObjectStore contract is
            // prefix-relative, so the configured prefix is stripped here.
            // Objects outside the prefix are not our snapshots and are
            // skipped.
            Ok(extract_xml_keys(&xml)
                .into_iter()
                .filter_map(|key| key.strip_prefix(&self.prefix).map(str::to_string))
                .collect())
        })
    }

    fn get<'a>(&'a self, key: &'a str) -> StoreFuture<'a, Result<Vec<u8>, BackupError>> {
        Box::pin(async move {
            let path = self.object_path(key);
            let response = self
                .signed_request(
                    reqwest::Method::GET,
                    &path,
                    "",
                    Vec::new(),
                    "download snapshot",
                )
                .await?;
            response
                .bytes()
                .await
                .map(|b| b.to_vec())
                .map_err(|e| BackupError::Object(format!("download snapshot: {e}")))
        })
    }

    fn put<'a>(&'a self, key: &'a str, body: &'a [u8]) -> StoreFuture<'a, Result<(), BackupError>> {
        Box::pin(async move {
            let path = self.object_path(key);
            self.signed_request(
                reqwest::Method::PUT,
                &path,
                "",
                body.to_vec(),
                "upload snapshot",
            )
            .await?;
            Ok(())
        })
    }

    fn delete<'a>(&'a self, key: &'a str) -> StoreFuture<'a, Result<(), BackupError>> {
        Box::pin(async move {
            let path = self.object_path(key);
            self.signed_request(
                reqwest::Method::DELETE,
                &path,
                "",
                Vec::new(),
                "delete snapshot",
            )
            .await?;
            Ok(())
        })
    }
}

/// The `<Key>` values of a ListObjectsV2 reply. The reply is machine-written
/// XML from the bucket; keys are plain strings, so a direct scan is enough
/// (and avoids an XML dependency). A truncated listing only ever hides the
/// *oldest* keys — pruning still deletes only keys it has actually seen, so
/// that is safe.
fn extract_xml_keys(xml: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<Key>") {
        let after = &rest[start + "<Key>".len()..];
        let Some(end) = after.find("</Key>") else {
            break;
        };
        keys.push(after[..end].to_string());
        rest = &after[end + "</Key>".len()..];
    }
    keys
}

/// The canonical inputs of one SigV4 request (plan §13.3).
struct SigV4Request<'a> {
    method: &'a str,
    canonical_uri: &'a str,
    canonical_query: &'a str,
    host: &'a str,
    payload_sha256_hex: &'a str,
    amz_date: &'a str,
}

/// AWS Signature Version 4 for one request (plan §13.3). Returns the
/// `Authorization` header value.
fn sigv4_authorization(
    request: &SigV4Request<'_>,
    region: &str,
    access_id: &str,
    signing_value: &str,
) -> String {
    let SigV4Request {
        method,
        canonical_uri,
        canonical_query,
        host,
        payload_sha256_hex,
        amz_date,
    } = request;
    let day = &amz_date[..8];
    let signed_headers = "host;x-amz-content-sha256;x-amz-date";
    let canonical_headers =
        format!("host:{host}\nx-amz-content-sha256:{payload_sha256_hex}\nx-amz-date:{amz_date}\n");
    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_sha256_hex}"
    );
    let scope = format!("{day}/{region}/s3/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex_sha256(canonical_request.as_bytes())
    );
    let mut key_material = format!("AWS4{signing_value}").into_bytes();
    let date_key = hmac_sha256(&key_material, day.as_bytes());
    key_material.zeroize();
    let region_key = hmac_sha256(&date_key, region.as_bytes());
    let service_key = hmac_sha256(&region_key, b"s3");
    let signing_key = hmac_sha256(&service_key, b"aws4_request");
    let signature = hmac_sha256(&signing_key, string_to_sign.as_bytes());
    format!(
        "AWS4-HMAC-SHA256 Credential={access_id}/{scope}, SignedHeaders={signed_headers}, Signature={}",
        hex(&signature)
    )
}

/// Row counts used to compare a downloaded snapshot with the live database
/// (plan §13.3: "opens it, and compares its row counts").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowCounts {
    pub responses: i64,
    pub ledger: i64,
}

fn read_row_counts(conn: &Connection) -> Result<RowCounts, BackupError> {
    let responses = conn.query_row("SELECT COUNT(*) FROM responses", [], |r| r.get(0))?;
    let ledger = conn.query_row("SELECT COUNT(*) FROM ledger", [], |r| r.get(0))?;
    Ok(RowCounts { responses, ledger })
}

async fn count_rows(db: &Arc<Db>) -> Result<RowCounts, BackupError> {
    let db = Arc::clone(db);
    tokio::task::spawn_blocking(move || {
        let conn = db.connection();
        read_row_counts(&conn)
    })
    .await
    .map_err(|e| BackupError::Internal(format!("row-count worker stopped: {e}")))?
}

/// Run the SQLite online backup into `dest` and integrity-check the copy
/// (plan §13.3). The live connection's mutex is held for the duration, so
/// the copy is of one committed state.
async fn create_snapshot(db: &Arc<Db>, dest: &Path) -> Result<(), BackupError> {
    let db = Arc::clone(db);
    let dest = dest.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<(), BackupError> {
        let live = db.connection();
        let mut copy = Connection::open(&dest)?;
        let backup = rusqlite::backup::Backup::new(&live, &mut copy)?;
        backup.run_to_completion(64, Duration::from_millis(2), None)?;
        drop(backup);
        let verdict: String = copy.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        if verdict != "ok" {
            return Err(BackupError::Integrity(format!(
                "the snapshot copy fails integrity_check: {verdict:?}"
            )));
        }
        Ok(())
    })
    .await
    .map_err(|e| BackupError::Internal(format!("snapshot worker stopped: {e}")))?
}

async fn gzip_file(path: &Path) -> Result<Vec<u8>, BackupError> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<Vec<u8>, BackupError> {
        let raw = std::fs::read(&path)?;
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&raw)?;
        Ok(encoder.finish()?)
    })
    .await
    .map_err(|e| BackupError::Internal(format!("gzip worker stopped: {e}")))?
}

/// Decompress snapshot bytes; any gzip failure (including a truncated
/// stream) is a verification failure.
fn gunzip_snapshot(bytes: &[u8]) -> Result<Vec<u8>, BackupError> {
    let mut decoder = GzDecoder::new(bytes);
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .map_err(|e| BackupError::Integrity(format!("snapshot gzip is not intact: {e}")))?;
    Ok(out)
}

/// `PRAGMA quick_check` on a database file. Anything other than a clean
/// "ok" — including a file that is not a database at all — is corrupt
/// (plan §8.2).
async fn quick_check_ok(path: &Path) -> Result<bool, BackupError> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || match Connection::open(&path) {
        Err(_) => false,
        Ok(conn) => matches!(
            conn.query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0)),
            Ok(text) if text == "ok"
        ),
    })
    .await
    .map_err(|e| BackupError::Internal(format!("quick-check worker stopped: {e}")))
}

/// Rename a corrupt database (and its WAL/SHM side files) to
/// `corrupt-<stamp>.db` next to it (plan §8.2), keeping the evidence for a
/// human.
fn rename_corrupt(db_path: &Path, stamp: &str) -> Result<(), BackupError> {
    let parent = db_path.parent().unwrap_or_else(|| Path::new("."));
    for suffix in ["", "-wal", "-shm"] {
        let source = PathBuf::from(format!("{}{suffix}", db_path.display()));
        if source.exists() {
            std::fs::rename(&source, parent.join(format!("corrupt-{stamp}.db{suffix}")))?;
        }
    }
    Ok(())
}

/// Open a snapshot file, check it and read its row counts. The file is
/// deleted on failure, so a bad restore never leaves a plausible-looking
/// database behind.
async fn open_and_check(
    path: &Path,
    expected: Option<RowCounts>,
) -> Result<RowCounts, BackupError> {
    let scratch = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let conn = Connection::open(&scratch)?;
        let verdict: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        if verdict != "ok" {
            return Err(BackupError::Integrity(format!(
                "the snapshot fails integrity_check: {verdict:?}"
            )));
        }
        let counts = read_row_counts(&conn)?;
        if let Some(expected) = expected
            && counts != expected
        {
            return Err(BackupError::Integrity(format!(
                "snapshot row counts {counts:?} do not match the live database {expected:?}"
            )));
        }
        Ok(counts)
    })
    .await
    .map_err(|e| BackupError::Internal(format!("verify worker stopped: {e}")))?
    .inspect_err(|_| {
        let _ = std::fs::remove_file(path);
    })
}

/// The newest snapshot's key, or `None` when the bucket holds none.
async fn newest_snapshot_key(store: &Arc<dyn ObjectStore>) -> Result<Option<String>, BackupError> {
    let keys = store.list().await?;
    Ok(snapshots_desc(&keys).into_iter().next().map(|(key, _)| key))
}

/// Snapshot keys with timestamps, newest first. Unparseable keys are dropped.
fn snapshots_desc(keys: &[String]) -> Vec<(String, OffsetDateTime)> {
    let mut parsed: Vec<(String, OffsetDateTime)> = keys
        .iter()
        .filter_map(|key| parse_snapshot_key(key).map(|ts| (key.clone(), ts)))
        .collect();
    parsed.sort_by_key(|(_, ts)| std::cmp::Reverse(*ts));
    parsed
}

/// Prune the bucket to the retention policy (plan §13.3): the newest
/// snapshot is never removed; of the rest, the 28 newest six-hourly and the
/// 12 newest monthly (first-of-UTC-month) snapshots are kept. Returns the
/// deleted keys.
pub async fn prune_snapshots(store: &Arc<dyn ObjectStore>) -> Result<Vec<String>, BackupError> {
    let keys = store.list().await?;
    let snapshots = snapshots_desc(&keys);
    // Monthly = the earliest snapshot of each UTC month: walking from the
    // oldest, the first snapshot seen for a month is that month's snapshot.
    let mut month_seen: HashSet<(i32, u8)> = HashSet::new();
    let mut is_monthly: HashMap<&str, bool> = HashMap::new();
    for (key, ts) in snapshots.iter().rev() {
        let month = (ts.year(), u8::from(ts.month()));
        is_monthly.insert(key.as_str(), month_seen.insert(month));
    }
    let mut retained: HashSet<&str> = HashSet::new();
    if let Some((newest, _)) = snapshots.first() {
        // The newest snapshot is never removed (acceptance).
        retained.insert(newest.as_str());
    }
    let mut six_hourly_kept = 0usize;
    let mut monthly_kept = 0usize;
    for (key, _) in &snapshots {
        if is_monthly.get(key.as_str()).copied().unwrap_or(false) {
            if monthly_kept < KEEP_MONTHLY {
                retained.insert(key.as_str());
                monthly_kept += 1;
            }
        } else if six_hourly_kept < KEEP_SIX_HOURLY {
            retained.insert(key.as_str());
            six_hourly_kept += 1;
        }
    }
    let mut deleted = Vec::new();
    for (key, _) in &snapshots {
        if !retained.contains(key.as_str()) {
            store.delete(key).await?;
            deleted.push(key.clone());
        }
    }
    Ok(deleted)
}

/// The verified-backup metric (plan §13.3): `dfs_backup_verified_timestamp`
/// is the Unix time of the last upload that passed download-and-open
/// verification; `0` means never. The §13.3 alert fires when it stays stale
/// for 13 hours.
#[derive(Default, Debug)]
pub struct BackupMetrics {
    verified_unix: AtomicU64,
}

impl BackupMetrics {
    pub fn verified_timestamp(&self) -> u64 {
        self.verified_unix.load(Ordering::Relaxed)
    }

    /// Stamp with the current time — called only after a snapshot passed
    /// download-and-open verification.
    pub fn set_verified_now(&self) {
        let now = OffsetDateTime::now_utc().unix_timestamp().max(0) as u64;
        self.verified_unix.store(now, Ordering::Relaxed);
    }
}

/// One backup worker: the live database, the bucket, scratch space and the
/// metric.
pub struct BackupService {
    db: Arc<Db>,
    store: Arc<dyn ObjectStore>,
    scratch_dir: PathBuf,
    metrics: Arc<BackupMetrics>,
}

/// What one cycle did.
#[derive(Debug)]
pub struct CycleReport {
    pub snapshot_key: String,
    pub uploaded_bytes: usize,
    pub pruned: Vec<String>,
}

impl BackupService {
    pub fn new(
        db: Arc<Db>,
        store: Arc<dyn ObjectStore>,
        scratch_dir: PathBuf,
        metrics: Arc<BackupMetrics>,
    ) -> Self {
        Self {
            db,
            store,
            scratch_dir,
            metrics,
        }
    }

    /// One cycle (plan §13.3): snapshot → integrity check → gzip → upload →
    /// download-and-open verification → metric → prune. On any failure the
    /// metric is left untouched, nothing is pruned, and the error is
    /// returned for the caller to log (§8.2: keep serving, retry next cycle).
    pub async fn run_cycle(&self) -> Result<CycleReport, BackupError> {
        let counts = count_rows(&self.db).await?;
        let key = snapshot_key();
        let snapshot_path = self
            .scratch_dir
            .join(format!(".dfs-snapshot-{}.db", std::process::id()));

        let outcome = async {
            create_snapshot(&self.db, &snapshot_path).await?;
            let gz = gzip_file(&snapshot_path).await?;
            self.store.put(&key, &gz).await?;
            self.verify_uploaded(&key, counts).await?;
            Ok::<(String, usize), BackupError>((key.clone(), gz.len()))
        }
        .await;

        let _ = std::fs::remove_file(&snapshot_path);
        let (key, uploaded_bytes) = outcome?;
        self.metrics.set_verified_now();
        let pruned = match prune_snapshots(&self.store).await {
            Ok(deleted) => deleted,
            Err(e) => {
                eprintln!("warning: snapshot pruning failed: {e}");
                Vec::new()
            }
        };
        Ok(CycleReport {
            snapshot_key: key,
            uploaded_bytes,
            pruned,
        })
    }

    /// Download the just-uploaded snapshot, open it, and compare its row
    /// counts with the live database (plan §13.3). Only a pass lets the
    /// caller set `dfs_backup_verified_timestamp`.
    async fn verify_uploaded(&self, key: &str, live: RowCounts) -> Result<(), BackupError> {
        let bytes = self.store.get(key).await?;
        let plain = gunzip_snapshot(&bytes)?;
        let check_path = self
            .scratch_dir
            .join(format!(".dfs-verify-{}.db", std::process::id()));
        std::fs::write(&check_path, &plain)?;
        open_and_check(&check_path, Some(live)).await.map(|_| ())
    }
}

/// The schedule (plan §13.3): 5 minutes after start, then every 6 hours. A
/// failed cycle is logged and retried at the next slot — the proxy keeps
/// serving (§8.2, "Object storage unavailable").
pub async fn run_forever(service: BackupService) {
    tokio::time::sleep(FIRST_BACKUP_DELAY).await;
    loop {
        match service.run_cycle().await {
            Ok(report) => {
                eprintln!(
                    "backup: uploaded {} ({} bytes), pruned {} old snapshot(s)",
                    report.snapshot_key,
                    report.uploaded_bytes,
                    report.pruned.len()
                );
            }
            Err(e) => eprintln!("warning: backup cycle failed: {e}"),
        }
        tokio::time::sleep(BACKUP_INTERVAL).await;
    }
}

/// What [`ensure_database`] did at startup.
#[derive(Debug)]
pub enum StartupOutcome {
    /// The database exists and passed its quick check.
    Present,
    /// No database; restored from the named snapshot (EC-13).
    Restored(String),
    /// No database and nothing to restore: start empty.
    StartedEmpty,
}

/// The startup rule (EC-13, plan §8.2): a missing database is restored from
/// the newest snapshot; an empty bucket starts empty; an unreachable bucket
/// (or a failed restore) is an error — the caller exits 1 and the
/// supervisor retries, because starting empty would forget this month's
/// spend. A corrupt database is renamed `corrupt-<time>.db` and then treated
/// like a missing one. A healthy database is the authority (§7.2): it is
/// never overwritten from the bucket, so a restart between snapshots is an
/// ordinary start.
pub async fn ensure_database(
    db_path: &Path,
    store: Option<&Arc<dyn ObjectStore>>,
) -> Result<StartupOutcome, BackupError> {
    if db_path.exists() && !quick_check_ok(db_path).await? {
        let stamp = now_stamp();
        rename_corrupt(db_path, &stamp)?;
        eprintln!(
            "startup: the database failed its quick check; renamed it to \
             corrupt-{stamp}.db and continuing with the backup rules"
        );
    }
    if db_path.exists() {
        return Ok(StartupOutcome::Present);
    }
    let Some(store) = store else {
        return Ok(StartupOutcome::StartedEmpty);
    };
    if newest_snapshot_key(store).await?.is_none() {
        return Ok(StartupOutcome::StartedEmpty);
    }
    let key = restore_newest(store, db_path).await?;
    Ok(StartupOutcome::Restored(key))
}

/// Download the newest snapshot, verify it, and write it to `dest`
/// (plan §13.3: "`dataforseo-proxy restore --to PATH` … refuses to overwrite
/// a file"). Returns the snapshot's key.
pub async fn restore_newest(
    store: &Arc<dyn ObjectStore>,
    dest: &Path,
) -> Result<String, BackupError> {
    if dest.exists() {
        return Err(BackupError::Overwrite(dest.to_path_buf()));
    }
    let Some(key) = newest_snapshot_key(store).await? else {
        return Err(BackupError::NoSnapshot);
    };
    let bytes = store.get(&key).await?;
    let plain = gunzip_snapshot(&bytes)?;
    std::fs::write(dest, &plain)?;
    match open_and_check(dest, None).await {
        Ok(_) => Ok(key),
        Err(e) => {
            let _ = std::fs::remove_file(dest);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 4231, test case 2 (key "Jefe", data "what do ya want for
    /// nothing?") — the HMAC the S3 signer is built on.
    #[test]
    fn hmac_sha256_matches_the_rfc_4231_vector() {
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex(&mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    /// For keys longer than the block size, HMAC hashes the key first
    /// (RFC 2104 §2) — the S3 signing-key path.
    #[test]
    fn hmac_sha256_hashes_a_long_id_first() {
        let long = vec![0xab_u8; 100];
        let direct = hmac_sha256(&long, b"same data");
        let mut hasher = Sha256::new();
        hasher.update(&long);
        let hashed = hmac_sha256(&hasher.finalize(), b"same data");
        assert_eq!(direct, hashed);
    }

    #[test]
    fn snapshot_keys_roundtrip() {
        let key = "snapshot-20261214T120000Z.db.gz";
        let ts = parse_snapshot_key(key).expect("parses");
        assert_eq!(ts.year(), 2026);
        assert_eq!(u8::from(ts.month()), 12);
        assert_eq!(ts.day(), 14);
        assert_eq!(ts.hour(), 12);
    }

    #[test]
    fn keys_under_a_prefix_and_foreign_keys_are_classified() {
        assert!(parse_snapshot_key("dataforseo-proxy/snapshot-20261214T120000Z.db.gz").is_some());
        assert!(parse_snapshot_key("other-object.db.gz").is_none());
        assert!(parse_snapshot_key("snapshot-20261214T120000Z.db").is_none());
        assert!(parse_snapshot_key("snapshot-notastamp.db.gz").is_none());
    }

    #[test]
    fn uri_encoding_escapes_and_keeps_slashes() {
        assert_eq!(uri_encode("a b", false), "a%20b");
        assert_eq!(uri_encode("a/b", true), "a/b");
        assert_eq!(uri_encode("a/b", false), "a%2Fb");
        assert_eq!(uri_encode("safe-._~", true), "safe-._~");
    }

    #[test]
    fn xml_keys_are_extracted() {
        let xml = "<ListBucketResult><IsTruncated>false</IsTruncated>\
                   <Contents><Key>a/snapshot-20261214T120000Z.db.gz</Key></Contents>\
                   <Contents><Key>b.db.gz</Key></Contents></ListBucketResult>";
        assert_eq!(
            extract_xml_keys(xml),
            vec![
                "a/snapshot-20261214T120000Z.db.gz".to_string(),
                "b.db.gz".to_string()
            ]
        );
        assert!(extract_xml_keys("<no keys here/>").is_empty());
    }

    #[test]
    fn sigv4_header_shape_is_complete() {
        let authorization = sigv4_authorization(
            &SigV4Request {
                method: "PUT",
                canonical_uri: "/bucket/snapshot-x.db.gz",
                canonical_query: "",
                host: "s3.example.test",
                payload_sha256_hex: "abc123",
                amz_date: "20261214T120000Z",
            },
            "us-east-1",
            "example-id-not-real",
            "example-value-not-real",
        );
        let scope = "20261214/us-east-1/s3/aws4_request";
        let expected_prefix = format!("AWS4-HMAC-SHA256 Credential=example-id-not-real/{scope}, ");
        assert!(
            authorization.starts_with(&expected_prefix),
            "{authorization}"
        );
        assert!(
            authorization
                .contains("SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=")
        );
        let signature = authorization
            .rsplit(", Signature=")
            .next()
            .expect("signature part");
        assert_eq!(signature.len(), 64, "hex SHA-256 signature");
    }
}
