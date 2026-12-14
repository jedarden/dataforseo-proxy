# Reconciliation and the credential watch

Plan §6.2, §10.3, scenario 4 and EC-09. Code: `src/reconcile.rs`; tests: `tests/scenario_4.rs`, `tests/credential.rs`.

## When it runs

At startup, every 6 hours, and when the credential files change. It runs beside the server, so requests are served meanwhile. A failed run is retried after 10 minutes. It does not run while the credential is missing or rejected. Each run logs one line with what it changed.

## What a run reads

The last 35 days from the SERP, keyword-data and Labs `id_list` endpoints (free), 1,000 rows a page, 6 seconds apart. The end time is 10 seconds in the past, because `id_list` rejects future times.

DataForSEO offers request details, and so the `tag`, only for about the last month. The window is therefore read in two slices: days 0 to 28 with metadata, days 28 to 35 without. In the older slice calls match by task id only.

## What it changes

All reads must succeed first; then everything is applied in one transaction. A run over the same history changes nothing.

| Provider call | Ledger effect |
|---|---|
| matches a row by tag, then task id | cost and state corrected if they differ or are unknown |
| matches a `reserved` row | nothing: the call is still in flight |
| our tag, no row (after a restore) | inserted under the tag's project |
| anything else | inserted under `external`, which counts against the account budget |

An `unknown` row that no call matches is set to $0, noted `not_found_at_provider`, once it is 24 hours old. Rows older than the window are left as they are.

## Limits

- A crash seconds before a restart is not yet visible to the startup run. The row keeps counting in full until the next run.
- Recovered and `external` rows carry the family (`/v3/serp`, …) as their endpoint and no request key. The month of the provider's time owns the cost.
- After a restore, a tagged call older than 28 days comes back as `external`: the account total is right, the project total is not.

## Credential (EC-09)

The two credential files are re-read every 30 seconds. The free `user_data` call tests the credential when they change and every 5 minutes. A missing credential, or an HTTP 401 from any upstream call, makes paid calls answer 503 `credential_invalid` before anything is reserved or sent. Stored answers keep working. A changed credential is tried at once. A network failure leaves the state as it was.

The `dfs_credential_ok` metric and `/v1/status` belong to the HTTP routes work; `Upstream::credential_ok` is the value they report.
