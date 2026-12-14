# Ledger, budgets and crash recovery

Bead `dfsp-4aec5c4e` (plan §3, §6.2, §6.3, §7.1, §8.1 EC-03 to EC-06, §8.2, §8.3, §14.4; scenarios 2 and 4). This note records how a paid call moves through the ledger, what each state means, and which decisions the plan left open.

## The paid-call path

`src/http.rs` registers every paid endpoint's live route (`POST /v3/<path>`) to `live_paid_call`, and that function is the only caller of `Upstream::call_live` — there is no code path to the live host that bypasses the ledger (plan §3). The flow under a per-key single-flight lock (§6.3) is: reusable-answer lookup → **reserve** → tag → call → **store + settle**.

- **Reserve** (plan §6.3): one `BEGIN IMMEDIATE` transaction sums the month's counted spend twice — account-wide and for the project — and inserts the `reserved` row in the same transaction, so counted spend plus the new reservation cannot pass either budget when the reservation commits (§8.3 invariant 2). The month that owns the cost is the UTC calendar month of `created_at` (EC-06).
- **Tag** (plan §6.2): the caller's `tag` is dropped and replaced with `dfs-proxy:<project>:<call_id>`; the call id is UUIDv7-shaped and stored on the ledger row. Provider history returns the tag, so [reconciliation](reconciliation.md) can match a call whose response never arrived.
- **Store + settle** (plan §6.4): the response insert and the ledger settlement share one transaction on one mutexed connection. `Db` (in `src/store.rs`) is shared by `Store` and `Ledger` for exactly this purpose; `foreign_keys` is on because `responses.ledger_id` now points at a real table.

## Ledger states and counted spend

Counted spend for a month is `SUM(COALESCE(cost_uusd, reserved_uusd))` over that month's rows, every state (plan §7.1). The states mean:

| State | Cost | Counted as |
|---|---|---|
| `reserved` | NULL | the reservation in full |
| `settled` | the response's top-level `cost` | the cost, even above the reservation (EC-03) |
| `unknown` | NULL | the reservation in full — the safe direction (R2) until reconciliation corrects it |
| `refunded` | 0 | nothing (connect refused before sending, §8.2) |

A row's counted amount falls only through settlement, refund, or reconciliation (invariant 5); every writer guards `WHERE state = 'reserved'`, so a late duplicate update is a no-op rather than a double count.

**EC-03** (cost above the reservation) still settles at the cost and logs the endpoint with the words `dfs_cost_over_reservation_total` in the line. The counter itself belongs to the work that adds the metrics route; the log line is already grep-shaped for that work to count on.

**EC-04** (response is not JSON or carries no `cost`): the response is stored, marked not reusable, and the row goes `unknown`. **EC-05** (HTTP 200 with a failed task like 40501): passed through, stored, never reused, settled at the reported cost.

## Storage failure after the response arrived

If the store-and-settle transaction fails (disk full), the caller still gets the body with `X-DFS-Stored: false` (Scenario 5), and `Ledger::settle_without_response` settles the reservation in its own transaction — no amount may sit in `reserved` forever just because the body could not be kept. If even that fails the row stays `reserved` and startup conversion will treat it as a crash.

## Crash recovery and the single writer

- **Startup conversion** (plan §8.2): `convert_leftover_reservations` turns every `reserved` row into `unknown` (still counted in full) with a note. [Reconciliation](reconciliation.md) replaces `unknown` with the provider's actual cost later.
- **Exclusive lock** (plan §6.3): an advisory `flock` on `<database>.lock`, held for the process lifetime. The kernel releases it when the holder dies, so a crash never leaves a stale lock; a second process refuses to start with an explanatory error.
- **Crash points**: `crash_point(name)` exits(70) without unwinding when `DFS_TEST_CRASH_POINT` names the point. Production never sets the variable. The three points (`after_reserve`, `after_response`, `mid_settle_tx`) are exactly the steps between reserve and settle; `tests/crash.rs` kills a real server at each and proves no amount disappears.

## Schema note

Migration 0002 is the plan's §7.1 ledger table plus one additive index (`ledger_month_spend` on `created_at, project, state`) for the month-sum queries. Nothing else deviates from the plan's schema.

## Tests

| File | Proves |
|---|---|
| `src/ledger.rs` unit tests | reservation counting, both budget refusals with `resets_at`, settle over the reservation (EC-03), refund to zero, unknown in full, month binding (EC-06), startup conversion idempotence, call-id shape, lock exclusivity, one-transaction store+settle, colliding provider id |
| `tests/scenario_2.rs` | Scenario 2: ten concurrent callers, spend never above budget, 402s never reach upstream, stored answers survive an exhausted budget; EC-04 and EC-05 ledger effects |
| `tests/ledger_property.rs` | invariants 1–3 under a deterministic random concurrent storm |
| `tests/crash.rs` | Scenario 4's storage half: kill at each step between reserve and settle, restart, no amount disappears; second process refuses; marker credential never appears in logs, database, WAL or lock file |
| `tests/fake/` | the local fake upstream used by all of the above: delay, task failure, over-charge, dropped connection, costless error body, `id_list` history with tags, `user_data` with a removable `login` |
