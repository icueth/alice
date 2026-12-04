-- Session labels and bounds (Alula design alice-core, AL-2): what a captured session's launcher
-- declared for it, kept so that what Alice writes for the session later, with no request of the
-- session's at hand (distillation), carries its labels and stays within its bounds. Never
-- content, never a credential: short names and three settings. Additive and unversioned (see
-- migrations.rs `ADDITIVE`): a build without it ignores the table and keeps opening the database.
--
-- One row per agent session (`capture_state.agent`, `capture_state.session_id`; a subagent's
-- source carries its session's). A row only ever tightens: see `store::session_bounds`.
-- label: the session its launcher named (X-Alice-Session / ALICE_SESSION), when it is not the
--        agent's own id.
-- topics: a JSON array of the declared topics, as declared.
-- read_scope 'all' | 'project+global' | 'project'; write_scope 'any' | 'private' | 'none';
-- share 'allow' | 'deny'. A build that does not know a value reads it as the strictest.
CREATE TABLE IF NOT EXISTS session_bounds (
  agent       TEXT NOT NULL,
  session_id  TEXT NOT NULL,
  label       TEXT,
  topics      TEXT NOT NULL DEFAULT '[]',
  read_scope  TEXT NOT NULL DEFAULT 'all',
  write_scope TEXT NOT NULL DEFAULT 'any',
  share       TEXT NOT NULL DEFAULT 'allow',
  declared_at TEXT NOT NULL,
  PRIMARY KEY (agent, session_id)
) WITHOUT ROWID;
