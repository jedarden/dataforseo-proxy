# dataforseo-proxy

A small self-hosted gateway for the [DataForSEO](https://dataforseo.com) API. It is meant for several scripts or agents sharing one paid account.

- **Never pay twice.** An identical request inside the reuse window is answered from storage for $0.
- **A hard monthly budget.** One for the account and one per project, checked before each paid call.
- **Every response is kept.** Read it again later, with the date it was bought and what it cost.
- **One place for the credential.** Callers never see the API password.

Existing DataForSEO clients change only the base URL, and use a project name as the username.

## Status

**Planned. There is no working code yet.** See [the plan](docs/plan/plan.md) for the design and phases.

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
