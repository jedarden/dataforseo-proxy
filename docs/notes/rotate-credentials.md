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
- You have a browser for two logins: the DataForSEO dashboard and an
  OpenBao OIDC session through Authentik (role `platform-admins`).
- Decide the new password now, e.g. from a password generator, and keep it
  in your clipboard only. You will paste it twice: once into the DataForSEO
  dashboard, once at the silent `read -rs` prompt in step 3. **Never put the value
  in a command line, a file on disk, a chat message or a note** — commands
  land in shell history and transcripts; that silent prompt (or the web UI
  form) is the only place the value should be typed.

## What is where

| What | Where |
|---|---|
| The credential in the secret store | `secret/ardenone-cluster/dataforseo-proxy/api-credentials` on the **openbao-v2** instance, fields `api_login` and `api_password` |
| The deployed service | `https://dataforseo-proxy.ardenone.com` (tailnet only) |
| Health and status | `GET /health`, `GET /v1/status` |

Agents cannot read that path — the store denies them on purpose. You are
the one with a login that can write it.

## Steps

### 1. Change the password at DataForSEO

In the DataForSEO dashboard, change the API password. The **old password
stops working at DataForSEO the moment you save** — not when the proxy
learns the new one. Expect the window in step 4's table: paid calls fail
for a few minutes, stored answers do not.

### 2. Log in to OpenBao from the coding host

Run this in your own terminal on the coding host, never through an agent
session (an agent's `!` shell lands in its transcript). The CLI reaches
openbao-v2 through the loopback relay the agents also use, and the OIDC
login returns to `localhost:8250` on the host running `bao`, so forward that
port from the machine whose browser you use:

```console
workstation$ ssh -L 8250:localhost:8250 codinghome
$ export BAO_ADDR=http://127.0.0.1:18200
$ export BAO_TOKEN=$(bao login -no-store -token-only -method=oidc role=platform-admins)
```

`bao login` prints an Authentik URL; open it in that browser. `-no-store`
keeps the token out of `~/.vault-token`, which must not exist on the shared
host (the CLI applies it to every instance and it outlives the session).

The mount requires compare-and-swap. Read the current version, `N`:

```console
$ bao kv metadata get -format=json \
    secret/ardenone-cluster/dataforseo-proxy/api-credentials | jq .data.current_version
```

### 3. Write the new password

`read -rs` takes the value without echoing it, and `api_password=-` makes
`bao` read it from the pipe, so it never appears in a command line or
history. `kv patch` changes that one field and keeps `api_login`:

```console
$ read -rs P && printf %s "$P" | bao kv patch -cas=N \
    secret/ardenone-cluster/dataforseo-proxy/api-credentials api_password=- ; unset P
```

Verify by property, not by value — the version is now `N+1`:

```console
$ bao kv metadata get -format=json \
    secret/ardenone-cluster/dataforseo-proxy/api-credentials | jq .data.current_version
$ bao token revoke -self; unset BAO_TOKEN
```

Without a terminal: the web UI at `https://openbao.ardenone.com/ui/` (OIDC,
role `platform-admins`) → `secret/` → `ardenone-cluster/dataforseo-proxy/api-credentials`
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
  "rejected"` after 10 minutes. Repeat steps 2 and 3 with the corrected value (new
  `-cas=` from the metadata command). The proxy picks it up the same way,
  no restart.
- **Go back to the old password:** the old password is already dead at
  DataForSEO; "back" means changing it again in the dashboard (set it to a
  value you know) and writing that value the same way in step 3.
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
