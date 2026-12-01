//! Read guard A2: the marks of the gate (`gate_labels`, an additive table; design §2.2, §2.5).
//!
//! A person marks a memory or a raw chunk `normal` or `sensitive` (`alice label set`), or a
//! whole project `outside` (held from the chats of other projects) or `always` (held from every
//! chat's general reads). The table never holds content: a level, the person's own label text,
//! where the mark came from and when. A mark stays across edits of the item.

use crate::error::{AliceError, Result};
use crate::held::label_text;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Where a mark came from. Only a person's marks exist in A2.
pub const SOURCE_PERSON: &str = "person";

/// What a mark is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OwnerType {
    Memory,
    Chunk,
    Project,
}

impl OwnerType {
    pub fn as_str(self) -> &'static str {
        match self {
            OwnerType::Memory => "memory",
            OwnerType::Chunk => "chunk",
            OwnerType::Project => "project",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "memory" => OwnerType::Memory,
            "chunk" => OwnerType::Chunk,
            "project" => OwnerType::Project,
            _ => return None,
        })
    }
}

/// A person's mark on one memory or chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ItemLevel {
    Normal,
    Sensitive,
}

impl ItemLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            ItemLevel::Normal => "normal",
            ItemLevel::Sensitive => "sensitive",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim() {
            "normal" => ItemLevel::Normal,
            "sensitive" => ItemLevel::Sensitive,
            _ => return None,
        })
    }
}

/// A project's mark. `off` is no mark at all.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ProjectLevel {
    /// Held when a chat of another project reads it (a chat in `global` counts as another).
    Outside,
    /// `outside --hide-titles`: held as `outside`, and its labels show no title and no topics
    /// (in any chat). Stricter than `outside`: going back to `outside` is a lowering.
    ///
    /// Stored as its own level value ([`OUTSIDE_HIDDEN`]) so that an A2 build that predates it
    /// (3aff021) fails to read the marks and holds every item (fail closed), instead of
    /// reading it as `outside` and showing titles.
    OutsideHidden,
    /// Held from every chat's general reads, the project's own included.
    Always,
}

/// The stored level of [`ProjectLevel::OutsideHidden`].
pub const OUTSIDE_HIDDEN: &str = "outside-hide-titles";

impl ProjectLevel {
    /// The level as stored in `gate_labels.level` (and accepted back by [`parse`](Self::parse)).
    pub fn as_str(self) -> &'static str {
        match self {
            ProjectLevel::Outside => "outside",
            ProjectLevel::OutsideHidden => OUTSIDE_HIDDEN,
            ProjectLevel::Always => "always",
        }
    }

    /// The level as people read it (`alice label list`, `alice gate why`, a mark's change).
    pub fn display(self) -> &'static str {
        match self {
            ProjectLevel::Outside => "outside",
            ProjectLevel::OutsideHidden => "outside (titles hidden)",
            ProjectLevel::Always => "always",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim() {
            "outside" => ProjectLevel::Outside,
            OUTSIDE_HIDDEN => ProjectLevel::OutsideHidden,
            "always" => ProjectLevel::Always,
            _ => return None,
        })
    }

    /// Whether the project's labels show no title (`always`, `outside --hide-titles`).
    pub fn hides_titles(self) -> bool {
        matches!(self, ProjectLevel::OutsideHidden | ProjectLevel::Always)
    }
}

/// A person's mark on an item, as the gate reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemMark {
    pub level: ItemLevel,
    /// The person's own label text (shown instead of the title).
    pub label: Option<String>,
}

/// Every mark the gate needs for one read, loaded in one query.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Marks {
    /// By memory or chunk id (a team memory as `team:<id>`).
    pub items: HashMap<String, ItemMark>,
    /// By project slug.
    pub projects: HashMap<String, ProjectLevel>,
}

impl Marks {
    /// No mark at all: the gate releases everything as stored.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty() && self.projects.is_empty()
    }
}

