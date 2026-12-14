# Backup, verification and restore

How the proxy keeps its database safe and gets it back (plan §8.1 EC-13,
§8.2, §8.4, §13.3). Code: `src/backup.rs`; tests: `tests/backup.rs`,
`tests/scenario_6.rs`.

## The cycle

Five minutes after start and then every six hours:

1. **Online backup** of the SQLite database into a scratch file next to it.
   The live connection keeps serving; the copy is one committed state.
2. **`PRAGMA integrity_check`** on the copy. A failing check aborts the
   cycle before anything is uploaded.
3. **gzip** and **upload** to the configured S3-compatible bucket as
   `snapshot-<YYYYMMDDTHHMMSSZ>.db.gz` under the configured prefix (the
   stamp sorts lexicographically by time).
4. **Download-and-open verification**: the just-uploaded object is
   downloaded again, decompressed, opened, integrity-checked, and its
   `responses` and `ledger` row counts are compared with the live database.
5. Only a pass stamps `dfs_backup_verified_timestamp` (a `/metrics` gauge,
   Unix seconds; `0` means never). The §13.3 alert fires when it stays
   stale for 13 hours.
6. **Prune**: keep the 28 newest six-hourly snapshots and the 12 newest
   monthly ones (the earliest snapshot of each UTC month). **The newest
   snapshot is never removed**, whatever else happens.

A failed step leaves the metric untouched, deletes no snapshot, and is
logged for the next cycle to retry — the proxy keeps serving (§8.2).

Truncated or corrupted uploads fail at step 4 (a truncated gzip stream
does not decompress), so a broken snapshot never earns the verified
timestamp and is refused by restore rather than written to disk.

## Configuration

```toml
[backup]
endpoint_url = "http://minio.internal:9000"   # scheme://host[:port], path-style
bucket = "dataforseo-proxy-snapshots"
region = "us-east-1"        # optional, default us-east-1
prefix = "dataforseo-proxy/" # optional, default dataforseo-proxy/
```

`DFS_BACKUP_ENDPOINT_URL`, `DFS_BACKUP_BUCKET`, `DFS_BACKUP_REGION` and
`DFS_BACKUP_PREFIX` override the file. Omitting `endpoint_url` and `bucket`
runs without backup (no startup restore, no upload cycle).

The bucket credentials are read from the files named by
`DFS_S3_ACCESS_KEY_FILE` and `DFS_S3_SECRET_KEY_FILE` — file names in the
environment, never values (plan §11). They live in wiped memory only and
are never logged. The client speaks the path-style S3 REST API and signs
requests with AWS Signature Version 4 (HMAC-SHA256 built on the `sha2`
crate), so any S3-compatible bucket works without an SDK dependency. Keep
the bucket on storage that does not share a failure domain with the
database (plan §13.3, risk R5).

## Startup restore (EC-13)

`serve` builds the snapshot store *before* opening the database:

| Situation | Behavior |
|---|---|
| Database present, `PRAGMA quick_check` clean | open it |
| Database corrupt (quick check fails, §8.2) | renamed `corrupt-<time>.db` next to it, then as below — the evidence is kept |
| Database missing, bucket reachable | restore the newest snapshot, then open |
| Database missing, bucket reachable but empty | start empty |
| Database missing, bucket unreachable, or the restored snapshot fails verification | **exit 1**; the supervisor retries. Starting empty would forget this month's spend (plan §8.1) |

Month-to-date spend comes back with the snapshot; provider calls made since
it are folded in by the next reconciliation pass.

## Manual restore

```bash
dataforseo-proxy restore --to PATH [--config FILE]
```

Downloads the newest snapshot, verifies it, and writes it to `PATH`. It
refuses to overwrite an existing file and removes a partial file if
verification fails. Exit codes follow §14.3: 0 restored, 1 failed, 2 usage
or configuration.

## Pre-migration copies (§8.4)

Before any schema migration the binary writes `pre-migration-<version>.db`
next to the database and keeps the last two, so a migration that misbehaves
can be walked back (migrations are additive, so the previous binary can
still open the file).

## Testing

- `tests/backup.rs` — pruning never removes the newest snapshot; an empty
  bucket starts empty; a truncated snapshot fails verification and leaves
  the metric at zero; a corrupt database is renamed and restored; an
  unreachable bucket with no database exits 1 (runs the real binary);
  `restore --to` writes and then refuses to overwrite; the S3 client
  speaks real path-style HTTP with SigV4 headers against a local fake.
- `tests/scenario_6.rs` — scenario 6 (§5): a deleted database is restored
  and the scenario-1 request is answered from storage with month-to-date
  spend intact, against an in-memory store.
