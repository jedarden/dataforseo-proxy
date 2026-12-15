# Rotating the DataForSEO API password

A guide for the person doing the rotation. It takes about 15 minutes, most
of it waiting. No cluster access, no shell in the container, no restart.

Plan references: §9 Phase 2, §11, §13.1, EC-09. The deployment mounts the
credential from the secret store, and the proxy re-reads the files on its
own, so a rotation is: change the password at DataForSEO, put the new value
at the path, watch `/v1/status`. Tracked by the `HUMAN: rotate the
DataForSEO API password` bead in the proxy repository — do the rotation
only when that bead says the infrastructure is ready.

## Before you start

- The live verification (`docs/notes/live-verification.md`) is recorded and
  the rotating bead is marked ready.
- A browser for the DataForSEO dashboard, and a terminal on the coding
  host (or the OpenBao web UI, OIDC role `platform-admins`).
- Decide the new password now, e.g. from a password generator, and keep it
  in your clipboard only. You will paste it twice: once into the DataForSEO
  dashboard, once at the silent prompt in step 2. **Never put the value
  in a command line, a file on disk, a chat message or a note** — commands
  land in shell history and transcripts; that silent prompt (or the web UI
  form) is the only place the value should be typed.

## What is where

| What | Where |
|---|---|
| The credential in the secret store | `secret/ardenone-cluster/dataforseo-proxy/api-credentials` on the **openbao-v2** instance, fields `api_login` and `api_password` |
| The deployed service | `https://dataforseo-proxy.ardenone.com` (tailnet only) |
| Health and status | `GET /health`, `GET /v1/status` |

Agents cannot read that path — the store denies their read identity on
purpose. The write-only provisioning identity can still write it, which is
what step 2 uses; it cannot read anything back.

## Steps

### 1. Change the password at DataForSEO

In the DataForSEO dashboard, change the API password. The **old password
stops working at DataForSEO the moment you save** — not when the proxy
learns the new one. Expect the window in step 4's table: paid calls fail
for a few minutes, stored answers do not.

### 2. Store the new password (one command, no login)

On the coding host, in your own terminal (never through an agent session:
an agent's `!` shell lands in its transcript), using the write-only
provisioning identity. It can write this path but cannot read it, and needs
no OIDC login. It cannot patch one field, so it writes both; you type the
login and the new password at silent prompts:

```console
$ read -rsp 'login: ' L; echo; read -rsp 'new password: ' P; echo; \
  L="$L" P="$P" jq -n '{api_login: env.L, api_password: env.P}' \
  | bao-as openbao-v2-provision bao kv put -cas=1 \
      secret/ardenone-cluster/dataforseo-proxy/api-credentials - ; unset L P
```

`-cas=1` is the version being replaced. If the write is refused for a
version mismatch, read the current one and use it:

```console
$ bao-as openbao-v2-provision bao kv metadata get -format=json \
    secret/ardenone-cluster/dataforseo-proxy/api-credentials | jq .data.current_version
```

### 3. Verify by property, not by value

The same metadata command now prints one more than before. Without the coding
host: the web UI at `https://openbao.ardenone.com/ui/` (OIDC, role
`platform-admins`) → `secret/` → `ardenone-cluster/dataforseo-proxy/api-credentials`
→ **Create new version**, replace only `api_password`, save.

### 4. Watch it propagate (about 10 minutes, hands off)

Nothing here needs you. Three automatic copies move the value:

| When | What happens |
|---|---|
| immediately | Every paid call the proxy makes gets HTTP 401 from DataForSEO. The proxy answers callers `503 credential_invalid` and reserves nothing; `dfs_credential_ok` drops to 0 and `/v1/status` reports `credential: "rejected"`. `/ready` stays 200: **stored answers keep working the whole time**. Reconciliation pauses and retries later. |
| within 5 min | The ExternalSecret sync copies the new value from OpenBao into the cluster Secret. |
| within ~1 min after that | kubelet projects the updated Secret into the running pod's `/credentials`. |
| within 30 s of the file change | The proxy re-reads the files, runs the free `user_data` test, and accepts the credential. `dfs_credential_ok` returns to 1 and reconciliation resumes on its schedule. |

### 5. Confirm

```console
$ curl https://dataforseo-proxy.ardenone.com/v1/status
{"credential":"ok", ...}
```

`credential: "ok"` is the acceptance. A paid call through the proxy now
works again. Direct use of the **old** password anywhere stops working —
that is the point of the rotation; move those callers to the proxy (Phase
2, held until you decide to start it).

## Undo

- **Typo or wrong value:** `/v1/status` keeps saying `credential:
  "rejected"` after 10 minutes. Repeat step 2 with the corrected value (new
  `-cas=` from the metadata command). The proxy picks it up the same way,
  no restart.
- **Go back to the old password:** the old password is already dead at
  DataForSEO; "back" means changing it again in the dashboard (set it to a
  value you know) and writing that value the same way in step 2.
- **Rolled out a broken credential and want the previous stored version:**
  every write to the path keeps history (`max_versions`), so an operator
  can `bao kv rollback` the path. Do this only to recover from a bad write;
  it restores a value, not a working password — DataForSEO must still
  accept it.

## What not to do

- Do not restart the pod to "apply" the credential — the mount is
  projected and re-read on its own; a restart only adds an outage.
- Do not write the value with `kubectl`, edit the cluster Secret directly,
  or put the value in a manifest, an argument or a shell variable that is
  echoed: the GitOps rule and the secrets-by-reference rule both forbid it.
- Do not read the stored value back out to check it — the moved version
  number and `/v1/status` are the check.
