# dataforseo-proxy

> A small self-hosted gateway for the DataForSEO API that never pays twice for the same answer and stops spending at a fixed budget.

**Type:** Greenfield
**Status:** Planned. No code exists yet.
**Last updated:** 2026-12-14

**Reading guide.** Every bead: §3, §6.3, §8.3. Phase 0: §6, §9 Phase 0, §10.3. Storage and budget beads: §7, §8, §14.4. HTTP beads: §14. Infrastructure beads: §11, §13.

---

## 1. Mission & North Star

**North Star:** Success is when several projects share one DataForSEO account, an identical request inside its reuse window costs $0, total spend cannot pass the configured monthly budget, and every paid response can be read again later.

**Background.** DataForSEO charges per request. Automated callers repeat requests, run in loops, and keep their own partial logs. A client library can cap and cache for one checkout of one project, but each copy has its own cap and its own cache, and any script can bypass it. One service holding the only credential fixes all three problems.

## 2. Non-Goals (Explicit Scope Boundaries)

- **General API gateway.** Only DataForSEO. Generic proxies already exist, and the useful behavior here depends on DataForSEO's response format and prices.
- **Queued (`task_post`) endpoints. Held.** The standard queue is cheaper than live calls, but it needs task tracking across hours. Entry gate: Phase 2 is accepted and measured live-SERP spend justifies it.
- **Keyword analysis, scoring or reports.** Callers own meaning; the proxy owns money and storage.
- **High availability.** One replica. Budgets need one writer, and an outage delays research without losing data.
- **Public internet access.** It fronts a paid account. It must sit on a private network.
- **Strong caller authentication.** Project names are self-declared. They divide a budget among trusted callers; they are not a security boundary. The account-wide budget does not depend on them.

## 3. Hard Requirements (Non-Negotiable)

- The proxy **MUST** record a reservation in the ledger before it sends a paid request.
- The proxy **MUST NOT** send a paid request whose reservation would pass the account or project budget.
- The proxy **MUST** store every response to a paid request, whether it succeeded or failed.
- The proxy **MUST NOT** reuse a response unless both the top-level and task `status_code` are `20000`.
- The proxy **MUST NOT** write the API login or password, or any `Authorization` header, to a log, the database, a metric, an error body or an argument list.
- The proxy **MUST** refuse every endpoint that is not in its configuration.
- The repository is public. It **MUST NOT** contain credentials, real (non-sandbox) API responses, or names of keywords, domains or projects a user researches. Bead text is public too.
- **Forbidden:** GitHub Actions, Kubernetes `Job`/`CronJob`, `:latest` image tags, floating-point money in storage or comparisons.

### 3.1 Normative Language

MUST, MUST NOT, SHOULD, SHOULD NOT and MAY follow RFC 2119 when capitalized.

## 4. Glossary

- **Project** — the caller's self-declared name; a budget is tracked per project.
- **Paid request** — a request sent to an endpoint whose configured `max_cost_usd` is above zero.
- **Reservation** — a ledger row written before a paid request, holding the most it could cost.
- **Settle** — replace a reservation with the actual cost reported in the response's top-level `cost`.
- **Request key** — the hash that decides whether two requests are the same (§7.3).
- **Reuse window** — how old a stored response may be and still answer a request.
- **Sandbox** — `sandbox.dataforseo.com`: the same API and credentials, dummy data, no charge.
- **Provider history** — DataForSEO's own list of calls, from its `id_list` endpoints. Free.

## 5. Acceptance Scenarios

### Scenario 1: Repeat request is free
- **Setup:** empty store, project `demo`, $1 budget.
- **Action:** send the same live SERP request twice, with JSON keys in a different order the second time.
- **Expected / Pass:** one upstream request; the two bodies are byte-identical; the second has `X-DFS-Cache: hit` and `X-DFS-Charge-USD: 0.000000`; the ledger has one settled row.
- **Fail:** a second upstream request, or a second charge.

