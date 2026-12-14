//! Crash recovery (plan §5 Scenario 4's storage half, §8.2, §6.4; the
//! reconciliation half belongs to the reconciliation bead).
//!
//! Each step between `reserve` and `settle` is killed in a real process —
//! the proxy binary, started the way production starts it:
//!
//! - `after_reserve` — the reservation is committed, the request was never
//!   sent;
//! - `after_response` — upstream answered (and charged), nothing was stored
//!   or settled;
//! - `mid_settle_tx` — the process dies inside the store-and-settle
//!   transaction, after the response insert, before the settlement update.
//!
//! After a restart no amount may disappear from the ledger (§5 Scenario 4:
//! fail when the reservation is dropped or the ledger shows less than the
//! provider does): every leftover reservation converts to `unknown` at
//! startup and still counts in full — at least what the provider charged.
//!
//! The same runs double as the credential-leak check (§8.3 invariant 4,
//! §11): the marker credential must never appear in the child's logs, the
//! database file, its WAL, or anywhere else on disk the run produced.

mod fake;

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};

use fake::{FakeConfig, FakeDfs};
use rusqlite::Connection;
use serde_json::json;

/// The credential the runs use. Deliberately fake and recognizable: every
/// scan asserts these bytes never appear in a log or a database.
const MARKER_LOGIN: &str = "crash-marker-login@example.invalid";
const MARKER_PASSWORD: &str = "crash-marker-password-not-a-secret";

const CRASH_EXIT: i32 = 70;

struct Server {
    child: Child,
    addr: SocketAddr,
}

/// Start `dataforseo-proxy serve` against the fake, wait until it is
/// listening, and return its address. `crash` names a test crash point the
/// process must die at; logs land in `logs` for the credential scan.
fn start_server(
    db: &Path,
    fake: &FakeDfs,
    cred_dir: &Path,
    logs: &Path,
    tag: &str,
    crash: Option<&str>,
) -> Server {
    let login_file = cred_dir.join("login");
    let password_file = cred_dir.join("password");
    std::fs::write(&login_file, MARKER_LOGIN).expect("write marker login file");
    std::fs::write(&password_file, MARKER_PASSWORD).expect("write marker password file");

    let stderr_path = logs.join(format!("{tag}-stderr.log"));
    let stdout_path = logs.join(format!("{tag}-stdout.log"));
    let stderr = std::fs::File::create(&stderr_path).expect("create stderr log");
    let stdout = std::fs::File::create(&stdout_path).expect("create stdout log");

    let mut command = Command::new(bin_path());
    command
        .args([
            "serve",
            "--db",
            db.to_str().expect("db path is utf8"),
            "--bind",
            "127.0.0.1:0",
        ])
        .env("DFS_LOGIN_FILE", &login_file)
        .env("DFS_PASSWORD_FILE", &password_file)
        .env("DFS_LIVE_BASE", format!("http://{}", fake.addr))
        .env("DFS_SANDBOX_BASE", format!("http://{}", fake.addr))
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    if let Some(point) = crash {
        command.env("DFS_TEST_CRASH_POINT", point);
    }
    let mut child = command.spawn().expect("spawn dataforseo-proxy");
    let addr = wait_until_listening(&mut child, &stderr_path);
    Server { child, addr }
}

/// Poll the child's stderr log until the binary prints its bound address.
fn wait_until_listening(child: &mut Child, stderr_path: &Path) -> SocketAddr {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(text) = std::fs::read_to_string(stderr_path)
            && let Some(line) = text.lines().find(|l| l.starts_with("listening on "))
            && let Some(port) = line.rsplit(':').next().and_then(|p| p.parse::<u16>().ok())
        {
            return SocketAddr::from(([127, 0, 0, 1], port));
        }
        if let Some(status) = child.try_wait().expect("poll child") {
            panic!(
                "server exited before listening: {status:?}; log: {}",
                std::fs::read_to_string(stderr_path).unwrap_or_default()
            );
        }
        assert!(
            std::time::Instant::now() < deadline,
            "server never printed its address; log: {}",
            std::fs::read_to_string(stderr_path).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

impl Server {
    fn exit_code(&mut self, timeout: Duration) -> Option<i32> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match self.child.try_wait().expect("poll child") {
                Some(status) => return status.code(),
                None if std::time::Instant::now() >= deadline => return None,
                None => std::thread::sleep(Duration::from_millis(25)),
            }
        }
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.kill();
    }
}

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_dataforseo-proxy")
}

fn body_for(keyword: &str) -> serde_json::Value {
    json!([{
        "keyword": keyword,
        "location_code": 2840,
        "language_code": "en",
        "depth": 10
    }])
}

