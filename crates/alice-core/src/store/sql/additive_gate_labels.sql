-- Read guard A2: marks that make a memory, a raw chunk or a whole project held from a chat's
-- general reads (design §2.2, §2.5). Never content, never a credential: a level, the person's
-- own label text, where the mark came from. Additive and unversioned (see migrations.rs
-- `ADDITIVE`): a build without it ignores the table and keeps opening the database.
--
-- owner_type 'memory' | 'chunk': level 'normal' | 'sensitive' (source 'person').
-- owner_type 'project' (owner_id = projects.id): level 'outside' | 'outside-hide-titles' | 'always'
-- (source 'person'). A build that does not know a level fails to read the marks (fail closed).
-- Later steps add rows of their own sources (the rules' cache), keyed by source.
CREATE TABLE IF NOT EXISTS gate_labels (
  owner_type    TEXT NOT NULL,
  owner_id      TEXT NOT NULL,
  content_hash  TEXT,
  rules_version INTEGER,
  level         TEXT NOT NULL,
  categories    TEXT,
  label         TEXT,
  source        TEXT NOT NULL,
  decided_at    TEXT NOT NULL,
  PRIMARY KEY (owner_type, owner_id, source)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS gate_labels_source ON gate_labels(source, owner_type);
