# Live verification of the deployed service

Phase 1 acceptance (plan §9 Phase 1, §10.3). Everything below was run
against the deployed service on 2026-12-15, on the commit recorded at the
end. No credentials appear anywhere in this file: the service holds them
and answers through its routes. Bodies of paid responses are compared by
hash, never quoted — the keyword used, `weather`, is the generic one the
verification bead prescribes.

The live checks were paid for by bead `dfsp-2cef3d56`, which allows at
most two paid SERP calls. **One** was made; the budget spent $0.002000.

## The deployment

- Image `ronaldraygun/dataforseo-proxy:0.1.0`, one replica on the private
  network, endpoint `https://dataforseo-proxy.ardenone.com` (tailnet only).
- First sync 2026-12-15T00:46Z. Started with an empty database and no
  snapshot in the bucket (first deployment), so the ledger began at zero
  and the startup reconciliation imported the account's existing December
  provider history as `external` spend: 891 calls, $7.990280
  (`reconciliation: corrected 0, recovered 0, external 891, not found 0,
  unreadable 0`).
- First verified backup `snapshot-20261215T005351Z.db.gz`, 40293 bytes,
  about seven minutes after start (§13.3: five minutes after start, then
  every six hours).

## 1. Service health

`GET /health` → `ok`. `GET /v1/status` → `credential: "ok"`, version
`0.1.0`, both reconciliation and verified-backup timestamps present.

## 2. Sandbox miss, then hit (no cost)

Through the deployed service, `POST /sandbox/v3/serp/google/organic/
live/advanced`, same request twice with the JSON keys in a different
order (one request key, §7.3):

| Call | `X-DFS-Cache` | `X-DFS-Charge-USD` | Body SHA-256 |
|---|---|---|---|
| 1 | `miss` | `0.000000` | recorded by the run |
| 2 | `hit` | `0.000000` | identical to call 1 |

`X-DFS-Stored: true` on the miss. The sandbox answer is stored under its
own key with no ledger row (EC-14): a later run gets `hit` immediately.

## 3. One paid call, then the same answer for $0

`POST /v3/serp/google/organic/live/advanced`, keyword `weather`, project
`live-verification`, Basic password ignored as designed (§14.1):

| Call | `X-DFS-Cache` | `X-DFS-Charge-USD` | `X-DFS-Called-At` | Body |
|---|---|---|---|---|
| 1 (miss) | `miss` | `0.002000` | 2026-12-15T01:21:46.511661247Z | stored |
| 2 (same keys, different order) | `hit` | `0.000000` | same as call 1 | byte-identical |

Budget headers on the miss: `X-DFS-Budget-Remaining-USD: 9.998000` — the
project remainder for `live-verification` (first reservation against its
$10 default), the account remainder ($42.008 after the charge) being
higher, so the project one is reported.

The second call paid nothing and returned the stored body byte-for-byte:
the charge that counts is on the header, not in the body (§14.1).

## 4. Ledger matches the charge exactly

`GET /v1/spend` account `spend_uusd`:

- before the paid call: `7990280` ($7.990280, all `external`),
- after: `7992280` — a delta of exactly **2000 uusd**, the settled cost on
  the response's header. Reservation counted in full, settlement replaced
  it with the real cost, no rounding drift.

## 5. The paid call in provider history (§15 R2)

The proxy is the only holder of the credential, so provider history is
observed through the service's own reconciliation (startup, every 6 h,
after restart). The paid call was made at 01:21:46Z; the first
reconciliation that read the window containing it ran at 02:08:52Z, 47
minutes later, as the startup run of the 0.1.1 restart:

```
reconciliation: corrected 0, recovered 0, external 0, not found 0, unreadable 0
```

Read against the ledger:

- `corrected 0` — every provider call that matched a ledger row agreed
  with it. A settled row whose cost differed from the provider's would
  have been corrected and counted; none was.
- `external 0` — no provider call outside the proxy appeared since the
  first startup run (00:49Z), so the provider's December history is
  exactly the 891 outside calls the ledger already holds at $7.990280,
  plus the one proxy call. The account total was $7.992280 before and
  after the run: **the ledger total equals provider history** for the
  month, which is §10.3's oracle condition.
- `unreadable 0` — no incomplete entries in the 35-day window.

The honest bound on R2's lateness: from outside the credential, a
settled row that the provider has not listed yet is indistinguishable
from one listed at an equal cost — both correct nothing. What is
observable is agreement: within 47 minutes of the paid call, provider
history contained nothing that disagreed with the ledger, and the
`not found` / correction paths that R2's overstating concern relies on
never fired. Lateness beyond the first reconciliation would surface
later as a correction, on the 6-hour cycle.

## 6. Agent read of the credential path is refused

The threat model (§11) requires that a caller cannot bypass the proxy by
reading the stored credential:

```console
$ bao-as openbao-v2 bao kv get secret/ardenone-cluster/dataforseo-proxy/api-credentials
permission denied
$ bao-as openbao-v2 bao kv get secret/data/ardenone-cluster/dataforseo-proxy/api-credentials
permission denied
```