/// The marks the gate reads (a person's), in one query. Fails when the table cannot be read
/// (the gate then holds every item: fail closed).
pub fn load(conn: &Connection) -> Result<Marks> {
    let mut stmt = conn.prepare_cached(
        "SELECT g.owner_type, g.owner_id, g.level, g.label, p.slug FROM gate_labels g
           LEFT JOIN projects p ON g.owner_type = 'project' AND p.id = g.owner_id
         WHERE g.source = 'person'",
    )?;
    let mut rows = stmt.query([])?;
    let mut m = Marks::default();
    while let Some(r) = rows.next()? {
        let (t, id, level): (String, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
        match OwnerType::parse(&t) {
            Some(OwnerType::Project) => {
                let slug: Option<String> = r.get(4)?;
                let level = ProjectLevel::parse(&level).ok_or_else(|| {
                    AliceError::Other(format!("gate_labels: project {id} has level {level}"))
                })?;
                if let Some(slug) = slug {
                    m.projects.insert(slug, level);
                }
            }
            Some(OwnerType::Memory | OwnerType::Chunk) => {
                let level = ItemLevel::parse(&level).ok_or_else(|| {
                    AliceError::Other(format!("gate_labels: {t} {id} has level {level}"))
                })?;
                m.items.insert(
                    id,
                    ItemMark {
                        level,
                        label: r.get(3)?,
                    },
                );
            }
            None => {
                return Err(AliceError::Other(format!(
                    "gate_labels: unknown owner type {t}"
                )));
            }
        }
    }
    Ok(m)
}

/// One row of `alice label list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LabelRow {
    pub owner_type: OwnerType,
    pub owner_id: String,
    /// The project's slug for a project mark.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// `normal`, `sensitive`, `outside`, `outside (titles hidden)` or `always`.
    pub level: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub source: String,
    pub decided_at: String,
}

/// Every mark, projects first, then by time.
pub fn list(conn: &Connection) -> Result<Vec<LabelRow>> {
    let mut stmt = conn.prepare(
        "SELECT g.owner_type, g.owner_id, p.slug, g.level, g.label, g.source, g.decided_at
           FROM gate_labels g LEFT JOIN projects p ON g.owner_type = 'project' AND p.id = g.owner_id
         ORDER BY g.owner_type = 'project' DESC, g.decided_at, g.owner_id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            LabelRow {
                owner_type: OwnerType::Memory,
                owner_id: r.get(1)?,
                project: r.get(2)?,
                level: r.get(3)?,
                label: r.get(4)?,
                source: r.get(5)?,
                decided_at: r.get(6)?,
            },
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (t, mut l) = row?;
        let Some(t) = OwnerType::parse(&t) else {
            continue;
        };
        if t == OwnerType::Project
            && let Some(p) = ProjectLevel::parse(&l.level)
        {
            l.level = p.display().to_string();
        }
        l.owner_type = t;
        out.push(l);
    }
    Ok(out)
}

/// The person's mark on one item or project, if any.
pub fn get(conn: &Connection, owner_type: OwnerType, owner_id: &str) -> Result<Option<LabelRow>> {
    Ok(list(conn)?.into_iter().find(|l| {
        l.owner_type == owner_type && l.owner_id == owner_id && l.source == SOURCE_PERSON
    }))
}

/// The label text a person gives: one line of at most 160 characters; empty is none.
pub fn clean_label(label: Option<&str>) -> Option<String> {
    label.map(label_text).filter(|l| !l.trim().is_empty())
}

/// Sets a person's mark on a memory or chunk (replacing theirs). `content_hash` is the item's
/// when marked: an edit later keeps the mark.
pub fn set_item(
    conn: &Connection,
    owner_type: OwnerType,
    owner_id: &str,
    level: ItemLevel,
    label: Option<&str>,
    content_hash: Option<&str>,
    now: &str,
) -> Result<()> {
    if owner_type == OwnerType::Project {
        return Err(AliceError::invalid(
            "a project takes outside, always or off",
        ));
    }
    conn.execute(
        "INSERT INTO gate_labels (owner_type, owner_id, content_hash, rules_version, level,
           categories, label, source, decided_at)
         VALUES (?1, ?2, ?3, NULL, ?4, NULL, ?5, 'person', ?6)
         ON CONFLICT (owner_type, owner_id, source) DO UPDATE SET
           content_hash = excluded.content_hash, level = excluded.level,
           label = excluded.label, decided_at = excluded.decided_at",
        params![
            owner_type.as_str(),
            owner_id,
            content_hash,
            level.as_str(),
            clean_label(label),
            now
        ],
    )?;
    Ok(())
}

