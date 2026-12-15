# Usage

How callers use the proxy, how an operator reads spend and stored answers,
and how saved responses are imported (plan §13.2, §13.3, §14.2).

## Pointing an existing client at the proxy

An existing DataForSEO client changes **two** things and nothing else:

1. The base URL: `https://api.dataforseo.com` → the proxy's address, e.g.
   `http://dataforseo-proxy.internal:8080`.
2. The Basic **username** is now the *project name* — the caller's
   self-declared name that divides the budget (plan §4). Any **password** is
   accepted and ignored; the proxy is the only holder of the real credential
   (plan §11).

Everything else — paths, request bodies, response bodies — is exactly what
DataForSEO sends:

```bash
curl -sS http://dataforseo-proxy.internal:8080/v3/serp/google/organic/live/advanced \
  -u 'example-project:' \
  -H 'Content-Type: application/json' \
  -d '[{"keyword":"example keyword","location_code":2840,"language_code":"en","depth":10}]'
```

The password field may stay empty as above; a client that insists on sending
one may send any string — it is discarded unread (plan §11).

The first call buys and stores the answer; a repeat inside the reuse window
(default 30 days, `reuse.default_days`) returns the stored body with
`X-DFS-Charge-USD: 0.000000`. Use `POST /sandbox/v3/…` for the sandbox host
(dummy data, never charged, stored separately). The free
`GET /v3/appendix/user_data` is forwarded without storing, with `login`
removed from the response (plan §13.1).

### Response headers (plan §14.1)

| Header | Meaning |
|---|---|
| `X-DFS-Cache` | `hit`, `miss` or `bypass` |
| `X-DFS-Called-At` | when the answer was bought |
| `X-DFS-Charge-USD` | charged for this call; `0.000000` on a hit |
| `X-DFS-Budget-Remaining-USD` | lower of the project and account remainders |
| `X-DFS-Stored` | `false` only when storage failed |

Send `X-DFS-Max-Age: <seconds>` to narrow or widen the reuse window for one
call; `0` forces a fresh paid call (EC-11). On a hit, the body's own `cost`
is the original price — count `X-DFS-Charge-USD` instead.

### Errors

Proxy errors carry `X-DFS-Proxy-Error: <code>` and a JSON body
`{"error":{"code":…,"message":…,"retryable":false}}` (plan §14.4), so a
proxy refusal is never mistaken for a DataForSEO answer. The codes the
`/v1` routes add for bad query parameters: `invalid_parameter`.

## Spend, stored responses and status

These routes serve operators on the private network; no Basic username is
needed. Money values are exact: `*_uusd` is integer micro-dollars, `*_usd`
the same amount as a fixed six-decimal string.

```bash
# Account and per-project totals for a month, with budget, hits and money
# saved. The totals are the ledger's own arithmetic (plan §7.1).
curl -sS "http://dataforseo-proxy.internal:8080/v1/spend"
curl -sS "http://dataforseo-proxy.internal:8080/v1/spend?month=2026-11"

# Stored responses, newest first. Filters: project, endpoint, since
# (a date or RFC 3339 timestamp), limit (≤ 200, default 50), and before
# (the last id seen, for paging).
curl -sS "http://dataforseo-proxy.internal:8080/v1/responses?project=example-project&limit=10"
curl -sS "http://dataforseo-proxy.internal:8080/v1/responses?limit=1&before=42"

# One stored response: its metadata, the original request and the body.
curl -sS "http://dataforseo-proxy.internal:8080/v1/responses/42"

# Version, credential state, last successful reconciliation, last verified
# backup, database size. `credential` is "ok", "rejected" or "missing".
curl -sS "http://dataforseo-proxy.internal:8080/v1/status"

# Health (process up), readiness (database readable), Prometheus metrics.
curl -sS "http://dataforseo-proxy.internal:8080/health"
curl -sS "http://dataforseo-proxy.internal:8080/ready"
curl -sS "http://dataforseo-proxy.internal:8080/metrics"
```

`/ready` stays 200 while the credential is missing or rejected (EC-09):
stored answers keep working, only paid calls are refused.

### Metrics (plan §13.3, §7.2, §8.1)

| Metric | Meaning |
|---|---|
| `dfs_credential_ok` | 1 when the credential is loaded and accepted (EC-09) |
| `dfs_backup_verified_timestamp` | last verified backup, Unix seconds; 0 = never |
| `dfs_reconcile_last_success_timestamp` | last successful reconciliation; 0 = never |
| `dfs_db_bytes` | database plus WAL bytes (growth signal, §7.2) |
| `dfs_cost_over_reservation_total` | responses whose cost passed their reservation (EC-03) |
| `dfs_account_month_spend_uusd` / `dfs_account_monthly_budget_uusd` | the 80 %-of-account-budget alert |
| `dfs_project_month_spend_uusd{project=…}` / `dfs_project_monthly_budget_uusd{project=…}` | per-project spend and budget; new spend with `project="external"` is the post-cutover alert |

The plan's §13.3 alerts (credential rejected 15 min; spend above 80 % of the
account budget; new `external` spend after cutover; no reconciliation in
13 h; no verified backup in 13 h; volume above 80 %) are all computable from
these series.

The `external` alert compares the gauge with its value one hour earlier. A
level test (`> 0`) would fire on pre-cutover spend until the month ends, and
`increase()` misses the first spend of a month, because no `external` series
exists until there is a row for it. So a missing earlier sample counts as 0
when `dfs_account_month_spend_uusd` shows the proxy was scraped then.

## Importing saved responses (plan §13.2)

`POST /v1/import` stores one saved response so old answers keep answering.
The route **exists only while the proxy runs with `import.enabled = true`** —
with the default configuration it answers 404 (plan §11: stored answers
cannot be poisoned through a route that is not there). Turn it on for the
migration, and off again afterwards.

The body is one saved record, at most 32 MiB, plain or gzipped:

```json
{
  "called_at_utc": "2026-11-30T12:00:00Z",
  "endpoint": "/v3/serp/google/organic/live/advanced",
  "request": [{"keyword":"example keyword","location_code":2840}],
  "response": { "status_code": 20000, "cost": 0.04, "tasks": [ … ] },
  "project": "example-project"
}
```

- `endpoint` must be a configured paid endpoint.
- `request` is one task object, or the single-element array that was sent.
- `project` is optional; it defaults to `external`, the name reconciliation
  also uses for spend that arrived outside the proxy (plan §6.2).
- An answer is reused only when both status codes are `20000`, exactly as for
  live answers.

`scripts/import.sh URL DIR` posts every `*.json.gz` in `DIR`, one at a time:

```bash
scripts/import.sh http://dataforseo-proxy.internal:8080 ./saved-2026-11/
```

It is safe to re-run: a response already stored — by provider task id or by
identical bytes — is skipped (`"status":"already_imported"`). Imported rows
carry no ledger row (plan §7.1); their original cost arrives through
reconciliation (plan §6.2), so `/v1/spend` stays true to the provider.
