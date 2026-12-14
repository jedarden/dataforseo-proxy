# Configuration, endpoint list and request validation

Bead `dfsp-76f9e626` (plan §13.1, §7.3, §8.1 EC-01/EC-02/EC-10, §14.4). This note records what the configuration surface is, what is deliberately refused, and where the money type lives.

## Configuration surface

Precedence is defaults < TOML file (`--config`) < `DFS_*` environment variables < command-line flags (plan §13.1). An unknown TOML key fails at parse time with the key name (`deny_unknown_fields` on every section). An invalid **value** — a budget amount that is not a plain decimal, an endpoint path that could weaken exact matching, a project name that violates EC-10 — fails validation with the offending key spelled out. An invalid `DFS_*` value fails the same way; configuration must stop startup, not warn and continue.

| Key | Default | Notes |
|---|---|---|
| `server.bind` | `0.0.0.0:8080` | also `--bind`, `DFS_BIND` |
| `budget.account_monthly_usd` | `"50"` | also `DFS_ACCOUNT_MONTHLY_USD` |
| `budget.project_monthly_usd` | `"10"` | default for every project; also `DFS_PROJECT_MONTHLY_USD` |
| `budget.projects.<name>` | — | per-project override; names follow EC-10, `external` rejected |
| `reuse.default_days` | `30` | also `DFS_REUSE_DAYS` |
| `upstream.sandbox_base` | `https://sandbox.dataforseo.com` | overridable so tests use a local fake |
| `upstream.live_base` | `https://api.dataforseo.com` | added by this bead (see below) |
| `[[endpoint]] path, max_cost_usd` | §13.1 list | `max_cost_usd = "0"` marks the endpoint free |

`upstream.live_base` is not named in the plan's example TOML. It was added for symmetry with `sandbox_base`, which Phase 0 already used for the same reason: tests point both upstream hosts at a local fake, and production keeps both defaults. Noted on the bead; it changes no production behavior.

The first endpoint list is the plan's: eight paid endpoints (SERP organic advanced at $0.05; keywords-data search volume and six Labs endpoints at $0.15) plus the free `appendix/user_data`. A TOML `[[endpoint]]` list **replaces** the defaults rather than merging with them.

Endpoint paths are validated to a plain form — lowercase letters, digits and `/ _ . -`, no dot segments, no doubled slashes, no trailing slash — so a misconfigured route can never weaken the exact-match guarantee (plan §3, §11).

## Exact-match routing

Every configured endpoint is registered twice: `/v3/<path>` (live) and `/sandbox/v3/<path>` (sandbox). Nothing else matches; the fallback refuses with 403 `endpoint_not_allowed`. `tests/path_escape_rejected.rs` proves the crafted-path cases (dot segments, encoded separators, doubled slashes, wrong case, stray bytes) all land there without reaching upstream.

Two deliberate refusals, not omissions:

- **Live paid routes refuse** (403 `endpoint_not_allowed`) until the ledger bead turns them on. Plan §3 requires a committed ledger reservation before any paid request; without the ledger there is no way to write one, so this build has no code path that sends a live paid request. The ledger bead's own description says live paid routes are "turned on through this path only". *(Landed since: live paid routes are now served through the ledger — see [ledger-and-budgets.md](ledger-and-budgets.md).)*
- **Free endpoints never store or charge.** `GET /v3/appendix/user_data` (and `/sandbox/v3/appendix/user_data`) forwards with the injected credential, removes `login` from the response wherever it appears (plan §13.1), and writes no row. Since `max_cost_usd = "0"` is not a paid request, no reservation is needed. The `X-DFS-*` response headers are left off free responses; the reuse bead owns those headers.

## Money

`src/money.rs` — a new module, one file per module per plan §6.1's pattern. The plan's module table does not name a money module, but §6.4 defines the type (integer micro-dollars, parsed from the JSON number's text, rounded up) and the rule (no `f64` in `ledger`); giving it its own file keeps `ledger.rs` for the ledger bead's reservation logic and lets `config` use it too. Noted on the bead.

- `MicroUsd::from_json_number_text` parses full JSON-number grammar (exponents included) with integer arithmetic and rounds **up**, so a parsed cost never understates the provider's charge.
- `MicroUsd::from_config_decimal` is the stricter configuration grammar: plain decimal, at most six fractional digits, exact — an operator states a maximum cost, and rounding it would hide the intent.
- Numbers with more than 38 significant digits are refused, not truncated.
- `X-DFS-Charge-USD` formatting (`to_usd_string`) is fixed six decimals, per plan §14.1.
- Enforcement lives in `tests/money.rs`: 10,000 costs summed exactly, 10,000 finer-than-micro values rounding up, and a lint test that fails if `src/ledger.rs` ever contains `f64` or `f32`.

## Error bodies

Every 4xx this layer produces — `one_task_required`, `callback_not_allowed`, `invalid_body`, `invalid_project`, `project_required`, `endpoint_not_allowed`, `body_too_large` — carries the §14.4 body (`error.code`, `error.message`, `retryable: false`) and the `X-DFS-Proxy-Error` header with the code, asserted per code by `tests/request_checks.rs::every_4xx_error_has_the_proxy_shape`. Of the remaining §14.4 codes, `invalid_max_age` arrived with the reuse bead (`tests/max_age.rs`) and `budget_exceeded` with the ledger bead; `not_found` is still owed to the routes bead.

## What still isn't here

Budget enforcement, reservations, the ledger, `X-DFS-Max-Age`, concurrency limits, `X-DFS-Budget-Remaining-USD` — delivered by the ledger and reuse beads (see [ledger-and-budgets.md](ledger-and-budgets.md) and [reuse-and-storage.md](reuse-and-storage.md)). `check-config` prints the budget section and endpoint list so operators can confirm a file before deploying it; the per-call budget check arrives with the ledger.