/// Removes a person's mark on a memory or chunk; whether there was one.
pub fn clear_item(conn: &Connection, owner_type: OwnerType, owner_id: &str) -> Result<bool> {
    Ok(conn.execute(
        "DELETE FROM gate_labels WHERE owner_type = ?1 AND owner_id = ?2 AND source = 'person'",
        params![owner_type.as_str(), owner_id],
    )? > 0)
}

/// Sets (or with `None`, removes) a project's mark, by the project's id.
pub fn set_project(
    conn: &Connection,
    project_id: &str,
    level: Option<ProjectLevel>,
    now: &str,
) -> Result<()> {
    match level {
        None => {
            conn.execute(
                "DELETE FROM gate_labels WHERE owner_type = 'project' AND owner_id = ?1 AND source = 'person'",
                [project_id],
            )?;
        }
        Some(l) => {
            conn.execute(
                "INSERT INTO gate_labels (owner_type, owner_id, content_hash, rules_version, level,
                   categories, label, source, decided_at)
                 VALUES ('project', ?1, NULL, NULL, ?2, NULL, NULL, 'person', ?3)
                 ON CONFLICT (owner_type, owner_id, source) DO UPDATE SET
                   level = excluded.level, decided_at = excluded.decided_at",
                params![project_id, l.as_str(), now],
            )?;
        }
    }
    Ok(())
}

/// The project mark of `project_id`, if any. A stored level this build does not know (a newer
/// build's) is an error, never "no mark": a change or a merge must not overwrite or drop a
/// stricter mark it cannot rank (fail closed, T-17).
pub fn project_level(conn: &Connection, project_id: &str) -> Result<Option<ProjectLevel>> {
    let l: Option<String> = conn
        .query_row(
            "SELECT level FROM gate_labels WHERE owner_type = 'project' AND owner_id = ?1 AND source = 'person'",
            [project_id],
            |r| r.get(0),
        )
        .optional()?;
    l.as_deref().map(parse_project_level).transpose()
}

/// A stored project level; an unknown one is an error (see [`project_level`]).
pub fn parse_project_level(level: &str) -> Result<ProjectLevel> {
    ProjectLevel::parse(level).ok_or_else(|| {
        AliceError::Other(format!(
            "gate_labels: a project mark has level {level}, which this build does not know (a newer build set it); change it with that build"
        ))
    })
}

