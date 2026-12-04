//! What a captured session's launcher declared for it (Alula design `alice-core`, AL-2): the
//! `session_bounds` table. The values are kept as text, as they were declared; what they mean,
//! and which of two is stricter, is the daemon's to say (`alice_daemon::gate::Bounds`).
//!
//! The table is additive (`migrations.rs`): on a database where it could not be made, a read
//! fails, and the caller fails closed.

use crate::error::{AliceError, Result};
use crate::ids::now_rfc3339;
use rusqlite::{Connection, OptionalExtension, params};

/// One session's row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionBounds {
    /// The session its launcher named, when it is not the agent's own session id.
    pub label: Option<String>,
    /// The declared topics, as declared.
    pub topics: Vec<String>,
    pub read_scope: String,
    pub write_scope: String,
    pub share: String,
}

/// The row of the session `session` of `agent`; `None` when its launcher declared nothing.
/// Topics that cannot be read fail the read: the caller does not guess.
pub fn get(conn: &Connection, agent: &str, session: &str) -> Result<Option<SessionBounds>> {
    let row = conn
        .prepare_cached(
            "SELECT label, topics, read_scope, write_scope, share FROM session_bounds
             WHERE agent = ?1 AND session_id = ?2",
        )?
        .query_row(params![agent, session], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .optional()?;
    let Some((label, topics, read_scope, write_scope, share)) = row else {
        return Ok(None);
    };
    Ok(Some(SessionBounds {
        label,
        topics: serde_json::from_str(&topics).map_err(|e| {
            AliceError::Other(format!(
                "the topics declared for session {session} of {agent} cannot be read: {e}"
            ))
        })?,
        read_scope,
        write_scope,
        share,
    }))
}

/// Stores the row of the session `session` of `agent`, in place of the one it had.
pub fn put(conn: &Connection, agent: &str, session: &str, b: &SessionBounds) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO session_bounds
            (agent, session_id, label, topics, read_scope, write_scope, share, declared_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(agent, session_id) DO UPDATE SET
            label = excluded.label, topics = excluded.topics, read_scope = excluded.read_scope,
            write_scope = excluded.write_scope, share = excluded.share",
    )?
    .execute(params![
        agent,
        session,
        b.label,
        serde_json::to_string(&b.topics).map_err(|e| AliceError::Other(e.to_string()))?,
        b.read_scope,
        b.write_scope,
        b.share,
        now_rfc3339()
    ])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::open_writer;

    #[test]
    fn a_row_is_kept_per_agent_session_and_replaced_whole() {
        let d = tempfile::tempdir().unwrap();
        let c = open_writer(&d.path().join("a.db")).unwrap();
        assert_eq!(get(&c, "claude-code", "s1").unwrap(), None);
        let first = SessionBounds {
            label: Some("pane-7".into()),
            topics: vec!["alula:bot:coder".into()],
            read_scope: "project+global".into(),
            write_scope: "private".into(),
            share: "deny".into(),
        };
        put(&c, "claude-code", "s1", &first).unwrap();
        assert_eq!(get(&c, "claude-code", "s1").unwrap(), Some(first.clone()));
        assert_eq!(
            get(&c, "codex", "s1").unwrap(),
            None,
            "another agent's session"
        );
        assert_eq!(get(&c, "claude-code", "s2").unwrap(), None);
        let second = SessionBounds {
            write_scope: "none".into(),
            topics: Vec::new(),
            ..first
        };
        put(&c, "claude-code", "s1", &second).unwrap();
        assert_eq!(get(&c, "claude-code", "s1").unwrap(), Some(second));
    }

    #[test]
    fn topics_that_cannot_be_read_fail_the_read() {
        let d = tempfile::tempdir().unwrap();
        let c = open_writer(&d.path().join("a.db")).unwrap();
        c.execute(
            "INSERT INTO session_bounds (agent, session_id, topics, declared_at)
             VALUES ('codex', 's', 'not json', 'now')",
            [],
        )
        .unwrap();
        assert!(get(&c, "codex", "s").is_err());
    }
}
