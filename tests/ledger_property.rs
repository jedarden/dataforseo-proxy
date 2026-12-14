//! Property test (plan §10.1, §8.3): random concurrent requests never break
//! invariants 1–3.
//!
//! 1. No upstream paid request exists without an earlier committed ledger
//!    row — every call the fake saw carries the proxy's tag, and its call id
//!    resolves to a `proxy` ledger row.
//! 2. Counted spend plus a new reservation is at or below each budget when
//!    the reservation commits — after the storm, counted spend is within the
//!    account and the project budget, and every over-budget request was
//!    refused with a 402.
//! 3. A response is returned as a hit only if its key matches, it is
//!    reusable, and its age is inside the allowed window — every `hit`
//!    response's body is byte-identical to what `find_reusable` returns for
//!    the request's computed key.
//!
//! The PRNG is a deterministic xorshift*, so a failing seed reproduces.

mod common;
mod fake;

use std::sync::Arc;

use fake::{FakeConfig, FakeDfs};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use dataforseo_proxy::{
    config::{BudgetSettings, Settings},
    request::{self, HostKind},
};

use common::{TestApp, get_post_with_auth, spawn_app_with_settings};

const PATH: &str = "/v3/serp/google/organic/live/advanced";

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound.max(1)
    }
}

fn settings_for(fake: &FakeDfs) -> Settings {
    let mut settings = Settings {
        budget: BudgetSettings {
            account_monthly_usd: "1.00".to_string(), // 1_000_000 micros
            project_monthly_usd: "0.50".to_string(), // 500_000 micros
            projects: Default::default(),
        },
        ..Settings::default()
    };
    settings.upstream.live_base = format!("http://{}", fake.addr);
    settings.upstream.sandbox_base = format!("http://{}", fake.addr);
    settings
}

/// The same task twice: once with keys in written order, once sorted — the
/// request key must treat them as one request (plan §7.3).
fn body_for(keyword: &str, keys_in_order: bool) -> Value {
    let task = if keys_in_order {
        json!({
            "keyword": keyword,
            "location_code": 2840,
            "language_code": "en",
            "depth": 10
        })
    } else {
        json!({
            "depth": 10,
            "language_code": "en",
            "location_code": 2840,
            "keyword": keyword,
        })
    };
    json!([task])
}

