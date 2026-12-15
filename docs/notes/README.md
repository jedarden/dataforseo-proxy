# Notes

Decisions, reviews and operating notes for this application.

| File | Holds |
|---|---|
| [constraints.md](constraints.md) | Rules that come from the environment rather than the design |
| [phase0-skeleton.md](phase0-skeleton.md) | What the walking skeleton builds, refuses to build, and how it is proven |
| [plan-review-2026-12-14.md](plan-review-2026-12-14.md) | Review of the first plan and the decisions it forced |
| [config-and-validation.md](config-and-validation.md) | Configuration surface, the first endpoint list, exact-match routing, and the money type |
| [ledger-and-budgets.md](ledger-and-budgets.md) | The ledger: reservations, budgets, settlement states, crash recovery, the single writer |
| [reuse-and-storage.md](reuse-and-storage.md) | Reuse windows and `X-DFS-Max-Age`, per-key single-flight, the surviving upstream call, the §12 gate, and storage-failure behavior |
| [reconciliation.md](reconciliation.md) | Matching the ledger to provider history, and the credential watch |
| [backup-and-restore.md](backup-and-restore.md) | The snapshot cycle, download-and-open verification, retention, startup restore (EC-13), and the manual restore command |
| [container-image.md](container-image.md) | The image build, the uid 1000 / read-only-root contract, the version check, and the recorded acceptance and benchmark results |
| [usage.md](usage.md) | Caller and operator guide: pointing a client at the proxy, the `/v1` routes, metrics, and the import route with `scripts/import.sh` |
| [live-verification.md](live-verification.md) | The Phase 1 acceptance run against the deployed service: the recorded scenarios, the reconciliation result, and the defects found on the way |
| [rotate-credentials.md](rotate-credentials.md) | The operator's password-rotation runbook: change at DataForSEO, write to the store, watch `/v1/status`, undo |
