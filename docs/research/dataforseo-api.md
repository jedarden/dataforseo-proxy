# DataForSEO API: observed behavior

Measured on 2026-12-14 with one account, unless marked otherwise. These are observations, not guarantees. Official reference: <https://docs.dataforseo.com/v3/>.

| Fact | How it was seen | Design use |
|---|---|---|
| The sandbox host accepts the same credentials and costs $0 | Five live endpoints returned `20000`, `cost: 0`, and the balance did not change | Test oracle |
| The sandbox returns `40501` inside HTTP 200 for an invalid field | Sent an empty `keyword` | Success is decided by status codes, not HTTP |
| The sandbox echoes the request, including `tag` | Sent a marker tag | Smoke test |
| The sandbox sometimes fails to connect | One TLS timeout in four attempts | Smoke test retries the connection |
| `id_list` returns past calls with cost, time, request fields and `tag` | Read 651 calls from the SERP, keyword-data and Labs families; balance unchanged | Reconciliation |
| `id_list` returns entries in `tasks[0].result`, with the request fields under `metadata`; metadata is offered only for tasks of the last month; 10 calls a minute | Official reference, not measured | Reconciliation reads in two slices and paces its pages |
| `id_list` rejects an end time in the future | Error `40501` | Ask for times up to a few seconds ago |
| Live SERP responses can be downloaded again by id for free | 253 fetched from `task_get/advanced/{id}`; balance unchanged | Possible recovery aid; not used |
| That reply repeats the original `cost` | Reply said $0.002, balance did not move | A cost in a body is not proof of a charge |
| Labs and live search-volume responses cannot be downloaded again | 404, or `40004` | Responses must be stored when bought |
| Wrong credentials return HTTP 401 with `40100` and cost 0 | Sent invalid credentials | Credential check |
| `user_data` is free and includes `login`, balance and prices | Called it | Health check; `login` is removed |
| Labs calls cost $0.012 plus $0.00012 per row | `user_data` price table | 1,000 rows cost $0.132, so `max_cost_usd` is $0.15 |
| A live SERP call cost $0.002, or $0.004 with AI Overview loading | Call history | `max_cost_usd` is $0.05 |
| A live search-volume call cost $0.09 | Call history | `max_cost_usd` is $0.15 |
| Saved SERP responses average about 12 KB compressed | 253 files | Storage estimate |

## Not established

- How long history and free re-downloads stay available.
- How quickly a finished call appears in `id_list`.
- Rate limits on `id_list`.
- Whether search operators such as `site:` raise SERP cost above $0.05.
