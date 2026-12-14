# Container image

How `ronaldraygun/dataforseo-proxy:<VERSION>` is built and what it promises
(plan §13.1). Deployment manifests themselves live in the private GitOps
repository; `deploy/example/` is the generic copy.

## Build

From the repository root:

```bash
docker build --build-arg VERSION="$(cat VERSION)" \
  -t ronaldraygun/dataforseo-proxy:"$(cat VERSION)" .
```

- **Multi-stage.** The builder is `rust:1.97.1-alpine3.21` (the tag matches
  `rust-toolchain.toml`, so the image compiles with the same pinned
  compiler a local checkout uses). Dependency crates compile in a cached
  layer: stub `lib.rs`/`main.rs`/`benches/hit.rs` satisfy every target the
  manifest declares, so only repository changes rebuild the crate itself.
- **`--locked`** builds resolve exactly `Cargo.lock`; the image cannot
  drift from the tested dependency set.
- **Version check.** The build fails if `dataforseo-proxy --version` does
  not print the `VERSION` file's contents. `--version`, `GET /v1/status`,
  the image tag and the `org.opencontainers.image.version` label are all
  the same value.
- **No `:latest`.** Tags are the semver in `VERSION` (repository rule;
  plan §3 forbids floating tags).

## Runtime contract

| Property | Value |
|---|---|
| User | uid/gid 1000 (`dataforseo-proxy`), `USER 1000:1000`, no shell entrypoint |
| Root filesystem | read-only; the only writable path is `/data` |
| Database | `/data/dataforseo-proxy.db` (env `DFS_DB_FILE`, WAL + lock file + pre-migration copies beside it) |
| Listen | `0.0.0.0:8080` (the built-in default; private-network ingress only) |
| Credential | none in the image — `DFS_LOGIN_FILE` / `DFS_PASSWORD_FILE` name mounted files; without them the service starts, `/ready` stays 200, stored answers are served and paid calls answer `503 credential_invalid` (plan §8.1 EC-09) |
| SQLite temp space | `PRAGMA temp_store=MEMORY` — sorter spills would otherwise want a directory on the (read-only) root filesystem |

The binary is musl-linked from the alpine builder; the runtime stage is the
matching `alpine:3.21`. TLS roots come from rustls' embedded webpki store
(reqwest `rustls-tls`), so no `ca-certificates` package is needed.

## Acceptance check (no credential, read-only root)

```bash
docker run --rm --read-only \
  --tmpfs /data:mode=0777,size=1g \
  -p 127.0.0.1:18080:8080 \
  ronaldraygun/dataforseo-proxy:"$(cat VERSION)" serve
# /ready            → 200
# /v1/status        → {"credential":"missing",...,"version":"0.1.0"}
```

`docker run` cannot express Kubernetes' `fsGroup`, so `/data` is mounted
world-writable for this check; in the cluster the pod's `fsGroup: 1000`
keeps the volume private to the pod. The example manifests carry the same
shape in `deploy/example/`.

## Recorded results for 0.1.0 (2026-12-14)

- **Image size:** 7,408,554 bytes (7.1 MiB).
- **Acceptance:** the run above returned `/ready` 200 and
  `/v1/status` `{"credential":"missing","db_bytes":86336,...,"version":"0.1.0"}`
  with a read-only root filesystem, no credential files, and the process
  running as uid 1000 (`id` inside the container:
  `uid=1000(dataforseo-proxy) gid=1000`).
- **Hit-latency benchmark** (`cargo bench --bench hit`, plan §12 budget:
  p99 < 50 ms with 100,000 stored responses): p50 0.39 ms, p90 0.47 ms,
  **p99 0.55 ms**, max 3.54 ms — 1,000 sequential hits at ~2,700 req/s on
  the development host (20 CPUs; the plan's "0.5 CPU" reference condition
  is approximated by a single sequential client, not CPU throttling).
  The 100,000 synthetic rows took 74 s to insert and filled 213 MiB —
  the synthetic reply bodies compress better than the ~12 KB per response
  the plan measured on real sandbox data (§6.4), so the database size here
  understates production by that ratio.