### Scenario 2: Budget stops a loop
- **Setup:** account budget $0.10; endpoint `max_cost_usd` $0.05; upstream reports $0.04 per call.
- **Action:** send distinct requests in a loop, 10 at a time.
- **Pass:** settled plus reserved spend never passes $0.10 at any moment; refused calls get HTTP 402 with code `budget_exceeded` and never reach upstream; repeating an earlier request still returns its stored answer.
- **Fail:** spend passes the budget, or a stored answer is refused.

### Scenario 3: Identical concurrent requests
- **Action:** 20 identical requests arrive together while upstream takes 2 s.
- **Pass:** one upstream request, 20 identical bodies, one charge. **Fail:** more than one charge.

### Scenario 4: Crash during a paid call (recovery)
- **Setup:** upstream has accepted the request; the proxy is killed before it stores the response.
- **Action:** restart.
- **Pass:** the reservation is marked `unknown` and still counts in full; reconciliation (§6.2) replaces it with the provider's actual cost; no money disappears from the ledger.
- **Fail:** the reservation is dropped, or the ledger shows less than the provider does.

### Scenario 5: Upstream or disk fails (degraded)
- **Pass:** on an upstream timeout the caller gets 504 `upstream_timeout` and the reservation stays `unknown`. If the disk is full after a paid response, the caller still gets the body with `X-DFS-Stored: false`, and further paid calls get 503 `storage_unavailable` until a write succeeds. Stored answers keep working in both cases.
- **Fail:** the proxy keeps paying for answers it cannot store.

### Scenario 6: Restore
- **Action:** delete the database and start the service.
- **Pass:** the Scenario 1 request is a hit, and month-to-date spend matches the snapshot. After reconciliation it also includes provider calls made since the snapshot.

## 6. Architecture

### 6.1 Component Overview

One Rust binary, one SQLite file.

| Module | Responsibility |
|---|---|
| `config` | Load and validate TOML; reject unknown keys |
| `request` | Check endpoint and body; compute the request key |
| `ledger` | Reservations, settlement, budgets, crash recovery |
| `store` | Save, find and list responses |
| `upstream` | The only module that holds the credential or calls DataForSEO |
| `reconcile` | Compare the ledger with provider history and balance |
| `backup` | Snapshot, upload, prune, restore |
| `http` | Routes, headers, errors, metrics |

### 6.2 Data Flow

Paid call: parse Basic username as the project → check endpoint and body → compute key → take the per-key lock → look for a reusable response → **reserve** in one transaction that checks both budgets → set the task's `tag` to `dfs-proxy:<project>:<call_id>` → call upstream in a task that survives caller disconnect → in one transaction store the response and **settle** → reply.

Reconciliation, at startup and every 6 hours: read provider history for the last 35 days from the three `id_list` endpoints (free, 1,000 rows per page). For each provider call, matched by `tag` first and provider task id second:
- a ledger row whose cost differs or is `unknown` is corrected to the provider's cost;
- a tagged call with no ledger row (after a restore) is inserted under the project named in its tag;
- any other call is inserted under project `external`, so spending that bypassed the proxy still counts against the account budget.

An `unknown` row with no matching provider call after 24 hours is set to $0 with reason `not_found_at_provider`.

**The proxy owns the `tag` field.**
**Because:** a call that crashed before its response arrived has no provider id, and the tag is the only field of ours that provider history returns; it does so for the SERP, keyword-data and Labs families. **Rejected:** matching on endpoint and time (ambiguous under concurrency). **Enforced by:** scenario 4. **Cost:** a caller's own `tag` is dropped, and the response's `data.tag` shows ours. **Revisit if:** an added endpoint family has no `tag`.

### 6.3 Concurrency / Execution Model

Tokio. One process is the only writer; a second instance on the same database **MUST** refuse to start (exclusive lock file). SQLite runs in WAL mode with one write connection behind a mutex, on blocking threads. Reservations use `BEGIN IMMEDIATE`. The per-key lock is in memory, which is sufficient with one process.

### 6.4 Technology Decisions (Why X Over Y)

