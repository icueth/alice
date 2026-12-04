//! Forward-only, numbered migrations. A backup is taken before migrating an existing database.

use crate::error::{AliceError, Result};
use crate::ids::now_rfc3339;
use rusqlite::{Connection, params};
use std::collections::HashSet;
use std::path::Path;

const MIGRATIONS: &[(i64, &str)] = &[
    (1, include_str!("sql/0001_init.sql")),
    (2, include_str!("sql/0002_events_reviews.sql")),
    (3, include_str!("sql/0003_judge.sql")),
    (4, include_str!("sql/0004_import.sql")),
    (5, include_str!("sql/0005_project_merge.sql")),
    (6, include_str!("sql/0006_project_rules.sql")),
    (7, include_str!("sql/0007_capture.sql")),
    (8, include_str!("sql/0008_distill_rank.sql")),
];

pub const CURRENT_VERSION: i64 = 8;

/// Tables added without a schema version, created (if missing) at every open, after the
/// numbered migrations. A numbered migration would make every older build refuse the database
/// (`schema vN is newer than this build`, read-only); these only add a table an older build never
/// reads, so going back to an older binary keeps working and the table waits, untouched, for the
/// newer one. Only `CREATE ... IF NOT EXISTS` belongs here: nothing that changes an existing
/// table or what an older build reads.
const ADDITIVE: &[&str] = &[
    include_str!("sql/additive_gate_log.sql"),
    include_str!("sql/additive_gate_labels.sql"),
    include_str!("sql/additive_session_bounds.sql"),
];

// CURRENT_VERSION must name the newest migration.
const _: () = assert!(MIGRATIONS[MIGRATIONS.len() - 1].0 == CURRENT_VERSION);

pub fn migrate(conn: &mut Connection, db_path: &Path) -> Result<usize> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
    )?;
    let applied: HashSet<i64> = {
        let mut stmt = conn.prepare("SELECT version FROM schema_migrations")?;
        stmt.query_map([], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?
    };
    if let Some(&newest) = applied.iter().filter(|&&v| v > CURRENT_VERSION).max() {
        return Err(AliceError::ReadOnly(format!(
            "database schema v{newest} is newer than this build (v{CURRENT_VERSION}); upgrade Alice"
        )));
    }
    let todo: Vec<&(i64, &str)> = MIGRATIONS
        .iter()
        .filter(|(v, _)| !applied.contains(v))
        .collect();
    if todo.is_empty() {
        additive(conn);
        return Ok(0);
    }
    if !applied.is_empty() {
        // Next to the other backups (`<home>/backups`), where rotation finds them.
        let from = applied.iter().max().copied().unwrap_or(0);
        let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
        let dir = db_path.parent().unwrap_or(Path::new(".")).join("backups");
        super::create_private_dir(&dir)?;
        let dest = dir.join(format!("alice-pre-migration-v{from}-{stamp}.db"));
        super::backup_into(conn, &dest)?;
    }
    for (version, sql) in &todo {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
            params![version, now_rfc3339()],
        )?;
        tx.commit()?;
    }
    additive(conn);
    Ok(todo.len())
}

/// The additive tables never stop a database from opening (on a full disk, say): what needs
/// one finds it missing and says so (the read log: `alice doctor`). The next open tries again.
fn additive(conn: &Connection) {
    for sql in ADDITIVE {
        if let Err(e) = conn.execute_batch(sql) {
            tracing::warn!(error = %e, "an additive table could not be made; it is tried again at the next open");
        }
    }
    // A gate_log made by a test build of read guard A1 before `reads` (never released) gets
    // the column; no older build reads the table.
    let lacks_reads = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'gate_log')
               AND NOT EXISTS (SELECT 1 FROM pragma_table_info('gate_log') WHERE name = 'reads')",
            [],
            |r| r.get::<_, bool>(0),
        )
        .unwrap_or(false);
    if lacks_reads
        && let Err(e) =
            conn.execute_batch("ALTER TABLE gate_log ADD COLUMN reads INTEGER NOT NULL DEFAULT 1")
    {
        tracing::warn!(error = %e, "gate_log.reads could not be added; it is tried again at the next open");
    }
}
