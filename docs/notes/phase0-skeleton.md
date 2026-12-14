# Phase 0: the walking skeleton

What the first working slice does, and what it deliberately does not (plan §9 Phase 0, bead `dfsp-e96847a1`).

## What is built

One real DataForSEO request passes through every layer: HTTP surface, request key, storage, upstream call.

- **Rust crate** with `rust-toolchain.toml` (1.97.1) and a committed `Cargo.lock`. axum + reqwest (rustls) + rusqlite (bundled), per plan §6.4.
- **One route**: `POST /sandbox/v3/serp/google/organic/live/advanced`, derived from the configured endpoint list (`[[endpoint]]` in TOML, defaults carry the one Phase 0 endpoint). Every other path is refused with 403 `endpoint_not_allowed`, because the proxy must refuse every endpoint that is not in its configuration (plan §3).
- **Credential**: read once at startup from the files named by `DFS_LOGIN_FILE` and `DFS_PASSWORD_FILE`, held only in `upstream` inside a redacted `Secret` wrapper with a wiped buffer (plan §11). Missing files do not stop startup (EC-09); affected calls get 503 `credential_invalid`. No credential value reaches a log, an error body or an argument list.
- **Request key** (plan §7.3): SHA-256 over host kind, endpoint path and the canonical JSON of the single task — object keys sorted, numbers compared by value (`1`, `1.0`, `1e1` collapse), `keywords`/`targets` arrays sorted, every other array kept in order, `tag` removed from the task only (a nested `tag` field still counts). Canonical form is exercised by unit tests, including the two traps: reordered keys and reordered `keywords`.
- **Storage**: migration `0001_responses.sql` creates the `responses` table exactly as plan §7.1 defines it (including the forward reference to `ledger(id)`, which stays NULL for sandbox rows, EC-14), tracked in `PRAGMA user_version`; the binary refuses a database newer than it knows. Bodies are stored gzip-compressed with the SHA-256 of the original bytes; a hit is served only after the served bytes verify against that hash.
- **Hit/miss**: `X-DFS-Cache: miss|hit`, plus `X-DFS-Called-At` and `X-DFS-Stored`. A response is reusable only when top-level and first-task `status_code` are both `20000`; the sandbox's `40501`-inside-HTTP-200 answers are stored but never reused (plan §3, EC-05). Future-dated stored rows are not reusable (EC-07).
- **Proxy errors** follow §14.4: `{"error":{"code",…}}` with `X-DFS-Proxy-Error`. Refused bodies: not JSON / not a one-task array (`invalid_body`, `one_task_required`), `postback_url`/`pingback_url` (`callback_not_allowed`), project names not matching `[a-z0-9][a-z0-9._-]{0,63}` or `external` (`invalid_project`), missing Basic username (`project_required`), bodies over 1 MiB (`body_too_large`).

## Module layout

`src/` follows the plan §6.1 module table one file per module — `config`, `request`, `ledger`, `store`, `upstream`, `reconcile`, `backup`, `http` — so later beads own their files without moving anything. `ledger.rs`, `reconcile.rs` and `backup.rs` are documented placeholders in Phase 0; no ledger logic exists yet.

## What is NOT built yet (deliberate)

Budgets and the ledger, the live (`/v3/…`) routes, other sandbox endpoints, reconciliation, backup and restore, import, metrics, deployment. Phase 0 makes only sandbox calls, which cost nothing and write no ledger row.

## How it is proven

- `tests/skeleton_replay.rs` — a fake sandbox behind the real server: first call is a miss with exactly one upstream request, the reordered-key request is a byte-identical hit, a different tag still hits, a different task pays a second upstream request, and a `40501` task is stored but never reused.
- `tests/request_checks.rs` — the refusal surface (400/401/403/413/502/503 with §14.4 codes) and `/health`, `/ready`.
- `scripts/smoke-sandbox.sh` — the Phase 0 exit criterion: builds, starts the binary on an ephemeral port, sends the same request twice with keys reordered, prints `miss` then `hit` and equal SHA-256 hashes, exits non-zero otherwise. It retries only connection failures (curl exit 7, or the proxy's `upstream_unreachable`/`upstream_timeout` reply, because the sandbox drops about one connection in four — docs/research/dataforseo-api.md). Run it with `dfs-dev-run bash scripts/smoke-sandbox.sh`; sandbox calls only.
- `scripts/gate.sh` — fmt, clippy (`-D warnings`), tests, `check-public.sh`; no DataForSEO network.

## Decisions taken inside plan boundaries

- The reuse-window age check lives in `store` and compares stored RFC 3339 UTC times, per EC-07; the window comes from `[reuse] default_days` (default 30).
- `[[endpoint]] max_cost_usd` is validated as a decimal string in Phase 0 but not converted; integer micro-dollar conversion arrives with the budget work (plan §6.4). No `f64` money anywhere.
- `upstream.sandbox_base` is configuration (default the real sandbox host) so integration tests can point at a local fake; production keeps the fixed host. The endpoint list stays exact-match, so the proxy cannot be turned into a relay (plan §11).
- Proxy errors distinguish connection refused (502 `upstream_unreachable`) from timeout (504 `upstream_timeout`); ledger effects for failed upstream calls belong to the ledger bead.