**Rust, `axum` + `reqwest` (rustls) + `rusqlite` (bundled).**
**Because:** one static binary, and this is the stack the maintainer's other proxies run. **Rejected:** Python wrapper around an existing client (a heavier image, and the client's CSV ledger would still need replacing); extending a generic gateway (GET-only, in-memory caches and restart-scoped budgets do not fit a POST API with a monthly budget). **Enforced by:** `rust-toolchain.toml` and `Cargo.lock`. **Revisit if:** a dependency blocks the sandbox smoke test.

**SQLite, including response bodies as gzip BLOBs.**
**Because:** storing a response and settling its cost must be one transaction, and a single file is simple to back up. Measured SERP responses are about 12 KB compressed, so 100,000 responses are about 1.2 GB. **Rejected:** files plus a CSV ledger (two writes that can disagree); Postgres (a second service for one writer). **Enforced by:** crash tests in `tests/crash.rs`. **Revisit if:** the database passes 20 GB.

**Money is integer micro-dollars (`i64`).** **Because:** upstream costs go down to $0.00012 per row and must add up exactly. Values are parsed from the JSON number's text and rounded up. **Enforced by:** a unit test summing 10,000 values, and a lint test that rejects `f64` in `ledger`.

## 7. Data Model

### 7.1 Core Entities

```sql
CREATE TABLE ledger (
  id            INTEGER PRIMARY KEY,
  call_id       TEXT UNIQUE,            -- UUIDv7 sent in the tag; NULL for 'external'
  created_at    TEXT NOT NULL,          -- UTC RFC 3339; decides the budget month
  project       TEXT NOT NULL,
  endpoint      TEXT NOT NULL,          -- '/v3/...'
  request_key   TEXT,                   -- NULL for 'external'
  state         TEXT NOT NULL CHECK (state IN ('reserved','settled','unknown','refunded')),
  reserved_uusd INTEGER NOT NULL,
  cost_uusd     INTEGER,                -- NULL until known
  provider_id   TEXT UNIQUE,            -- DataForSEO task id
  source        TEXT NOT NULL CHECK (source IN ('proxy','external')),
  note          TEXT
);
CREATE TABLE responses (
  id            INTEGER PRIMARY KEY,
  ledger_id     INTEGER REFERENCES ledger(id),  -- NULL for sandbox and imported rows
  provider_id   TEXT UNIQUE,            -- NULL when the body has no task id
  request_key   TEXT NOT NULL,
  endpoint      TEXT NOT NULL,
  project       TEXT NOT NULL,
  request_json  TEXT NOT NULL,
  called_at     TEXT NOT NULL,
  http_status   INTEGER NOT NULL,
  reusable      INTEGER NOT NULL,       -- 1 only when both status codes are 20000
  body_gz       BLOB NOT NULL,
  body_sha256   TEXT NOT NULL
);
CREATE INDEX responses_lookup ON responses(request_key, reusable, called_at DESC);
```

Counted spend for a month is the sum of `COALESCE(cost_uusd, reserved_uusd)` over rows created in that UTC calendar month, for every state.

### 7.2 Source of Truth & Storage

The SQLite file is authoritative. DataForSEO's history is authoritative for cost whenever the two disagree. Schema changes are numbered, forward-only migrations in `migrations/`, recorded in `PRAGMA user_version`; a binary refuses a database newer than it knows. Responses are kept indefinitely; there is no automatic deletion. `dfs_db_bytes` is the growth signal, with an alert at 80% of the volume.

### 7.3 Request Key

SHA-256 of upstream host kind (`live` or `sandbox`), endpoint path and canonical JSON of the single task:
- object keys sorted; numbers compared by value;
- `keywords` and `targets` arrays sorted, because their order does not change the answer; every other array keeps its order;
- `tag` removed, because the proxy replaces it.

No other normalization: letter case and defaults stay significant. Two requests that might differ are treated as different.

## 8. Pre-Flight Safety

### 8.1 Edge Case Catalog

