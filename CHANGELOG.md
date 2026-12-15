# Changelog

All notable changes to this project are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions are
semver, and a change that breaks the §14 API is a major version (plan
§13.1). The image `ronaldraygun/dataforseo-proxy:<VERSION>` is built when
`VERSION` changes; `dataforseo-proxy --version` and `GET /v1/status`
report the same value.

## [0.1.1] - 2026-12-15

### Fixed

- **Restart with a backup in the bucket** (EC-13, found by the Phase 1
  live verification): startup restored the newest snapshot whenever one
  existed, even over a healthy database, so the first restart after a
  verified backup exited with `refusing to overwrite the existing file`
  and never came up. A healthy database is now an ordinary start; restore
  happens only for a missing or corrupt database. Regression test:
  `a_restart_with_database_and_snapshot_starts_normally`.

## [0.1.0] - 2026-12-14

First release: the Phase 0 walking skeleton and the Phase 1 service
(plan §9), with live verification recorded in
`docs/notes/live-verification.md`.

### Added

- **Proxied calls** (§14.1): `POST /v3/<endpoint>` and
  `GET /v3/appendix/user_data` with the DataForSEO path and body shape;
  `POST /sandbox/v3/…` against the sandbox at no cost; `X-DFS-Max-Age`
  narrows or widens the reuse window for one call, `0` forces a new paid
  call; the `X-DFS-Cache`, `X-DFS-Called-At`, `X-DFS-Charge-USD`,
  `X-DFS-Budget-Remaining-USD` and `X-DFS-Stored` headers on every
  answer.
- **Reuse** (§7.3): SHA-256 request keys over host kind, endpoint and
  canonical task JSON; only responses whose top-level and task
  `status_code` are both `20000` are reusable.
- **Ledger and budgets** (§3, §7.1): a reservation before every paid
  request, settlement from the response's top-level `cost`, account and
  per-project monthly budgets in integer micro-dollars, crash recovery
  (leftover reservations become `unknown` and still count).
- **Import** (§13.2): `POST /v1/import` for saved `*.json.gz` responses
  while `import.enabled = true`; re-running is safe (provider task id is
  unique).
- **Reconciliation** (§6.2): at startup and every 6 hours, provider
  history corrects the ledger's costs, restores spend after a database
  loss, and counts calls that bypassed the proxy under project
  `external`.
- **Backup and restore** (§13.3): 6-hourly snapshots to an S3-compatible
  bucket with download-verification, retention of 28 six-hourly and 12
  monthly copies, automatic restore on a missing database (EC-13), and
  `dataforseo-proxy restore --to PATH`.
- **Operations surface** (§14.2): `/v1/spend`, `/v1/responses`,
  `/v1/responses/{id}`, `/v1/status`; `/health`, `/ready`, `/metrics`
  for Prometheus.
- **Credential handling** (§11, EC-09): login and password read from
  files named by `DFS_LOGIN_FILE` and `DFS_PASSWORD_FILE`, re-read every
  30 s; the service starts and serves stored answers without them.
- **Storage** (§7.2): SQLite with WAL, one write connection, responses
  as gzip BLOBs, forward-only migrations in `migrations/`.
- **Container image** (§13.1): multi-stage build, non-root uid 1000,
  read-only root filesystem with a writable `/data`; the reported version
  is checked against the `VERSION` file at build time.
  `deploy/example/` holds the generic manifests.
- **Live verification** (§9 Phase 1): `scripts/smoke-live.sh` proves the
  deployed service end to end (sandbox and live reuse, §14.1 headers,
  the ledger moving by exactly the charge) and is safe to re-run — one
  paid request at most, only when the answer is not yet stored. The
  recorded run and the operator's rotation runbook live in
  `docs/notes/live-verification.md` and `docs/notes/rotate-credentials.md`.

[0.1.0]: https://git.ardenone.com/jedarden/dataforseo-proxy
