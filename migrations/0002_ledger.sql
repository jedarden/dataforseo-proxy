-- Migration 0002 (plan §7.1): the ledger — reservations, settlement,
-- budgets, crash recovery. Additive: a database written by migration 0001
-- migrates forward; nothing from 0001 changes meaning.
CREATE TABLE ledger (
  id            INTEGER PRIMARY KEY,
  call_id       TEXT UNIQUE,            -- UUIDv7 sent in the tag; NULL for 'external'
  created_at    TEXT NOT NULL,          -- UTC RFC 3339; decides the budget month
  project       TEXT NOT NULL,
  endpoint      TEXT NOT NULL,          -- '/v3/...'
  request_key   TEXT,                   -- NULL for 'external'
  state         TEXT NOT NULL CHECK (state IN ('reserved','settled','unknown','refunded')),
  reserved_uusd INTEGER NOT NULL,
  cost_uusd     INTEGER,                -- NULL until known
  provider_id   TEXT UNIQUE,            -- DataForSEO task id
  source        TEXT NOT NULL CHECK (source IN ('proxy','external')),
  note          TEXT
);

CREATE INDEX ledger_month_spend ON ledger(created_at, project, state);
