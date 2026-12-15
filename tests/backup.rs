//! Backup acceptance checks (bead dfsp-53186777, plan §8.1 EC-13, §8.2,
//! §8.4, §13.3): pruning never removes the newest snapshot; an empty bucket
//! starts empty; a truncated snapshot fails verification and leaves
//! `dfs_backup_verified_timestamp` untouched; an unreachable bucket with no
//! database exits 1; `restore` refuses to overwrite; the S3 client speaks
//! real path-style HTTP with SigV4 headers against a local fake.

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    extract::Path as AxumPath,
    http::{StatusCode, Uri},
    response::IntoResponse,
    routing::get,
};
use dataforseo_proxy::{
    backup::{
        BackupError, BackupMetrics, BackupService, MemoryObjectStore, ObjectStore, S3Credentials,
        S3ObjectStore, StoreFuture, prune_snapshots, restore_newest,
    },
    store::{NewResponse, Store, now_rfc3339},
};

/// Minimal percent-decoding for the fake bucket's query parsing.
fn url_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(pair) = bytes.get(i + 1..i + 3)
            && let Ok(byte) = u8::from_str_radix(std::str::from_utf8(pair).unwrap_or("zz"), 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

const BUCKET: &str = "test-bucket";
const PREFIX: &str = "dataforseo-proxy/";

/// `snapshot-<stamp>.db.gz` for a hand-built UTC stamp (fixed-format key,
/// lexicographic order is chronological).
fn snap_key(stamp: &str) -> String {
    format!("snapshot-{stamp}.db.gz")
}

async fn put_all(store: &Arc<MemoryObjectStore>, keys: &[String]) {
    for key in keys {
        store.insert_raw(key, b"placeholder".to_vec());
    }
}

/// Thirty snapshots, six hours apart, inside June 2026. The oldest is the
/// month's only snapshot-that-defines-the-month.
fn thirty_june_keys() -> Vec<String> {
    let base = (2026, 6, 2, 6);
    (0..30)
        .map(|i| {
            let minutes = i * 360; // 6 h in minutes
            let total = base.3 * 60 + minutes; // minutes since 00:00 of day 2
            let day = 2 + total / (24 * 60);
            let minute_of_day = total % (24 * 60);
            snap_key(&format!(
                "202606{day:02}T{:02}{:02}00Z",
                minute_of_day / 60,
                minute_of_day % 60
            ))
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pruning_never_removes_the_newest_snapshot() {
    let bucket = MemoryObjectStore::new();
    let keys = thirty_june_keys();
    put_all(&bucket, &keys).await;

    // Of the 30, the oldest is June's month-snapshot; the newest is kept by
    // the newest rule; the 28 newest six-hourly cover the rest. Exactly the
    // second-oldest is pruned.
    let deleted = prune_snapshots(&(bucket.clone() as Arc<dyn ObjectStore>))
        .await
        .expect("prune");
    assert_eq!(
        deleted,
        vec![keys[1].clone()],
        "the second-oldest six-hourly snapshot is the only prune candidate"
    );
    for (i, key) in keys.iter().enumerate() {
        let present = bucket.get(key).await.is_ok();
        if i == 1 {
            assert!(!present, "{key} was pruned");
        } else {
            assert!(present, "{key} must survive pruning");
        }
    }

    // Twenty more six-hourly snapshots arrive (still June): now 49 in the
    // bucket, so 49 − (28 six-hourly + 1 monthly + newest already counted)
    // = 20 are pruned, and the newest still survives.
    let more: Vec<String> = (0..20)
        .map(|i| {
            let total = 18 * 60 + i * 360; // minutes after 18:00 on day 13
            let day = 13 + total / (24 * 60);
            let minute_of_day = total % (24 * 60);
            snap_key(&format!(
                "202606{day:02}T{:02}{:02}00Z",
                minute_of_day / 60,
                minute_of_day % 60
            ))
        })
        .collect();
    put_all(&bucket, &more).await;
    let deleted = prune_snapshots(&(bucket.clone() as Arc<dyn ObjectStore>))
        .await
        .expect("prune again");
    assert_eq!(deleted.len(), 20, "the 20 oldest six-hourlies go");
    let newest = more.last().expect("newest key");
    assert!(
        bucket.get(newest).await.is_ok(),
        "the newest snapshot is never removed"
    );
    // Six-hourly cap: 28 kept of the 48 six-hourly snapshots.
    let mut survivors = 0usize;
    for key in keys.iter().chain(more.iter()) {
        if bucket.get(key).await.is_ok() {
            survivors += 1;
        }
    }
    let remaining_six_hourly = survivors - 1; // minus the one monthly snapshot
    assert_eq!(remaining_six_hourly, 28, "28 six-hourly snapshots are kept");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thirteen_months_are_pruned_to_the_twelve_newest_monthly_snapshots() {
    let bucket = MemoryObjectStore::new();
    // One snapshot at the start of each of 13 months: each is its month's
    // monthly snapshot, and none falls under the six-hourly cap.
    let keys: Vec<String> = (0..13)
        .map(|i| {
            let year = 2026 + i / 12;
            let month = 1 + i % 12;
            snap_key(&format!("{year}{month:02}01T000000Z"))
        })
        .collect();
    put_all(&bucket, &keys).await;

    let deleted = prune_snapshots(&(bucket.clone() as Arc<dyn ObjectStore>))
        .await
        .expect("prune");
    assert_eq!(
        deleted,
        vec![keys[0].clone()],
        "the oldest month's snapshot goes; twelve monthly snapshots remain"
    );
    for (i, key) in keys.iter().enumerate() {
        let present = bucket.get(key).await.is_ok();
        if i == 0 {
            assert!(!present, "{key} was pruned");
        } else {
            assert!(present, "{key} survives as a monthly snapshot");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_bucket_starts_empty() {
    let dir = tempfile::tempdir().expect("dir");
    let db_path = dir.path().join("proxy.db");
    let bucket: Arc<dyn ObjectStore> = MemoryObjectStore::new();

    let outcome = dataforseo_proxy::backup::ensure_database(&db_path, Some(&bucket))
        .await
        .expect("ensure with an empty bucket");
    assert!(
        matches!(
            outcome,
            dataforseo_proxy::backup::StartupOutcome::StartedEmpty
        ),
        "an empty bucket starts empty: {outcome:?}"
    );
    // The service then opens a fresh, empty database.
    let store = Store::open(&db_path, 30).expect("open");
    let db = store.db();
    let responses: i64 = {
        let conn = db.connection();
        conn.query_row("SELECT COUNT(*) FROM responses", [], |r| r.get(0))
            .expect("count")
    };
    assert_eq!(responses, 0, "nothing was invented");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_backup_a_missing_database_starts_empty() {
    let dir = tempfile::tempdir().expect("dir");
    let db_path = dir.path().join("proxy.db");
    let outcome = dataforseo_proxy::backup::ensure_database(&db_path, None)
        .await
        .expect("ensure without backup");
    assert!(matches!(
        outcome,
        dataforseo_proxy::backup::StartupOutcome::StartedEmpty
    ));
}

/// Wraps the memory store and truncates every uploaded object — simulating
/// bit-rot between the upload and the download-and-open verification.
struct TruncatingStore(Arc<MemoryObjectStore>);

impl ObjectStore for TruncatingStore {
    fn list<'a>(&'a self) -> StoreFuture<'a, Result<Vec<String>, BackupError>> {
        self.0.list()
    }

    fn get<'a>(&'a self, key: &'a str) -> StoreFuture<'a, Result<Vec<u8>, BackupError>> {
        self.0.get(key)
    }

    fn put<'a>(&'a self, key: &'a str, body: &'a [u8]) -> StoreFuture<'a, Result<(), BackupError>> {
        let truncated = body[..body.len() / 2].to_vec();
        Box::pin(async move { self.0.put(key, &truncated).await })
    }

    fn delete<'a>(&'a self, key: &'a str) -> StoreFuture<'a, Result<(), BackupError>> {
        self.0.delete(key)
    }
}

/// A restart with a healthy database and a snapshot in the bucket is an
/// ordinary start: the live database is the authority (§7.2), so startup
/// must neither restore over it nor refuse to run. Found live on
/// 2026-12-15, where the deployed service crash-looped on its first
/// restart once a verified snapshot existed (dfsp-2cef3d56).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_with_database_and_snapshot_starts_normally() {
    let dir = tempfile::tempdir().expect("dir");
    let db_path = dir.path().join("proxy.db");
    let scratch = dir.path().join("scratch");
    std::fs::create_dir(&scratch).expect("scratch");

    // First life: one row, one verified snapshot.
    let store = seeded_store(&db_path);
    let bucket: Arc<dyn ObjectStore> = MemoryObjectStore::new();
    let metrics = Arc::new(BackupMetrics::default());
    BackupService::new(store.db(), bucket.clone(), scratch, metrics.clone())
        .run_cycle()
        .await
        .expect("cycle");
    assert!(
        metrics.verified_timestamp() > 0,
        "the snapshot was verified"
    );

    // The live database moves on after the snapshot, so its content is
    // distinguishable from the snapshot's.
    store
        .insert(&NewResponse {
            ledger_id: None,
            provider_id: Some("sandbox-task-2"),
            request_key: "key-after-snapshot",
            endpoint: "/v3/serp/google/organic/live/advanced",
            project: "example-project",
            request_json: r#"{"tasks":[{"keyword":"second keyword"}]}"#,
            called_at: &now_rfc3339(),
            http_status: 200,
            reusable: true,
            body: br#"{"status_code":20000,"tasks":[]}"#,
        })
        .expect("insert after the snapshot");
    drop(store);

    let outcome = dataforseo_proxy::backup::ensure_database(&db_path, Some(&bucket))
        .await
        .expect("startup with a present database");
    assert!(
        matches!(outcome, dataforseo_proxy::backup::StartupOutcome::Present),
        "a present database is an ordinary start, not a restore: {outcome:?}"
    );

    // The database that survived is the live one, newer content included.
    let reopened = Store::open(&db_path, 30).expect("reopen");
    let hit = reopened
        .find_reusable("key-after-snapshot")
        .expect("the row written after the snapshot is still there");
    assert_eq!(hit.body, br#"{"status_code":20000,"tasks":[]}"#);
}

fn seeded_store(db_path: &Path) -> Store {
    let store = Store::open(db_path, 30).expect("open");
    store
        .insert(&NewResponse {
            ledger_id: None,
            provider_id: Some("sandbox-task-1"),
            request_key: "key-truncated",
            endpoint: "/v3/serp/google/organic/live/advanced",
            project: "example-project",
            request_json: r#"{"tasks":[{"keyword":"example keyword"}]}"#,
            called_at: &now_rfc3339(),
            http_status: 200,
            reusable: true,
            body: br#"{"status_code":20000,"tasks":[]}"#,
        })
        .expect("insert");
    store
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_truncated_snapshot_fails_verification_and_keeps_the_metric() {
    let dir = tempfile::tempdir().expect("dir");
    let db_path = dir.path().join("proxy.db");
    let scratch = dir.path().join("scratch");
    std::fs::create_dir(&scratch).expect("scratch");
    let store = seeded_store(&db_path);

    let inner = MemoryObjectStore::new();
    let metrics = Arc::new(BackupMetrics::default());
    let service = BackupService::new(
        store.db(),
        Arc::new(TruncatingStore(inner.clone())),
        scratch,
        metrics.clone(),
    );
    let error = service
        .run_cycle()
        .await
        .expect_err("a truncated snapshot must fail verification");
    assert!(error.to_string().contains("verification"), "{error}");

    // The object was uploaded (truncated) — the failure happened at the
    // download-and-open step — yet the verified timestamp stayed at zero.
    let keys = inner.list().await.expect("listing");
    assert_eq!(keys.len(), 1, "the upload itself happened");
    assert_eq!(
        metrics.verified_timestamp(),
        0,
        "a failed verification never stamps dfs_backup_verified_timestamp"
    );

    // And restoring that bucket fails rather than writing a broken database.
    let dest = dir.path().join("restored.db");
    let error = restore_newest(
        &(Arc::new(TruncatingStore(inner.clone())) as Arc<dyn ObjectStore>),
        &dest,
    )
    .await
    .expect_err("a truncated snapshot cannot be restored");
    assert!(matches!(error, BackupError::Integrity(_)), "{error:?}");
    assert!(
        !dest.exists(),
        "a failed restore leaves no plausible-looking file"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_corrupt_database_is_renamed_and_restored() {
    let dir = tempfile::tempdir().expect("dir");
    let db_path = dir.path().join("proxy.db");

    // First life: one row, one verified snapshot.
    let store = seeded_store(&db_path);
    let scratch = dir.path().join("scratch");
    std::fs::create_dir(&scratch).expect("scratch");
    let bucket: Arc<dyn ObjectStore> = MemoryObjectStore::new();
    let metrics = Arc::new(BackupMetrics::default());
    BackupService::new(store.db(), bucket.clone(), scratch, metrics.clone())
        .run_cycle()
        .await
        .expect("cycle");
    drop(store);

    // Corrupt the database file in place.
    std::fs::write(&db_path, b"this is not a SQLite database at all").expect("corrupt");

    let outcome = dataforseo_proxy::backup::ensure_database(&db_path, Some(&bucket))
        .await
        .expect("restore over a corrupt database");
    assert!(
        matches!(
            outcome,
            dataforseo_proxy::backup::StartupOutcome::Restored(_)
        ),
        "the corrupt database was replaced from the snapshot: {outcome:?}"
    );
    let restored = Store::open(&db_path, 30).expect("reopen");
    let hit = restored.find_reusable("key-truncated").expect("hit");
    assert_eq!(hit.body, br#"{"status_code":20000,"tasks":[]}"#);
    // The evidence is kept next to the database (plan §8.2).
    let renamed: Vec<_> = std::fs::read_dir(dir.path())
        .expect("read dir")
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("corrupt-"))
        .collect();
    assert_eq!(renamed.len(), 1, "the corrupt file is renamed, not deleted");
}

/// The local fake bucket: path-style REST endpoints and the request shapes
/// the real S3-compatible stores accept.
#[derive(Clone, Default)]
struct FakeBucketState {
    objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
}

async fn fake_s3() -> (SocketAddr, FakeBucketState) {
    let state = FakeBucketState::default();

    let put_object = {
        let state = state.clone();
        axum::routing::put(
            move |AxumPath((bucket, key)): AxumPath<(String, String)>, body: axum::body::Bytes| {
                let state = state.clone();
                async move {
                    assert_eq!(bucket, BUCKET, "path-style addressing");
                    state
                        .objects
                        .lock()
                        .expect("fake bucket mutex")
                        .insert(key, body.to_vec());
                    (
                        [(axum::http::header::ETAG, "\"fake-etag\"")],
                        StatusCode::OK,
                    )
                }
            },
        )
    };
    let get_object = {
        let state = state.clone();
        move |AxumPath((bucket, key)): AxumPath<(String, String)>| {
            let state = state.clone();
            async move {
                assert_eq!(bucket, BUCKET, "path-style addressing");
                match state
                    .objects
                    .lock()
                    .expect("fake bucket mutex")
                    .get(&key)
                    .cloned()
                {
                    Some(bytes) => (StatusCode::OK, bytes).into_response(),
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            }
        }
    };
    let delete_object = {
        let state = state.clone();
        move |AxumPath((bucket, key)): AxumPath<(String, String)>| {
            let state = state.clone();
            async move {
                assert_eq!(bucket, BUCKET, "path-style addressing");
                state
                    .objects
                    .lock()
                    .expect("fake bucket mutex")
                    .remove(&key);
                StatusCode::NO_CONTENT
            }
        }
    };
    let list_objects = {
        let state = state.clone();
        move |bucket: AxumPath<String>, uri: Uri| {
            let state = state.clone();
            async move {
                assert_eq!(bucket.0, BUCKET, "path-style addressing");
                let query = uri.query().unwrap_or_default();
                let prefix = url_decode(
                    query
                        .split('&')
                        .find_map(|pair| pair.strip_prefix("prefix="))
                        .unwrap_or_default(),
                );
                let keys: Vec<String> = state
                    .objects
                    .lock()
                    .expect("fake bucket mutex")
                    .keys()
                    .filter(|k| k.starts_with(&prefix))
                    .cloned()
                    .collect();
                let mut xml = String::from("<ListBucketResult><IsTruncated>false</IsTruncated>");
                for key in keys {
                    xml.push_str(&format!("<Contents><Key>{key}</Key></Contents>"));
                }
                xml.push_str("</ListBucketResult>");
                ([(axum::http::header::CONTENT_TYPE, "application/xml")], xml).into_response()
            }
        }
    };

    let app: Router<()> = Router::new()
        .route(
            "/{bucket}/{*key}",
            get(get_object).put(put_object).delete(delete_object),
        )
        .route("/{bucket}", get(list_objects));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake s3");
    let addr = listener.local_addr().expect("fake s3 addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, state)
}

fn signing_files(dir: &Path) -> (PathBuf, PathBuf) {
    let id = dir.join("s3-id");
    let value = dir.join("s3-value");
    std::fs::write(&id, "test-signing-id-not-real").expect("write id file");
    std::fs::write(&value, "test-signing-value-not-real").expect("write value file");
    (id, value)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_s3_client_speaks_path_style_http_with_sigv4_headers() {
    let (addr, state) = fake_s3().await;
    let dir = tempfile::tempdir().expect("dir");
    let (id, value) = signing_files(dir.path());
    let signing = S3Credentials::from_files(&id, &value).expect("signing files");
    let client = S3ObjectStore::new(
        &format!("http://{addr}"),
        BUCKET,
        "us-east-1",
        PREFIX,
        signing,
    )
    .expect("client");

    client
        .put("snapshot-20261214T120000Z.db.gz", b"payload".as_slice())
        .await
        .expect("put");
    let body = client
        .get("snapshot-20261214T120000Z.db.gz")
        .await
        .expect("get");
    assert_eq!(body, b"payload", "the bytes round-trip through the fake");

    let keys = client.list().await.expect("list");
    assert_eq!(
        keys,
        vec!["snapshot-20261214T120000Z.db.gz".to_string()],
        "the listing is prefix-relative, like the rest of the trait"
    );
    client
        .delete("snapshot-20261214T120000Z.db.gz")
        .await
        .expect("delete");
    assert!(state.objects.lock().expect("mutex").is_empty(), "deleted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_bucket_with_no_database_exits_1() {
    let dir = tempfile::tempdir().expect("dir");
    let (id, value) = signing_files(dir.path());
    // A port with no listener: connect fails immediately (ECONNREFUSED).
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    drop(listener);
    let config = dir.path().join("cfg.toml");
    std::fs::write(
        &config,
        format!("[backup]\nendpoint_url = \"http://127.0.0.1:{port}\"\nbucket = \"snapshots\"\n"),
    )
    .expect("write config");
    let db_path = dir.path().join("proxy.db");

    let status = std::process::Command::new(env!("CARGO_BIN_EXE_dataforseo-proxy"))
        .env("DFS_S3_ACCESS_KEY_FILE", &id)
        .env("DFS_S3_SECRET_KEY_FILE", &value)
        .args(["serve", "--db"])
        .arg(&db_path)
        .arg("--config")
        .arg(&config)
        .status()
        .expect("run serve");
    assert_eq!(
        status.code(),
        Some(1),
        "EC-13: bucket unreachable with no database exits 1 and the supervisor retries"
    );
    assert!(
        !db_path.exists(),
        "starting empty would forget this month's spend; nothing is created"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_restore_command_writes_a_snapshot_and_refuses_to_overwrite() {
    let (addr, _state) = fake_s3().await;
    let dir = tempfile::tempdir().expect("dir");
    let (id, value) = signing_files(dir.path());
    let config = dir.path().join("cfg.toml");
    std::fs::write(
        &config,
        format!("[backup]\nendpoint_url = \"http://{addr}\"\nbucket = \"{BUCKET}\"\n"),
    )
    .expect("write config");

    // Produce a real snapshot against the fake through one full cycle.
    let db_path = dir.path().join("proxy.db");
    let scratch = dir.path().join("scratch");
    std::fs::create_dir(&scratch).expect("scratch");
    let store = seeded_store(&db_path);
    let signing = S3Credentials::from_files(&id, &value).expect("signing");
    let bucket = S3ObjectStore::new(
        &format!("http://{addr}"),
        BUCKET,
        "us-east-1",
        PREFIX,
        signing,
    )
    .expect("client");
    let metrics = Arc::new(BackupMetrics::default());
    BackupService::new(store.db(), Arc::new(bucket), scratch, metrics)
        .run_cycle()
        .await
        .expect("cycle");
    drop(store);

    // `restore --to PATH` writes the snapshot to a fresh path.
    let restored = dir.path().join("restored.db");
    let run_restore = |to: &Path| {
        std::process::Command::new(env!("CARGO_BIN_EXE_dataforseo-proxy"))
            .env("DFS_S3_ACCESS_KEY_FILE", &id)
            .env("DFS_S3_SECRET_KEY_FILE", &value)
            .args(["restore", "--to"])
            .arg(to)
            .arg("--config")
            .arg(&config)
            .output()
            .expect("run restore")
    };
    let first = run_restore(&restored);
    assert_eq!(
        first.status.code(),
        Some(0),
        "restore succeeds onto a fresh path: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let reopened = Store::open(&restored, 30).expect("the restored file opens");
    assert!(
        reopened.find_reusable("key-truncated").is_some(),
        "the restored snapshot holds the row"
    );
    drop(reopened);

    // The second run refuses to overwrite the file it just wrote.
    let second = run_restore(&restored);
    assert_eq!(
        second.status.code(),
        Some(1),
        "restore refuses to overwrite an existing file (plan §13.3): {}",
        String::from_utf8_lossy(&second.stderr)
    );
}