/// Send one live paid request to the server; the transport result is
/// irrelevant, because a crashing server drops the connection.
async fn send_paid_request(addr: SocketAddr, keyword: &str) {
    let client = reqwest::Client::new();
    let _ = client
        .post(format!(
            "http://{addr}/v3/serp/google/organic/live/advanced"
        ))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(
            reqwest::header::AUTHORIZATION,
            "Basic ZXhhbXBsZS1wcm9qZWN0Og==",
        ) // example-project:
        .body(serde_json::to_vec(&body_for(keyword)).expect("serialize body"))
        .send()
        .await;
}

/// Open the database the server wrote and read the single ledger row.
fn ledger_row(db_path: &Path) -> (String, i64, Option<i64>) {
    let conn = Connection::open(db_path).expect("open db");
    conn.query_row(
        "SELECT state, reserved_uusd, cost_uusd FROM ledger",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .expect("one ledger row")
}

fn counted_spend(db_path: &Path) -> i64 {
    let conn = Connection::open(db_path).expect("open db");
    conn.query_row(
        "SELECT COALESCE(SUM(COALESCE(cost_uusd, reserved_uusd)), 0) FROM ledger",
        [],
        |r| r.get(0),
    )
    .expect("spend sum")
}

fn response_count(db_path: &Path) -> i64 {
    let conn = Connection::open(db_path).expect("open db");
    conn.query_row("SELECT COUNT(*) FROM responses", [], |r| r.get(0))
        .expect("count")
}

/// The credential scan (§8.3 invariant 4): the marker login and password
/// must not appear in any file the run produced — logs, database, WAL, lock
/// file — except the two credential files themselves.
fn assert_no_marker_leaked(root: &Path, cred_dir: &Path) {
    let mut files = Vec::new();
    collect_files(root, cred_dir, &mut files);
    let names: Vec<String> = files
        .iter()
        .map(|p| {
            p.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    // The scan must actually cover the server's logs and the database (the
    // -wal/-shm side files come and go with connection lifetimes, so they
    // are not required here).
    for what in ["-stderr.log", "-stdout.log"] {
        assert!(
            names.iter().any(|n| n.ends_with(what)),
            "expected a {what} server log to scan, found {names:?}"
        );
    }
    assert!(
        names.iter().any(|n| n.starts_with("proxy.db")),
        "expected the database file to scan, found {names:?}"
    );
    for path in files {
        let Ok(mut file) = std::fs::File::open(&path) else {
            continue;
        };
        let mut bytes = Vec::new();
        let _ = std::io::Read::read_to_end(&mut file, &mut bytes);
        for marker in [MARKER_LOGIN, MARKER_PASSWORD] {
            assert!(
                !contains_subsequence(&bytes, marker.as_bytes()),
                "the marker credential leaked into {}",
                path.display()
            );
        }
    }
}

fn collect_files(dir: &Path, skip: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("list dir") {
        let path = entry.expect("entry").path();
        if path == skip {
            continue; // the credential files themselves
        }
        if path.is_dir() {
            collect_files(&path, skip, out);
        } else {
            out.push(path);
        }
    }
}

/// Byte-substring search that also works on gzipped garbage.
fn contains_subsequence(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Run one crash-point scenario end to end and assert the invariants that
/// hold for every kill point: the reservation is not dropped, the counted
/// amount is at least what the provider charged, and nothing leaked.
fn crash_point_scenario(point: &str) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("test runtime");
    runtime.block_on(async {
        let fake = FakeDfs::start_with(FakeConfig {
            cost_micro: 40_000, // the provider charged $0.04
            ..FakeConfig::default()
        })
        .await;
        let work = tempfile::tempdir().expect("work dir");
        let db = work.path().join("proxy.db");
        let cred_dir = work.path().join("credentials");
        let logs = work.path().join("logs");
        std::fs::create_dir(&cred_dir).expect("cred dir");
        std::fs::create_dir(&logs).expect("logs dir");

        // First run: dies at the crash point while the paid call is in
        // flight.
        let mut crashed = start_server(&db, &fake, &cred_dir, &logs, "crashed", Some(point));
        send_paid_request(crashed.addr, &format!("example keyword crash {point}")).await;
        let code = crashed.exit_code(Duration::from_secs(15));
        assert_eq!(code, Some(CRASH_EXIT), "must die at crash point {point}");
        let provider_calls = fake.paid_call_count();
        drop(crashed);

        // Restart: startup must convert the leftover reservation and serve.
        let mut restarted = start_server(&db, &fake, &cred_dir, &logs, "restarted", None);
        restarted.kill();

        // The ledger row survives with its full reservation: state unknown,
        // cost still unknown (reconciliation corrects it later), counted
        // spend never below what the provider charged (§5 Scenario 4).
        let (state, reserved, cost) = ledger_row(&db);
        assert_eq!(state, "unknown", "startup converts reserved → unknown");
        assert_eq!(reserved, 50_000, "the reservation was the $0.05 maximum");
        assert_eq!(cost, None, "no cost was ever confirmed");
        let spend = counted_spend(&db);
        assert_eq!(spend, 50_000, "the unknown row counts in full");
        let provider_charge = 40_000 * i64::try_from(provider_calls).expect("fits");
        assert!(
            spend >= provider_charge,
            "no amount may disappear: counted {spend} < provider charge {provider_charge}"
        );

        // What was stored matches the kill point's expectations.
        let responses = response_count(&db);
        match point {
            "after_reserve" => {
                assert_eq!(provider_calls, 0, "the request never reached upstream");
                assert_eq!(responses, 0);
            }
            "after_response" | "mid_settle_tx" => {
                assert_eq!(provider_calls, 1, "upstream was called and charged");
                assert_eq!(
                    responses, 0,
                    "{point}: nothing from a rolled-back transaction survives"
                );
            }
            other => panic!("unknown crash point {other}"),
        }

        assert_no_marker_leaked(work.path(), &cred_dir);
    });
}

#[test]
fn killed_after_reserve_counts_the_reservation_in_full() {
    crash_point_scenario("after_reserve");
}

#[test]
fn killed_after_response_counts_the_reservation_in_full() {
    crash_point_scenario("after_response");
}

#[test]
fn killed_inside_the_settle_transaction_loses_neither_row() {
    crash_point_scenario("mid_settle_tx");
}

/// The control for the crash cases: a call that completes settles at the
/// provider's cost, stays replayable, and its tag matches the ledger row
/// (plan §6.2).
#[test]
fn a_complete_call_settles_and_stays_replayable() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("test runtime");
    runtime.block_on(async {
        let fake = FakeDfs::start_with(FakeConfig {
            cost_micro: 40_000,
            ..FakeConfig::default()
        })
        .await;
        let work = tempfile::tempdir().expect("work dir");
        let db = work.path().join("proxy.db");
        let cred_dir = work.path().join("credentials");
        let logs = work.path().join("logs");
        std::fs::create_dir(&cred_dir).expect("cred dir");
        std::fs::create_dir(&logs).expect("logs dir");

        let mut first = start_server(&db, &fake, &cred_dir, &logs, "first", None);
        send_paid_request(first.addr, "example keyword settled").await;
        // Give the server a moment to commit the store-and-settle
        // transaction before the kill.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while counted_spend(&db) != 40_000 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        first.kill();

        let (state, _reserved, cost) = ledger_row(&db);
        assert_eq!(state, "settled");
        assert_eq!(cost, Some(40_000));
        assert_eq!(response_count(&db), 1);
        let conn = Connection::open(&db).expect("open db");
        let reusable: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(reusable), 0) FROM responses",
                [],
                |r| r.get(0),
            )
            .expect("reusable sum");
        assert_eq!(reusable, 1, "the answer replays after a restart");

        // The tag the proxy sent matches the ledger row's call id.
        let call = &fake.paid_calls()[0];
        let tag = call.tag.as_deref().expect("proxy tag");
        let call_id = tag
            .strip_prefix("dfs-proxy:example-project:")
            .expect("tag shape");
        let ledger_call_id: String = conn
            .query_row("SELECT call_id FROM ledger", [], |r| r.get(0))
            .expect("call id");
        assert_eq!(call_id, ledger_call_id, "tag and ledger row agree");
        drop(conn);

        assert_no_marker_leaked(work.path(), &cred_dir);
    });
}

