# Reuse, single-flight and storage-failure behavior

Bead `dfsp-8f543c50` (plan §6.2, §6.3, §8.1 EC-07/EC-08/EC-11/EC-12/EC-14, §12, §14.1; scenarios 1, 3 and 5). This note records how a request finds its stored answer, how identical callers share one paid call, and what happens when storage or the caller goes away.

## Reuse by key, flag and age

`Store::find_reusable_in_window` (in `src/store.rs`) serves the newest row for the request key where `reusable = 1` and the age is inside the window. The reusable flag is set only when the top-level and first-task `status_code` are both `20000` (plan §3, EC-05), so failed upstream tasks are stored forever but never served. Age compares stored UTC times (EC-07), so a row dated in the future is never reusable, and served bytes are verified against the stored SHA-256 before a hit is returned.

`X-DFS-Max-Age: <seconds>` (§14.1, EC-11) overrides the configured window for one call — smaller narrows it, larger widens it. `0` skips the lookup entirely: the call pays and its answer is stored **beside** the older rows, so both rows are kept and a later caller without the header gets the newest one. An unparsable value is 400 `invalid_max_age`. The header works the same on the sandbox routes (EC-14), where a forced fresh call is free.

`X-DFS-Cache` is `hit` when a stored answer was served, `bypass` when the lookup was skipped by `Max-Age: 0`, and `miss` when the lookup ran and found nothing inside the window.

## Single-flight and the surviving upstream call

Every paid route serializes on an in-memory per-key lock (§6.3 — one process, so memory is enough). The whole reuse → gate → reserve → call → store+settle flow runs inside a **detached tokio task** that holds the lock (EC-08): when a caller disconnects, axum drops the handler, but the task lives on, finishes the paid call, stores the answer and settles the reservation. The caller's half of the channel is then gone and the send fails silently — the work was already durable. Twenty identical arrivals therefore queue on one lock and share one paid call (Scenario 3); the map entry is removed once no request still holds it.

At most 10 upstream calls run at once (§12). `UpstreamGate` admits a call only after it holds a semaphore permit; further calls queue for up to 60 s and then get 503 `busy`. The wait happens **before** the reservation, so a timed-out queue never leaves a reserved row behind, and a hit is served before the gate is even consulted. The production numbers are the plan's budget, hardcoded in `UpstreamGate::default`; tests build a smaller gate because `AppState` takes the gate as a value.

## Storage failure after payment

A shared `StorageHealth` on `Db` tracks whether storage is believed usable (Scenario 5, EC-12):

- A failed response write (in `Store::insert` or `Ledger::record_response_and_settle`) sets it; the caller still gets the body with `X-DFS-Stored: false` and the reservation settles without a stored row — no amount sits in `reserved` forever.
- While the flag is up, a paid call with no stored answer is refused with 503 `storage_unavailable` — but only after trying one probe write (`Db::probe_write`, a `user_version` write-through: a real header-page write through the same WAL, with no data residue). A succeeded probe clears the flag and the call proceeds, so recovery is automatic — there is no shell in production (constraints.md). A failed probe sets it.
- Only response writes and probe writes move the flag. Ledger-only updates (settlement, refund) prove nothing about room for a body, so `settle_without_response` succeeding never re-opens the paid path.
- Stored answers are only read, so they keep working the whole time — the lookup runs before the health check.

At startup, `serve` writes a 16 MiB probe file next to the database (`storage_writable`, EC-12). On failure the service still starts — in stored-answers-only mode: the flag is set, stored answers serve, and paid calls are refused until a probe succeeds.

Test fault injection follows the `crash_point` pattern: `Store::inject_storage_fault` makes every storage write fail as `SQLITE_FULL` (a full disk) until switched off. Production never calls it; `tests/scenario_5.rs` injects the fault while a paid call is in flight at the fake, which is exactly the "disk filled after payment" shape.

## The headers

Every paid answer — hit, miss, bypass, upstream error, storage failure — carries the §14.1 set: `X-DFS-Cache`, `X-DFS-Called-At`, `X-DFS-Charge-USD`, `X-DFS-Budget-Remaining-USD`, `X-DFS-Stored`. On an upstream timeout the charge is the reservation in full (the `unknown` counts until reconciliation); on a connect refused it is `0.000000` (refunded). Sandbox answers carry the same set with `X-DFS-Charge-USD: 0.000000`; free responses carry none of them.

## Proven by

- `tests/scenario_1.rs` — repeat request is free: one upstream call, byte-identical bodies, `hit` at `0.000000`, one settled ledger row.
- `tests/scenario_3.rs` — twenty identical arrivals share one paid call.
- `tests/scenario_5.rs` — timeout 504 + `unknown`; disconnected caller loses nothing; storage failure answers, refuses, recovers; failed startup probe.
- `tests/max_age.rs` — bypass keeps both rows; narrowed and widened windows; `invalid_max_age`; sandbox honors the header.
- `tests/upstream_gate.rs` — queueing beyond the gate proceeds; a queue past the budget is 503 `busy` with no reservation.
- EC-05 (failed tasks stored, never reused) and EC-04 (no `cost`) are proven by `tests/scenario_2.rs`, which predates this bead; the store-level unit tests for the reusable flag, future dates and per-call windows live in `src/store.rs`.