- **EC-01: body has zero or several tasks** — 400 `one_task_required`. One task per request keeps one key, one cost and one reservation together.
- **EC-02: task contains `postback_url` or `pingback_url`** — 400 `callback_not_allowed`; results must not be sent elsewhere.
- **EC-03: actual cost is above the reservation** — return and store the response, settle at the actual cost even if that passes the budget, count `dfs_cost_over_reservation_total`, log the endpoint.
- **EC-04: response is not JSON or has no `cost`** — store it, not reusable, ledger `unknown`.
- **EC-05: HTTP 200 with a failed task** (`40501` and similar) — pass it through, store it, never reuse it, settle at the reported cost.
- **EC-06: month changes during a call** — the month of `created_at` owns the cost.
- **EC-07: system clock moves backwards** — reuse compares stored UTC times; a response dated in the future is not reusable.
- **EC-08: caller disconnects** — the upstream call finishes and is stored.
- **EC-09: credential missing or rejected (HTTP 401)** — paid calls get 503 `credential_invalid` without trying upstream; `dfs_credential_ok` is 0. The credential files are re-read every 30 s, and tested with the free `user_data` call when they change and every 5 minutes. The service starts without them. `/ready` stays 200, so stored answers keep working.
- **EC-10: unknown project name** — accepted with the default project budget. Names must match `[a-z0-9][a-z0-9._-]{0,63}`; `external` is reserved.
- **EC-11: request asks for a fresh answer** — `X-DFS-Max-Age: 0` skips lookup, pays, and stores a new row beside the old one.
- **EC-12: restart on a nearly full disk** — if a 16 MiB test write fails, start in stored-answers-only mode.
- **EC-13: first start, or an empty volume** — if the database is missing and backup is configured, restore the newest snapshot. No snapshot in the bucket: start empty. Bucket unreachable: exit 1 and let the supervisor retry, because starting empty would forget this month's spend.
- **EC-14: sandbox calls** — stored and reusable under their own keys, with no ledger row.

### 8.2 Failure Modes & Recovery

| Failure | Detection | Recovery | Data safety |
|---|---|---|---|
| Upstream timeout (120 s) | client timeout | 504; never retried automatically | reservation counts until reconciled |
| Upstream connection refused before sending | connect error | 502; reservation set to `refunded`, cost 0 | nothing was bought |
| Process killed mid-call | `reserved` rows at startup | mark `unknown`, reconcile | full amount counted |
| Database corrupt | `PRAGMA quick_check` at startup | rename it to `corrupt-<time>.db`, then EC-13 | last snapshot plus provider history |
| Object storage unavailable | upload error | keep serving; retry next cycle | alert after 13 h |

The proxy never retries a paid request. The caller decides, because a retry can be a second charge.

### 8.3 Invariants (Must Always Hold)

1. No upstream paid request exists without an earlier committed ledger row.
2. Counted spend plus a new reservation is at or below each budget when the reservation commits.
3. A response is returned as a hit only if its key matches, it is reusable, and its age is inside the allowed window.
4. The credential exists only in `upstream` memory and its mounted files.
5. A ledger row's counted amount falls only through settlement, a connection refused before sending, or reconciliation.

### 8.4 Rollback

A release is a pinned image tag; revert the manifest commit. Migrations are additive, so the previous version can still open the database; a migration that cannot meet that rule needs its own plan change. Before any migration the binary writes `pre-migration-<version>.db` next to the database and keeps the last two.

## 9. Phasing

### Phase 0: Walking Skeleton
**Goal:** one real DataForSEO request passes through every layer.
**Delivers:** binary that injects the credential, forwards one live SERP call, stores it and replays it.
**Real dependency exercised:** DataForSEO's sandbox, with real authentication, at no cost and repeatable at will.
**Does NOT include:** budgets, reconciliation, backup, deployment.
**Exit criteria:** `scripts/smoke-sandbox.sh` starts the binary, sends the same request twice and prints `miss` then `hit` with equal body hashes.

