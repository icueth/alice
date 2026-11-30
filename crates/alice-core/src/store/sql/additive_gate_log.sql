-- Read guard A1: what each chat read released (design §2.12). Never content, never a query.
-- Additive and unversioned (see migrations.rs `ADDITIVE`): a build without it ignores the table.
CREATE TABLE IF NOT EXISTS gate_log (
  seq           INTEGER PRIMARY KEY,
  at            TEXT NOT NULL,
  channel       TEXT NOT NULL,
  client        TEXT,
  cli           TEXT,
  provider      TEXT,
  session       TEXT,
  pane          TEXT,
  path          TEXT NOT NULL,
  chat_project  TEXT,
  item_id       TEXT,
  item_project  TEXT,
  outcome       TEXT NOT NULL,
  category      TEXT,
  bytes         INTEGER NOT NULL,
  -- Identical reads within one flush window (2 s) are one row: how many it stands for.
  reads         INTEGER NOT NULL DEFAULT 1
);
CREATE INDEX IF NOT EXISTS gate_log_at ON gate_log(at);
CREATE INDEX IF NOT EXISTS gate_log_session ON gate_log(session, at) WHERE session IS NOT NULL;
