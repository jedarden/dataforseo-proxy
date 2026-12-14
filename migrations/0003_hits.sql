-- Migration 0003 (plan §14.2): reuse events for /v1/spend's "hits, money
-- saved". The plan names no storage for them (§16 question 3): the ledger
-- only holds paid calls, and an in-memory counter would lose the month
-- history on restart, so each served hit gets one small row. `saved_uusd` is
-- the original cost of the answer served — the amount a reuse window saved.
-- Sandbox answers are never charged, so they write no hit row (EC-14).
CREATE TABLE hits (
  id            INTEGER PRIMARY KEY,
  served_at     TEXT NOT NULL,          -- UTC RFC 3339; the month is its prefix
  project       TEXT NOT NULL,
  saved_uusd    INTEGER NOT NULL
);

CREATE INDEX hits_month_project ON hits(served_at, project);