### Phase 1: Deployed service
**Delivers:** §14 in full; ledger, budgets, reuse, reconciliation, backup and restore, import; image built by CI; running on the private network with the account's current password; agents unable to read the stored copy.
**Completion criteria (same commit):** `scripts/gate.sh` passes; scenarios 1–6 pass; `scripts/smoke-live.sh <url>` passes against the deployed service; `dfs_backup_verified_timestamp` is set from the real bucket; results recorded in `docs/notes/live-verification.md`.
**Does NOT include:** moving callers, or rotating the password.

### Phase 2: Cutover (held until Phase 1 is accepted)
**Delivers:** the operator rotates the API password and stores it where only the proxy can read it; existing saved responses are imported, then import is turned off; callers switch base URL; direct access stops working.
**Entry gate:** Phase 1 live verification is recorded. **Human step:** the rotation.
**Completion criteria:** seven days with $0 recorded under project `external`.

## 10. Testing Strategy & Quality Gates

### 10.1 Test Levels
- **Unit:** request key, money parsing, config validation, budget arithmetic.
- **Integration:** real HTTP server against a local fake DataForSEO that can delay, fail, over-charge and drop connections.
- **Crash:** `tests/crash.rs` kills the process at each step between reserve and settle.
- **Property:** random concurrent requests never break invariants 1–3.
- **Scenario:** one test per scenario in §5, named `scenario_N_*`.

### 10.2 Quality Gates (Stop-Ship)
`cargo fmt --check`, `clippy -D warnings`, all tests, and `scripts/check-public.sh` (no credentials, no non-sandbox fixtures). A release also needs the sandbox smoke test.

### 10.3 Test Oracle Access
**Oracle:** DataForSEO's sandbox for authentication, request acceptance and response shape (`scripts/smoke-sandbox.sh`). The local fake covers cost, failure and timing, which the sandbox cannot produce. Provider history is the oracle for spend: after any live test, the ledger total must equal `id_list`.

### 10.4 Inner-Loop Budget
**Per-change check:** `bash scripts/gate.sh`, 5 minutes at most, no network to DataForSEO. **Full gate:** sandbox smoke plus live smoke, per release.

## 11. Security & Threat Model

| Threat | Vector | Mitigation | Test |
|---|---|---|---|
| Runaway automation spends the balance | looped or repeated requests | account and project budgets, reuse | scenarios 2 and 3 |
| Budget split across invented project names | self-declared names | account budget applies to everyone | `account_budget_spans_projects` |
| Callers bypass the proxy | reading the credential from the secret store | secret-store policy denies agent reads; `external` spend is visible | live check records an access-denied result |
| Credential leaks | logs, errors, database | `Secret` type with a redacted `Debug`; only `upstream` holds it | test searches all logs and the database for a marker credential |
| Proxy used to reach other hosts | crafted path | fixed upstream hosts, exact-match endpoint list, redirects disabled | `path_escape_rejected` |
| Stored answers are poisoned | import route | `/v1/import` exists only while `import.enabled = true`; off by default | route-list test with the default config |
| Private research published | public repository | `check-public.sh`, sandbox-only fixtures | gate |

**Secrets:** login and password come from two files named by `DFS_LOGIN_FILE` and `DFS_PASSWORD_FILE`. They are never environment values, arguments or log fields. Any client-supplied password is ignored and never forwarded.

## 12. Performance Budgets

| Metric | Budget | Reference condition | How measured |
|---|---|---|---|
| Hit latency, p99 | 50 ms | 100,000 stored responses, 0.5 CPU | `benches/hit.rs` |
| Added latency on a miss, p99 | 25 ms | excluding upstream time | fake upstream with fixed delay |
| Memory | 256 MiB | 20 concurrent 5 MB responses | container limit in the live check |
| Concurrent upstream calls | 10, then queue up to 60 s, then 503 `busy` | — | integration test |

Throughput is not a goal: expected load is thousands of calls a month.

## 13. Operations (Deploy, Migration, Monitoring)

### 13.1 Deployment & Configuration

