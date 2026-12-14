# Plan Review: dataforseo-proxy

**Verdict:** READY
**Plan:** `docs/plan/plan.md` (first commit) · **Type:** Greenfield · **Code exists:** no · **Lines:** 397
**Reviewed:** 2026-12-14 by plan-review 2.1

The first draft scored full marks on the structural check but had seven real gaps. All seven were decided and written into the plan before its first commit, so this memo records what changed. Author and reviewer were the same agent in one session; this is not an independent review. The biggest remaining risk is that provider history may lag, which would overstate spend for a while. That errs toward refusing calls.

**Next action:** decompose Phases 0 and 1.

## 1. Decisions made during review

| DN | Fork | Draft said | Decision now in the plan |
|---|---|---|---|
| DN-1 | Matching a crashed call to provider history | Nothing; the crashed call has no provider id | The proxy sets its own `tag` on every call (`plan.md:114`) |
| DN-2 | Readiness when the credential is bad | `/ready` returned 503, which would also have cut off stored answers | Credential state moves to a metric and `/v1/status` (`plan.md:194`) |
| DN-3 | Restore without a shell in production | A command someone had to run in the container | Automatic restore when the database is missing (`plan.md:198`) |
| DN-4 | Importing saved responses | A command reading a local folder, impossible in production | A route that is off by default (`plan.md:318`) |
| DN-5 | Proving that backups restore | One rehearsal | Every backup is downloaded and opened (`plan.md:324`) |
| DN-6 | Starting when the bucket is unreachable | Nothing; starting empty would forget the month's spend | Exit and retry (`plan.md:198`) |
| DN-7 | Sandbox rows in the ledger | Nothing | Stored, with no ledger row (`plan.md:199`) |

## 2. Implementer dry run

**Phase 0.** Create the crate, read two credential files, forward one POST, write one `responses` row, look it up by key. §7.3 defines the key, §14.1 the headers, §7.1 the table. No open decision.

**Riskiest later work: ledger and crash recovery.** Reserve, settle, mark unknown and reconcile each have a stated rule and a scenario. The order of store and settle is fixed by using one transaction.

**Fleet test:** passes. The password rotation is the only step a person must do, and it is a human bead.

## 3. Reality check

| # | Claim | Result | How |
|---|---|---|---|
| R1 | The sandbox takes real credentials at no cost | VERIFIED | Five endpoints called; balance unchanged |
| R2 | Provider history returns `tag` for all three families | VERIFIED | 184 tagged calls found in 651 |
| R3 | A new folder in the GitOps repository becomes an ArgoCD application | VERIFIED | Application set and two existing examples |
| R4 | CI can build an image from a root Dockerfile | VERIFIED | Existing routes in the images sensor |
| R5 | Secret-store policy can deny agents one path through GitOps | VERIFIED | Same pattern already protects other paths |
| R6 | Cluster secret sync can read the new path | VERIFIED | Policy covers the whole prefix |
| R7 | How fast calls appear in provider history | NOT ESTABLISHED | Measured in live verification; the design tolerates 24 h |

## 4. Safety caps

| Cap | Result | Evidence |
|---|---|---|
| C1 observable outcome | pass | §5 scenarios 1 and 2 |
| C2 destructive steps recoverable | pass | Additive migrations, pre-migration copy; nothing is deleted at cutover |
| C3 first slice uses the real dependency | pass | Phase 0 runs against the sandbox |
| C4 no open high-stakes fork early | pass | DN-1 to DN-7 closed |
| C5 claims hold | pass | §3 above |
| C6 house rules | pass | No Jobs, GitHub Actions, floating tags or public route |
| C7 secrets and untrusted input | pass | §11, EC-01, EC-02 |
| C8 one type | pass | Queued endpoints are held |
| C9 oracle other than production | pass | Sandbox plus local fake |
| C10 navigable | pass | Under 1,500 lines, with a reading guide |

## 5. Gaps accepted

- Snapshots and service run in the same cluster (R5 in the plan). Losing both means buying answers again; spend is recoverable from provider history.
- Caller names are not authenticated. The account budget covers everyone regardless.
