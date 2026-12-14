-- Migration 0001 (plan §7.1, §7.2): stored responses.
-- Phase 0 creates only this table; the ledger table arrives with the ledger
-- bead and its own migration. ledger_id stays NULL for sandbox rows (EC-14).
CREATE TABLE responses (
  id            INTEGER PRIMARY KEY,
  ledger_id     INTEGER REFERENCES ledger(id),  -- NULL for sandbox and imported rows
  provider_id   TEXT UNIQUE,            -- NULL when the body has no task id
  request_key   TEXT NOT NULL,
  endpoint      TEXT NOT NULL,
  project       TEXT NOT NULL,
  request_json  TEXT NOT NULL,
  called_at     TEXT NOT NULL,          -- UTC RFC 3339
  http_status   INTEGER NOT NULL,
  reusable      INTEGER NOT NULL,       -- 1 only when both status codes are 20000
  body_gz       BLOB NOT NULL,
  body_sha256   TEXT NOT NULL
);

CREATE INDEX responses_lookup ON responses(request_key, reusable, called_at DESC);