/// A person's mark on a memory or chunk, if any. An unknown stored level is an error, as for
/// [`project_level`].
pub fn item_level(
    conn: &Connection,
    owner_type: OwnerType,
    owner_id: &str,
) -> Result<Option<ItemLevel>> {
    let l: Option<String> = conn
        .query_row(
            "SELECT level FROM gate_labels WHERE owner_type = ?1 AND owner_id = ?2 AND source = 'person'",
            params![owner_type.as_str(), owner_id],
            |r| r.get(0),
        )
        .optional()?;
    l.map(|l| {
        ItemLevel::parse(&l).ok_or_else(|| {
            AliceError::Other(format!(
                "gate_labels: {} {owner_id} has level {l}, which this build does not know (a newer build set it); change it with that build",
                owner_type.as_str()
            ))
        })
    })
    .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::ProjectRef;
    use crate::store::{open_writer, projects};

    #[test]
    fn marks_load_in_one_query_and_survive_reopening() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("a.db");
        let c = open_writer(&db).unwrap();
        let bank = projects::upsert_project(
            &c,
            &ProjectRef {
                key: "test/bank".into(),
                slug: "bank".into(),
                name: "bank".into(),
                root: None,
                remote: None,
            },
        )
        .unwrap();
        assert!(load(&c).unwrap().is_empty());
        set_item(
            &c,
            OwnerType::Memory,
            "M1",
            ItemLevel::Sensitive,
            Some("a\nlabel"),
            None,
            "t",
        )
        .unwrap();
        set_item(
            &c,
            OwnerType::Chunk,
            "C1",
            ItemLevel::Normal,
            None,
            None,
            "t",
        )
        .unwrap();
        set_project(&c, &bank.id, Some(ProjectLevel::Outside), "t").unwrap();
        drop(c);
        let c = open_writer(&db).unwrap();
        let m = load(&c).unwrap();
        assert_eq!(m.items["M1"].level, ItemLevel::Sensitive);
        assert_eq!(m.items["M1"].label.as_deref(), Some("a label"));
        assert_eq!(m.items["C1"].level, ItemLevel::Normal);
        assert_eq!(m.projects["bank"], ProjectLevel::Outside);
        set_project(&c, &bank.id, Some(ProjectLevel::Always), "t2").unwrap();
        assert_eq!(
            project_level(&c, &bank.id).unwrap(),
            Some(ProjectLevel::Always)
        );
        assert_eq!(list(&c).unwrap()[0].project.as_deref(), Some("bank"));
        set_project(&c, &bank.id, None, "t3").unwrap();
        assert!(clear_item(&c, OwnerType::Memory, "M1").unwrap());
        assert!(!clear_item(&c, OwnerType::Memory, "M1").unwrap());
        let m = load(&c).unwrap();
        assert!(m.projects.is_empty() && m.items.len() == 1);
    }

    /// `outside --hide-titles` is its own stored value, read back as such, shown as `outside
    /// (titles hidden)`, ranked between `outside` and `always`; a level this build does not know
    /// fails the whole load (fail closed), as 3aff021 fails on this one.
    #[test]
    fn hidden_titles_are_their_own_level() {
        let d = tempfile::tempdir().unwrap();
        let c = open_writer(&d.path().join("a.db")).unwrap();
        let p = projects::upsert_project(
            &c,
            &ProjectRef {
                key: "test/kbiz".into(),
                slug: "kbiz".into(),
                name: "kbiz".into(),
                root: None,
                remote: None,
            },
        )
        .unwrap();
        set_project(&c, &p.id, Some(ProjectLevel::OutsideHidden), "t").unwrap();
        let raw: String = c
            .query_row("SELECT level FROM gate_labels", [], |r| r.get(0))
            .unwrap();
        assert_eq!(raw, OUTSIDE_HIDDEN);
        assert_eq!(
            load(&c).unwrap().projects["kbiz"],
            ProjectLevel::OutsideHidden
        );
        assert_eq!(list(&c).unwrap()[0].level, "outside (titles hidden)");
        assert!(ProjectLevel::Outside < ProjectLevel::OutsideHidden);
        assert!(ProjectLevel::OutsideHidden < ProjectLevel::Always);
        assert!(
            ProjectLevel::OutsideHidden.hides_titles() && !ProjectLevel::Outside.hides_titles()
        );
        c.execute(
            "UPDATE gate_labels SET level = 'outside-from-the-future'",
            [],
        )
        .unwrap();
        assert!(load(&c).is_err());
        // Every reader of one mark fails on it too, never "no mark" (T-17).
        assert!(project_level(&c, &p.id).is_err());
        set_item(
            &c,
            OwnerType::Memory,
            "M1",
            ItemLevel::Sensitive,
            None,
            None,
            "t",
        )
        .unwrap();
        c.execute(
            "UPDATE gate_labels SET level = 'secret' WHERE owner_type = 'memory'",
            [],
        )
        .unwrap();
        assert!(item_level(&c, OwnerType::Memory, "M1").is_err());
        assert_eq!(item_level(&c, OwnerType::Memory, "M2").unwrap(), None);
    }

    /// A table that cannot be read is an error, never "no marks" (the gate fails closed).
    #[test]
    fn an_unreadable_table_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        let c = open_writer(&d.path().join("a.db")).unwrap();
        c.execute_batch("DROP TABLE gate_labels; CREATE VIEW gate_labels AS SELECT 1 AS x;")
            .unwrap();
        assert!(load(&c).is_err());
    }
}