Deployment manifests live in the maintainer's private GitOps repository; `deploy/example/` holds a generic copy.
- One-replica `Deployment`, `Recreate` strategy, non-root, read-only root filesystem, 10 GiB volume with an explicit storage class.
- Image `ronaldraygun/dataforseo-proxy:<VERSION>`, built when `VERSION` changes. Semver; a change that breaks §14 is a major version.
- Private-network ingress only. No public route.
- Credential: secret-store path `secret/ardenone-cluster/dataforseo-proxy/api-credentials`, fields `api_login` and `api_password`, mounted as an optional volume so the service can start before it exists and rotation needs no restart. The secret sync interval is 5 minutes.

Precedence: defaults < TOML file (`--config`) < `DFS_*` environment variables. Secrets are file references only. Invalid configuration stops startup with the key name.

```toml
[budget]
account_monthly_usd = "50"
project_monthly_usd = "10"        # default for every project
[budget.projects]
# example-project = "25"

[reuse]
default_days = 30

[[endpoint]]
path = "/v3/serp/google/organic/live/advanced"
max_cost_usd = "0.05"
```

First endpoint list, all with a 30-day window. Paid, $0.15 unless noted: `serp/google/organic/live/advanced` ($0.05); `keywords_data/google_ads/search_volume/live`; and under `dataforseo_labs/google/`: `keyword_ideas/live`, `keyword_suggestions/live`, `keyword_overview/live`, `ranked_keywords/live`, `bulk_traffic_estimation/live`, `domain_rank_overview/live`. Free, never stored: `appendix/user_data`, with `login` removed from the response.

### 13.2 Migration

No earlier version exists. `scripts/import.sh URL DIR` posts saved `*.json.gz` files holding `{called_at_utc, endpoint, request, response}` to `POST /v1/import`, one at a time. It can be re-run safely: the provider task id is unique. It is a route because operators have no shell in the container. Imported rows cost nothing new; their original cost arrives through reconciliation.

### 13.3 Monitoring & Health

`/health`: process is up. `/ready`: database readable. `/metrics`: Prometheus. Alerts: credential rejected for 15 minutes; spend above 80% of the account budget; new `external` spend after cutover (a rise within the last hour, not the month-to-date level, which keeps the pre-cutover spend until the month ends); no successful reconciliation in 13 h; no verified backup in 13 h; volume above 80%.

**Backup:** 5 minutes after start and then every 6 h, SQLite online backup → integrity check → gzip → S3-compatible bucket. Keep 28 six-hourly and 12 monthly snapshots. After each upload the service downloads the newest snapshot, opens it, and compares its row counts; only then is `dfs_backup_verified_timestamp` set. Restore is automatic (EC-13); `dataforseo-proxy restore --to PATH` does it by hand and refuses to overwrite a file. Credentials for the bucket come from `DFS_S3_ACCESS_KEY_FILE` and `DFS_S3_SECRET_KEY_FILE`.

## 14. API / Interface Design

### 14.1 Proxied calls

`POST /v3/<endpoint>` (and `GET /v3/appendix/user_data`): same path and body as DataForSEO. Existing clients change the base URL and use their project name as the Basic username; any password is ignored. `POST /sandbox/v3/<endpoint>` does the same against the sandbox at no cost, stored separately.

Request header `X-DFS-Max-Age: <seconds>` narrows or widens the reuse window for one call; `0` forces a new paid call.

| Response header | Meaning |
|---|---|
| `X-DFS-Cache` | `hit`, `miss` or `bypass` |
| `X-DFS-Called-At` | when the answer was bought |
| `X-DFS-Charge-USD` | charged for this call; `0.000000` on a hit |
| `X-DFS-Budget-Remaining-USD` | lower of the project and account remainders |
| `X-DFS-Stored` | `false` only when storage failed |

Bodies are returned exactly as DataForSEO sent them, so `data.tag` shows the proxy's tag. On a hit, the body's `cost` is the original price; `X-DFS-Charge-USD` is the one to count.

### 14.2 Proxy endpoints