/// A second process on the same database refuses to start (plan §6.3).
#[test]
fn a_second_process_refuses_to_start() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    runtime.block_on(async {
        let fake = FakeDfs::start().await;
        let work = tempfile::tempdir().expect("work dir");
        let db = work.path().join("proxy.db");
        let cred_dir = work.path().join("credentials");
        let logs = work.path().join("logs");
        std::fs::create_dir(&cred_dir).expect("cred dir");
        std::fs::create_dir(&logs).expect("logs dir");

        let mut holder = start_server(&db, &fake, &cred_dir, &logs, "holder", None);
        let mut second = {
            let mut command = Command::new(bin_path());
            command
                .args([
                    "serve",
                    "--db",
                    db.to_str().expect("db path is utf8"),
                    "--bind",
                    "127.0.0.1:0",
                ])
                .env("DFS_LOGIN_FILE", cred_dir.join("login"))
                .env("DFS_PASSWORD_FILE", cred_dir.join("password"))
                .env("DFS_LIVE_BASE", format!("http://{}", fake.addr))
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            command.spawn().expect("spawn second process")
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        let status = loop {
            match second.try_wait().expect("poll second") {
                Some(status) => break status,
                None => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the second process neither started nor refused"
                    );
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        };
        assert!(!status.success(), "the second process must refuse to start");
        holder.kill();
    });
}
