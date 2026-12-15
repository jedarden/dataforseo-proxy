# dataforseo-proxy

A small self-hosted gateway for the [DataForSEO](https://dataforseo.com) API. It is meant for several scripts or agents sharing one paid account.

- **Never pay twice.** An identical request inside the reuse window is answered from storage for $0.
- **A hard monthly budget.** One for the account and one per project, checked before each paid call.
- **Every response is kept.** Read it again later, with the date it was bought and what it cost.
- **One place for the credential.** Callers never see the API password.

Existing DataForSEO clients change only the base URL, and use a project name as the username.

## Status

**The walking skeleton plus configuration, request validation, the ledger, reuse, reconciliation and backup are in.**

- The §14.2 proxy endpoints are served: `GET /v1/spend?month=YYYY-MM` reports the month's account and per-project spend, budgets, hits and money saved — the same arithmetic the ledger checks budgets with; `GET /v1/responses` (filter by `project`, `endpoint`, `since`, page with `limit` ≤ 200 and `before`) and `GET /v1/responses/{id}` read stored answers; `GET /v1/status` shows version, credential state, last reconciliation, last verified backup and database size; `/health`, `/ready` and `/metrics` report the §13.3 signals (`dfs_credential_ok`, `dfs_backup_verified_timestamp`, `dfs_reconcile_last_success_timestamp`, `dfs_db_bytes`, `dfs_cost_over_reservation_total`, and the spend and budget gauges the alerts compute from). `/ready` stays 200 while the credential is rejected (EC-09) — stored answers keep working.
- `POST /v1/import` stores a saved `{called_at_utc, endpoint, request, response}` record so old answers keep answering. It exists **only** while the proxy runs with `[import] enabled = true`; with the default configuration the route answers 404 (plan §11). `scripts/import.sh URL DIR` posts a directory of saved `*.json.gz` files, one at a time, and is safe to re-run. Imported rows cost nothing new; their original cost arrives through reconciliation ([usage guide](docs/notes/usage.md)).

- The configured endpoint list (§13.1 of [the plan](docs/plan/plan.md)) is registered as exact-match routes: `POST /sandbox/v3/<endpoint>` forwards to the sandbox at no cost, stores the exact response body in SQLite, and replays it when the same request comes again (`X-DFS-Cache: miss` then `hit`). `GET /v3/appendix/user_data` (and its `/sandbox` twin) is forwarded with `login` removed and never stored.
- Live paid routes (`POST /v3/<endpoint>`) are served through the ledger, and only through it: the proxy looks for a reusable stored answer first, then reserves against the account and project budgets in one `BEGIN IMMEDIATE` transaction, replaces the caller's task `tag` with `dfs-proxy:<project>:<call_id>`, calls upstream, and stores the response and settles the reservation in one transaction. A call that would pass either budget is refused with 402 `budget_exceeded` and never reaches upstream. An identical request arriving together shares the first caller's paid call (per-key single-flight).
- Every answer carries the §14.1 headers: `X-DFS-Cache` (`hit`, `miss` or `bypass`), `X-DFS-Called-At`, `X-DFS-Charge-USD`, `X-DFS-Budget-Remaining-USD` and `X-DFS-Stored`. `X-DFS-Max-Age: <seconds>` narrows or widens the reuse window for one call; `0` forces a fresh call (stored beside the old answer).
- An upstream call runs detached from the caller's connection: a caller that disconnects does not stop the proxy from finishing the call, storing the answer and settling (EC-08). At most 10 upstream calls run at once; more queue for up to 60 s and then get 503 `busy` (§12).
- When storage fails after a paid response, the caller still gets the body with `X-DFS-Stored: false`; further paid calls are refused with 503 `storage_unavailable` until a write succeeds again, and stored answers keep working throughout. A failed 16 MiB probe at startup starts the same refusal (EC-12).
- A kill between reserve and settle loses nothing: leftover reservations become `unknown` at startup and count in full until reconciliation corrects them; a second process on the same database refuses to start (exclusive lock). `tests/crash.rs` proves both.
- Configuration is TOML (`deploy/example/config.toml`) with `DFS_*` overrides; unknown keys and invalid values stop startup with the key name. `check-config` prints the effective configuration.
- Money is integer micro-dollars parsed from the JSON number's text and rounded up (plan §6.4).

- The ledger is reconciled with DataForSEO's own call history at startup and every 6 hours, so crashed calls get their real cost and spending that bypassed the proxy counts against the account budget. A missing or rejected credential refuses paid calls, and rotated credential files are picked up without a restart ([notes](docs/notes/reconciliation.md)).
- The database is backed up automatically: five minutes after start and then every 6 hours, an SQLite online backup is integrity-checked, gzipped and uploaded to an S3-compatible bucket, downloaded again and verified by opening it and comparing row counts — only then does `dfs_backup_verified_timestamp` move. Snapshots are pruned to 28 six-hourly and 12 monthly copies; the newest is never removed. On startup a missing or corrupt database is restored from the newest snapshot; an empty bucket starts empty, and an unreachable bucket stops startup with exit 1 rather than forget the month's spend. `dataforseo-proxy restore --to PATH` does it by hand and refuses to overwrite. Bucket signing files are named by `DFS_S3_ACCESS_KEY_FILE` and `DFS_S3_SECRET_KEY_FILE` ([notes](docs/notes/backup-and-restore.md)).

Deployment comes with later phases (§9 of [the plan](docs/plan/plan.md)).

### Container

The image builds multi-stage from this repository (plan §13.1):

```bash
docker build --build-arg VERSION="$(cat VERSION)" \
  -t ronaldraygun/dataforseo-proxy:"$(cat VERSION)" .
```

It runs non-root (uid 1000) on a read-only root filesystem with only
`/data` writable, starts without a credential (`/ready` stays 200 and
paid calls answer `503 credential_invalid` until the files appear), and
reports its `VERSION` from `--version` and `/v1/status`. The generic
deployment manifests are in [deploy/example/](deploy/example/); the build
and the runtime contract are described in
[docs/notes/container-image.md](docs/notes/container-image.md).

### Try it

You need DataForSEO credentials in two files, named by `DFS_LOGIN_FILE` and `DFS_PASSWORD_FILE`. The sandbox is free, so trying it costs nothing:

```bash
# On the maintainer's development host, dfs-dev-run supplies both files.
dfs-dev-run bash scripts/smoke-sandbox.sh   # builds, starts, expects miss then hit

dfs-dev-run target/debug/dataforseo-proxy serve --db ./local.db
# in another shell, with the same credential files set:
curl -u 'example-project:' -H 'Content-Type: application/json' \
  --data '{"tasks":[{"keyword":"example keyword","location_code":2840,"language_code":"en","depth":10}]}' \
  http://127.0.0.1:8080/sandbox/v3/serp/google/organic/live/advanced
```

The project name is the Basic username; any password is ignored. Every other path is refused (403 `endpoint_not_allowed`).

Against the deployed service, `scripts/smoke-live.sh <base-url>` proves the
same reuse end to end and is safe to re-run; the recorded acceptance run is
[docs/notes/live-verification.md](docs/notes/live-verification.md).

## Documentation

| Where | What |
|---|---|
| [docs/plan/plan.md](docs/plan/plan.md) | Complete plan: behavior, data model, API, phases |
| [docs/notes/](docs/notes/README.md) | Decisions, reviews and operating notes |
| [docs/research/](docs/research/README.md) | What we measured about the DataForSEO API |
| [AGENTS.md](AGENTS.md) | Rules for contributors and coding agents |

## Not affiliated

This is an independent project. It is not made or endorsed by DataForSEO. You need your own account, and your use of the API stays subject to DataForSEO's terms. Run it on a private network only; it is not built to face the internet.

## License

[MIT](LICENSE)