| Route | Returns |
|---|---|
| `GET /v1/spend?month=YYYY-MM` | account and per-project totals, budget, hits, money saved |
| `GET /v1/responses?project=&endpoint=&since=&limit=&before=` | stored responses, newest first; `limit` ≤ 200; `before` is the last id seen |
| `GET /v1/responses/{id}` | original request and body |
| `GET /v1/status` | version, credential state, last reconciliation, last verified backup, database size |
| `POST /v1/import` | only when enabled; accepts one saved response, 32 MiB at most |
| `GET /health`, `/ready`, `/metrics` | §13.3 |

### 14.3 Commands

`serve`, `restore`, `check-config`. Exit codes: 0 success, 1 failure, 2 usage or configuration.

### 14.4 Errors

`{"error":{"code":"budget_exceeded","message":"…","retryable":false}}` with header `X-DFS-Proxy-Error: <code>`, so a proxy error is never mistaken for a DataForSEO one.

| HTTP | Codes |
|---|---|
| 400 | `one_task_required`, `callback_not_allowed`, `invalid_body`, `invalid_project`, `invalid_max_age` |
| 401 | `project_required` |
| 402 | `budget_exceeded` (says which budget and when it resets) |
| 403 | `endpoint_not_allowed` |
| 404 | `not_found` |
| 413 | `body_too_large` (1 MiB) |
| 502 / 504 | `upstream_unreachable`, `upstream_too_large` (over 32 MiB; ledger `unknown`) / `upstream_timeout` |
| 503 | `credential_invalid`, `storage_unavailable`, `busy` |

## 15. Risk Register & Plan B

| # | Risk | Likelihood | Impact | Mitigation |
|---|---|---|---|---|
| R1 | Reuse returns stale data to a caller measuring change | Medium | Wrong conclusions | `X-DFS-Max-Age`, `X-DFS-Called-At` on every answer |
| R2 | Provider history is late, so `unknown` rows overstate spend | Medium | Budget closes early | overstating is the safe direction; corrected every 6 h |
| R3 | Database loss | Low | Answers bought again | 6-hourly snapshots; costs recovered from provider history |
| R4 | DataForSEO changes prices | Medium | Reservation too low | EC-03 metric; `max_cost_usd` is configuration |
| R5 | Snapshots share a failure domain with the service | Medium | Both lost together | keep the bucket on separate storage; document what an off-site copy needs |

**Plan B:** if provider history proves unreliable for reconciliation, compare the account balance from `user_data` between two points in time. That detects missing spend but cannot name the call.

## 16. Open Questions

None block Phases 0 or 1.

1. **Should budgets be higher than $50 account / $10 project a month?** Owner: operator. Resolve by: Phase 2. Recommendation: keep them until a month of real use is recorded. Configuration only.
2. **Is the cheaper queued SERP endpoint worth adding?** Owner: operator. Resolve by: after Phase 2, from measured spend. Default: no.
3. **Where do the details `/v1/spend`, `/v1/import` and the `/v1` routes need live that the plan does not name?** Added 2026-12-14 while building the §14.2 routes. Three silences had to be resolved to ship the specified behavior: (a) §7.1 has no storage for reuse events, so migration 0003 adds a small `hits` table (one row per served hit: time, project, saved amount) — the only way `/v1/spend` can report month-scoped "hits, money saved" across restarts; (b) the saved import record names no project, so `/v1/import` takes an optional `project` field and defaults to `external`, the name reconciliation uses for spend that arrived outside the proxy (§6.2); (c) bad query parameters on the `/v1` routes answer 400 `invalid_parameter`, a code the §14.4 table does not list (it covers proxied calls). Owner: operator. Resolve by: Phase 1 review. None of the three changes budget or reuse behavior.
4. **`--version` is not in the §14.3 command table.** Added 2026-12-14 while building the image (§13.1): the container bead requires the version to be reportable by `--version` as well as `/v1/status`, so the binary prints `dataforseo-proxy <semver>` and exits 0, and the Dockerfile fails the build if that value is not the `VERSION` file's contents — keeping the image tag, the binary flag and the status route on one version. Owner: operator. Resolve by: Phase 1 review. No budget or reuse behavior changes.

## 17. Revision History

| Date | Change | Author |
|---|---|---|
| 2026-12-14 | First plan. | jedarden |
