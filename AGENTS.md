# AGENTS.md — dataforseo-proxy

This repository is **public**, including commits and beads. Read `docs/notes/constraints.md` first.

## Rules

1. `docs/plan/plan.md` is the specification. Its reading guide says which sections a bead needs. If the plan is wrong or silent on something that changes behavior, add it to §16 Open Questions and say so on the bead. Do not guess, and do not create a decision bead.
2. Never put a credential value in a file, argument, log, commit or bead. Never print the contents of credential files.
3. Never commit a real API response, or a keyword, domain or project name someone is researching. Fixtures come from the sandbox.
4. **Never make a paid DataForSEO call while developing.** Use the local fake, or the sandbox. Only the live-verification bead may make paid calls, and it says how many.
5. Money is integer micro-dollars. No `f64` in `ledger`.
6. No GitHub Actions, no Kubernetes `Job` or `CronJob`, no `:latest` tags.
7. Work on `main`. Stage named paths only. Never force-push. Push to `origin` (Forgejo); GitHub is a mirror.
8. Beads use **bead-rs** (`bead`). Keep one owning bead per change, and append verification commands and results to its notes.
9. Deployment changes go to the private GitOps repository; the owning bead stays here.

## Checks

- Before closing a bead: `bash scripts/gate.sh` (5 minutes at most, no calls to DataForSEO).
- Sandbox smoke test: `scripts/smoke-sandbox.sh`. It needs `DFS_LOGIN_FILE` and `DFS_PASSWORD_FILE`. On the maintainer's development host, `dfs-dev-run <command>` supplies both for the length of one command. After the password is rotated that stops working; use the deployed service's `/sandbox` route instead.

## Code layout

`src/` follows the module table in plan §6.1, one file per module. Integration tests are in `tests/`, named after the scenario they prove.