fn body_sha(body: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(body);
    let mut hex = String::with_capacity(64);
    for byte in hasher.finalize() {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn invariants_hold_under_random_concurrency() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);

    let fake = FakeDfs::start_with(FakeConfig {
        cost_micro: 40_000, // $0.04 per paid call
        ..FakeConfig::default()
    })
    .await;
    let settings = settings_for(&fake);
    let app: Arc<TestApp> = Arc::new(spawn_app_with_settings(&settings).await);

    // A keyword pool wider than the budget can pay for, so the storm hits
    // misses, single-flighted collisions, hits and 402 refusals alike.
    const POOL: u64 = 30;
    const CALLERS: u64 = 8;
    const EACH: u64 = 25;

    #[derive(Debug)]
    struct Sent {
        keyword: String,
        status: u16,
        cache: String,
        charge: String,
        body_sha: String,
    }

    let mut handles = Vec::new();
    for _ in 0..CALLERS {
        let app = Arc::clone(&app);
        let picks: Vec<(String, bool)> = (0..EACH)
            .map(|_| {
                (
                    format!("example keyword {}", rng.below(POOL)),
                    rng.below(2) == 0,
                )
            })
            .collect();
        handles.push(tokio::spawn(async move {
            let mut sent = Vec::new();
            for (keyword, keys_in_order) in picks {
                let response =
                    get_post_with_auth(app.addr, PATH, &body_for(&keyword, keys_in_order), "storm")
                        .await;
                let status = response.status().as_u16();
                let cache = response
                    .headers()
                    .get("X-DFS-Cache")
                    .map(|v| v.to_str().expect("ascii").to_string())
                    .unwrap_or_else(|| "<absent>".to_string());
                let charge = response
                    .headers()
                    .get("X-DFS-Charge-USD")
                    .map(|v| v.to_str().expect("ascii").to_string())
                    .unwrap_or_else(|| "<absent>".to_string());
                let body = response.bytes().await.expect("body");
                sent.push(Sent {
                    keyword,
                    status,
                    cache,
                    charge,
                    body_sha: body_sha(&body),
                });
            }
            sent
        }));
    }
    let mut all: Vec<Sent> = Vec::new();
    for handle in handles {
        all.extend(handle.await.expect("caller task"));
    }
    assert_eq!(all.len(), (CALLERS * EACH) as usize);

    // Invariant 1: every upstream call the fake saw has the proxy's tag and
    // a matching `proxy` ledger row. Nothing reaches upstream otherwise.
    let paid_calls = fake.paid_calls();
    assert!(!paid_calls.is_empty(), "the storm must pay at least once");
    let db =
        rusqlite::Connection::open(app.store_dir.path().join("test.db")).expect("open ledger db");
    for call in &paid_calls {
        let tag = call
            .tag
            .as_deref()
            .expect("every upstream call carries the tag");
        let call_id = tag
            .strip_prefix("dfs-proxy:storm:")
            .unwrap_or_else(|| panic!("tag shape: {tag}"));
        let (found, source): (i64, String) = db
            .query_row(
                "SELECT COUNT(*), COALESCE(source, '') FROM ledger WHERE call_id = ?1",
                [call_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("query");
        assert_eq!(found, 1, "invariant 1: tag {tag} must match a ledger row");
        assert_eq!(source, "proxy");
    }
    let proxy_rows: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM ledger WHERE source = 'proxy'",
            [],
            |r| r.get(0),
        )
        .expect("count");
    assert!(
        proxy_rows >= paid_calls.len() as i64,
        "invariant 1: every paid call had an earlier row ({proxy_rows} rows, {} calls)",
        paid_calls.len()
    );

    // Invariant 2: counted spend (settled plus reserved, every state) is
    // within both budgets after the storm.
    let month = "strftime('%Y-%m', 'now')";
    let account_spend: i64 = db
        .query_row(
            &format!(
                "SELECT COALESCE(SUM(COALESCE(cost_uusd, reserved_uusd)), 0)
                 FROM ledger WHERE substr(created_at, 1, 7) = {month}"
            ),
            [],
            |r| r.get(0),
        )
        .expect("account spend");
    let project_spend: i64 = db
        .query_row(
            &format!(
                "SELECT COALESCE(SUM(COALESCE(cost_uusd, reserved_uusd)), 0)
                 FROM ledger WHERE project = 'storm'
                   AND substr(created_at, 1, 7) = {month}"
            ),
            [],
            |r| r.get(0),
        )
        .expect("project spend");
    assert!(
        account_spend <= 1_000_000,
        "invariant 2: account spend {account_spend} above budget"
    );
    assert!(
        project_spend <= 500_000,
        "invariant 2: project spend {project_spend} above budget"
    );

    // A hit is never a refusal, and every refusal was a clean 402.
    let refused = all.iter().filter(|s| s.status == 402).count();
    for sent in &all {
        if sent.status == 402 {
            assert_eq!(sent.cache, "<absent>", "a refused call has no cache header");
        }
    }
    assert!(
        refused > 0,
        "the pool is wider than the budget, so the budget must refuse some"
    );

    // Invariant 3: every hit is the stored, reusable answer for exactly its
    // request key, inside the reuse window.
    let store = dataforseo_proxy::store::Store::open(&app.store_dir.path().join("test.db"), 30)
        .expect("reopen store");
    for sent in &all {
        if sent.cache != "hit" {
            continue;
        }
        let request_body = body_for(&sent.keyword, true);
        let key = request::request_key(HostKind::Live, PATH, request_body.get(0).expect("task"));
        let stored = store
            .find_reusable(&key)
            .expect("invariant 3: a hit must have a reusable stored row");
        assert_eq!(
            body_sha(&stored.body),
            sent.body_sha,
            "invariant 3: the hit body is the stored answer"
        );
        assert_eq!(sent.status, 200, "a hit is a 200: {sent:?}");
        assert_eq!(sent.charge, "0.000000", "a hit charges nothing");
    }

    // Consistency: identical requests share one upstream answer, so every
    // caller sees a byte-identical body for the same keyword.
    let mut by_keyword: std::collections::HashMap<&str, &Sent> = std::collections::HashMap::new();
    for sent in &all {
        match by_keyword.get(sent.keyword.as_str()) {
            Some(first) => assert_eq!(
                sent.body_sha, first.body_sha,
                "keyword {:?}: all callers must see the same answer",
                sent.keyword
            ),
            None => {
                by_keyword.insert(&sent.keyword, sent);
            }
        }
    }
}