Both path shapes are denied by the reconciler policy
(`secret/data/ardenone-cluster/dataforseo-proxy/*` → `deny`); the proxy's
ExternalSecret is the only reader.

## 7. Pod restart through GitOps keeps stored answers

Restart = a manifest change in the private GitOps repository (pod-template
`kubectl.kubernetes.io/restartedAt` annotation), commit `8c7fad324`,
synced by ArgoCD at 01:38:27Z, `Recreate` strategy, same PVC.

**The first restart failed, and that is the important finding.** The new
pod exited immediately with `refusing to overwrite the existing file
/data/dataforseo-proxy.db`: `ensure_database` restored the newest
snapshot whenever one existed, even over a healthy database — so after
the first verified backup (00:53Z), *no* restart could ever succeed. The
service had silently become un-restartable, which is exactly the case
EC-13 exists to handle. Fixed in 0.1.1 (this repository, bead
`dfsp-2cef3d56`): a healthy database is `StartupOutcome::Present`, an
ordinary start; restore is only for a missing or corrupt database.
Regression test:
`a_restart_with_database_and_snapshot_starts_normally`.

The restart on 0.1.1 (GitOps commit `fb48f2baf`, pod
`dataforseo-proxy-65c7f56fcf-c6pnf`, ready 02:08:40Z): started
immediately, no restore attempt, no error. The same live request after
the restart:

| Header | Value |
|---|---|
| `X-DFS-Cache` | `hit` |
| `X-DFS-Called-At` | `2026-12-15T01:21:46.511661247Z` — the original buy |
| `X-DFS-Charge-USD` | `0.000000` |
| `X-DFS-Stored` | `true` |

The body is byte-identical to the one bought before the restart. The
ledger after the startup reconciliation: account `$7.992280`
(`external` $7.990280 + `live-verification` $0.002000), unchanged. The
startup reconciliation line is the one quoted in §5.

## 8. Acceptance runs of `scripts/smoke-live.sh`

`scripts/smoke-live.sh https://dataforseo-proxy.ardenone.com`, in order:

| When (2026-12-15 UTC) | Live call | Paid requests | Result |
|---|---|---|---|
| 01:21:39Z | `miss`, charge $0.002000 | 1 (the bead's only paid call) | script bug at the ledger check (captured the hit's charge instead of the miss's) — fixed |
| 01:23Z | `hit`, $0.000000 | 0 | **ok, exit 0** — ledger unchanged at 7992280 uusd |
| 02:15Z (after the restart on 0.1.1) | `hit`, $0.000000 | 0 | **ok, exit 0** |
| 02:16Z (immediately after) | `hit`, $0.000000 | 0 | **ok, exit 0** |

The last two runs pass back to back — the acceptance — and answer every
request from storage: sandbox and live pairs each report `hit` with
byte-identical bodies, $0.000000 charges, and an unchanged ledger at
7992280 uusd. The service reported version 0.1.1, credential ok,
reconciliation 02:08:52Z and verified backup 02:13:52Z on both runs.

The first post-restart backup: `snapshot-20261215T021321Z.db.gz`, 58327
bytes, upload at 02:13:21Z, verified (downloaded, opened, row counts
compared) stamping `last_verified_backup: 02:13:52Z` — five minutes
after the start, per §13.3. The first cycle of the previous deployment
(00:53:51Z, 40293 bytes) is recorded above.

## Defects found and fixed during this verification

1. **`ensure_database` restored over a healthy database** (0.1.1): found
   live by the restart in §7; the service had been un-restartable since
   its first verified backup. Fixed and regression-tested in this bead.
2. `scripts/smoke-live.sh` initial draft sent the request file path
   instead of its contents (`--data-binary` without `@`), captured the
   hit's charge instead of the miss's, and reached for `--user "$VAR:"`
   where the repository's scanner-passing idiom is a single-quoted
   literal username (the self-declared project name is not a credential).
   The first bug's reply was the proxy's own `400 invalid_body` — correct
   behaviour, wrong script.
3. GitOps commit `1bcaf1ba5` placed the restart annotation under
   `spec.template.spec`, where `PodSpec` has no `annotations` field.
   ArgoCD refused the comparison (`ComparisonError`) and synced nothing —
   the right failure mode for a bad manifest; fixed in `8c7fad324` by
   moving it to `spec.template.metadata.annotations`.
4. The Forgejo push webhook of this repository carried no
   `Authorization` header, so the CI lane rejected every push delivery
   ("invalid auth header" in the EventSource log) and no image was ever
   built by a push — the lane doc describes the required header. Fixed on
   the hook (2026-12-15); the lane's shared bearer needs rotation because
   a read of the working hook's configuration surfaced its value in an
   agent transcript. Tracked as follow-up work on the bead; the value was
   already confined to CI delivery, and rotation is a lane-wide change
   (EventSource refresh interval is 1 h), out of this bead's scope.

## Verification commands and results

Recorded on the owning bead (`dfsp-2cef3d56`) together with the
`scripts/gate.sh` result for the committed change.
