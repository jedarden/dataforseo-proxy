# dataforseo-proxy

A small self-hosted gateway for the [DataForSEO](https://dataforseo.com) API. It is meant for several scripts or agents sharing one paid account.

- **Never pay twice.** An identical request inside the reuse window is answered from storage for $0.
- **A hard monthly budget.** One for the account and one per project, checked before each paid call.
- **Every response is kept.** Read it again later, with the date it was bought and what it cost.
- **One place for the credential.** Callers never see the API password.

Existing DataForSEO clients change only the base URL, and use a project name as the username.

## Status

**Phase 0 walking skeleton is in.** One sandbox endpoint — `POST /sandbox/v3/serp/google/organic/live/advanced` — accepts a task, forwards it to DataForSEO's sandbox with the injected credential, stores the exact response body in SQLite, and replays the stored body when the same request comes again (`X-DFS-Cache: miss` then `hit`). Budgets, the ledger, reconciliation, backup and deployment come with later phases (§9 of [the plan](docs/plan/plan.md)).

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
