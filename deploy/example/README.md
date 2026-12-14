# Example manifests

The generic copy of the deployment shape (plan §13.1). The operator's real
manifests live in the **private GitOps repository** and are synced by
ArgoCD — nothing here is applied by hand, and this directory never carries
a real credential, a real project name, or a real endpoint budget beyond
the plan's public defaults.

## Files

| File | Contents |
|---|---|
| `deployment.yaml` | One-replica `Deployment` (Recreate), non-root uid 1000, read-only root filesystem, `10Gi` PVC on an explicit storage class, probes on `/ready` and `/health` |
| `service.yaml` | `ClusterIP` on port 8080 — private-network reach only |
| `config.toml` | The configuration file shape: budgets, reuse window, upstream hosts, the plan's first endpoint list |

## Placeholders

Every value an operator must decide is a `REPLACE_ME-…` string:

- `REPLACE_ME-REGISTRY` — registry path of the published image
  `ronaldraygun/dataforseo-proxy:<VERSION>`; the tag is the contents of
  the repository's `VERSION` file, never a floating tag.
- `REPLACE_ME-STORAGE-CLASS` — the cluster's storage class for the
  `ReadWriteOnce` volume (`10Gi`; responses are kept indefinitely, §7.2).
- `REPLACE_ME-dataforseo-proxy-api-credentials` — the Secret the
  operator's secret store provisions, holding `api_login` and
  `api_password` as keys. The deployment mounts it at `/credentials` as
  **optional**: the service starts before the credential exists, serves
  stored answers, and refuses paid calls with `503 credential_invalid`
  until the files appear (plan §8.1 EC-09). Rotation is a file sync; the
  proxy re-reads the files every 30 s, no restart.
- `REPLACE_ME-dataforseo-proxy-config` — an optional ConfigMap carrying
  `config.toml`; without it the built-in defaults apply (the plan's first
  endpoint list, `0.0.0.0:8080`, budgets from §13.1).

## Local check of the image contract

The image is built to run non-root on a read-only root filesystem with
only `/data` writable. A quick local check, no credential involved:

```bash
docker run --rm --read-only \
  --tmpfs /data:mode=0777,size=512m \
  -p 127.0.0.1:8080:8080 \
  ronaldraygun/dataforseo-proxy:"$(cat VERSION)" serve
curl -fsS http://127.0.0.1:8080/ready
curl -fsS http://127.0.0.1:8080/v1/status   # reports "credential": "missing"
```

`docker run` cannot express Kubernetes' `fsGroup`, so `/data` is mounted
world-writable here; in the cluster the pod's `fsGroup: 1000` keeps the
volume writable only to the pod.
