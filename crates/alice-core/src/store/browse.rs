//! Browsing memories without a query (AL-1): a filtered, paged list with counts per filter
//! value (facet counts), for a management page. `recall` ranks by a query; this lists in a
//! fixed order (newest first) and pages with a cursor, so every memory of a filter can be
//! reached, archived, superseded and trashed ones too.

use crate::error::{AliceError, Result};
use crate::model::{Kind, Memory, Status};
use crate::normalize::normalize_topic;
use crate::store::memories;
use crate::store::projects;
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::Connection;
use rusqlite::params_from_iter;
use rusqlite::types::Value;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Items per page when the request names no limit.
pub const DEFAULT_LIST_LIMIT: usize = 50;
/// The most items one page holds.
pub const MAX_LIST_LIMIT: usize = 200;
/// The most values a facet lists (its largest counts first); the others are summed in `other`.
pub const MAX_FACET_VALUES: usize = 50;
/// The most values a comma-separated filter takes.
const MAX_FILTER_VALUES: usize = 20;

const ALL_STATUSES: [Status; 5] = [
    Status::Pending,
    Status::Active,
    Status::Superseded,
    Status::Archived,
    Status::Trashed,
];

/// The filters of a list, as the query string gives them. Every filter narrows the list; a
/// comma-separated `kind` or `status` matches any of its values, a comma-separated `topic`
/// needs all of them.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct MemoryFilter {
    /// A project slug or alias.
    #[serde(default)]
    pub project: Option<String>,
    /// Kinds, comma-separated (`fact,decision`).
    #[serde(default)]
    pub kind: Option<String>,
    /// Statuses, comma-separated (`active,archived`), or `all`. Default: `active`.
    #[serde(default)]
    pub status: Option<String>,
    /// The writing agent (`author_agent`), exactly.
    #[serde(default)]
    pub author: Option<String>,
    /// The writing session (`author_session`), exactly.
    #[serde(default)]
    pub session: Option<String>,
    /// Topics, comma-separated; a memory must carry every one.
    #[serde(default)]
    pub topic: Option<String>,
    /// `true`: only team memories; `false`: only private ones. This daemon's store holds one
    /// side only (the team store's are all shared, a person's all private). A string, as a
    /// query string flattened into a request carries no booleans.
    #[serde(default)]
    pub shared: Option<String>,
    /// Created at or after this time (RFC 3339 or YYYY-MM-DD).
    #[serde(default)]
    pub since: Option<String>,
    /// Created before this time (RFC 3339 or YYYY-MM-DD).
    #[serde(default)]
    pub before: Option<String>,
}

/// `GET /api/v1/memories`: the filters, a page size and the cursor of the page before.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ListQuery {
    #[serde(flatten)]
    pub filter: MemoryFilter,
    /// The `next_cursor` of the page before; absent for the first page.
    #[serde(default)]
    pub cursor: Option<String>,
    /// Items per page, 1–200 (default 50).
    #[serde(default)]
    pub limit: Option<usize>,
    /// Count per filter value (default: on the first page only).
    #[serde(default)]
    pub facets: Option<bool>,
}

/// One memory of a list: its fields, with the start of its body instead of the whole body
/// (`/api/v1/get` gives the rest).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ListItem {
    pub id: String,
    pub project: String,
    pub kind: Kind,
    pub title: String,
    /// The first 200 characters of the body.
    pub snippet: String,
    pub topics: Vec<String>,
    pub importance: u8,
    pub status: Status,
    pub author: crate::model::Author,
    pub origin: crate::model::Origin,
    pub created_at: String,
    pub updated_at: String,
    /// The memory is in the team store.
    pub shared: bool,
    /// Set when the read guard held this item back: the title is the label, the snippet empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<crate::held::Held>,
}

/// Characters of the body a list item shows.
pub const SNIPPET_CHARS: usize = 200;

impl ListItem {
    pub fn from_memory(m: Memory, shared: bool) -> Self {
        let snippet = match m.body.char_indices().nth(SNIPPET_CHARS) {
            Some((end, _)) => format!("{}…", &m.body[..end]),
            None => m.body.clone(),
        };
        Self {
            id: m.id,
            project: m.project,
            kind: m.kind,
            title: m.title,
            snippet,
            topics: m.topics,
            importance: m.importance,
            status: m.status,
            author: m.author,
            origin: m.origin,
            created_at: m.created_at,
            updated_at: m.updated_at,
            shared,
            held: None,
        }
    }
}

/// How many memories hold one value of a filter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FacetCount {
    pub value: String,
    pub count: u64,
}

/// Counts per value of each filter. A filter's own counts leave its own selection out (so a
/// page filtered to one project still shows how many the other projects hold), except `topic`,
/// whose counts are within the current list (topics narrow together). `author` and `session`
/// count only memories that name one. At most [`MAX_FACET_VALUES`] values each, largest first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Facets {
    pub project: Vec<FacetCount>,
    pub kind: Vec<FacetCount>,
    pub status: Vec<FacetCount>,
    pub author: Vec<FacetCount>,
    pub session: Vec<FacetCount>,
    pub topic: Vec<FacetCount>,
    /// `true` (team) and `false` (private).
    pub shared: Vec<FacetCount>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ListResponse {
    pub items: Vec<ListItem>,
    /// How many memories the filters match, over all pages.
    pub total: u64,
    /// Pass it as `cursor` for the next page; absent on the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facets: Option<Facets>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dim {
    Project,
    Kind,
    Status,
    Author,
    Session,
    Topic,
    Time,
}

struct Clause {
    dim: Dim,
    sql: String,
    params: Vec<Value>,
}

/// A filter checked and turned into SQL over `memories m`.
pub struct Compiled {
    clauses: Vec<Clause>,
    /// The project asked for was not found: the list is empty (its facets are not).
    pub unknown_project: Option<String>,
}

fn split(raw: &str, what: &str) -> Result<Vec<String>> {
    let vals: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    if vals.len() > MAX_FILTER_VALUES {
        return Err(AliceError::invalid(format!(
            "too many values for {what} ({}); name at most {MAX_FILTER_VALUES}",
            vals.len()
        )));
    }
    Ok(vals)
}

fn time_bound(raw: &str, what: &str) -> Result<String> {
    let s = raw.trim();
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Ok(t
            .with_timezone(&Utc)
            .to_rfc3339_opts(SecondsFormat::Millis, true));
    }
    if chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok() {
        return Ok(s.to_string());
    }
    Err(AliceError::invalid(format!(
        "{what} \"{s}\" is not a date; use YYYY-MM-DD or an RFC 3339 time"
    )))
}

/// The statuses a `status` filter names (`None`: the default, `active`).
pub fn statuses(raw: Option<&str>) -> Result<Vec<Status>> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(vec![Status::Active]);
    };
    if raw.eq_ignore_ascii_case("all") {
        return Ok(ALL_STATUSES.to_vec());
    }
    split(raw, "status")?
        .iter()
        .map(|s| {
            Status::parse(s).ok_or_else(|| {
                AliceError::invalid(format!(
                    "unknown status \"{s}\"; use pending, active, superseded, archived, trashed or all"
                ))
            })
        })
        .collect()
}

fn placeholders(n: usize) -> String {
    vec!["?"; n].join(",")
}

impl MemoryFilter {
    /// The `shared` filter, checked.
    pub fn shared(&self) -> Result<Option<bool>> {
        match self.shared.as_deref().map(str::trim) {
            None | Some("") => Ok(None),
            Some("true" | "1") => Ok(Some(true)),
            Some("false" | "0") => Ok(Some(false)),
            Some(other) => Err(AliceError::invalid(format!(
                "shared \"{other}\" is not true or false"
            ))),
        }
    }

    /// Check the filter and turn it into SQL. The `shared` filter is the caller's: the store
    /// does not know which side it is.
    pub fn compile(&self, conn: &Connection) -> Result<Compiled> {
        self.shared()?;
        let mut clauses = Vec::new();
        let mut unknown_project = None;
        if let Some(p) = self
            .project
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match projects::resolve_slug(conn, p)? {
                Some(rp) => clauses.push(Clause {
                    dim: Dim::Project,
                    sql: "m.project_id = ?".into(),
                    params: vec![Value::Text(rp.id)],
                }),
                None => unknown_project = Some(p.to_string()),
            }
        }
        if let Some(raw) = self.kind.as_deref() {
            let kinds = split(raw, "kind")?
                .iter()
                .map(|k| {
                    Kind::parse(k)
                        .map(|k| k.as_str().to_string())
                        .ok_or_else(|| {
                            AliceError::invalid(format!(
                                "unknown kind \"{k}\"; use {}",
                                Kind::ALL.map(|k| k.as_str()).join(", ")
                            ))
                        })
                })
                .collect::<Result<Vec<_>>>()?;
            if !kinds.is_empty() {
                clauses.push(Clause {
                    dim: Dim::Kind,
                    sql: format!("m.kind IN ({})", placeholders(kinds.len())),
                    params: kinds.into_iter().map(Value::Text).collect(),
                });
            }
        }
        let st = statuses(self.status.as_deref())?;
        if st.len() < ALL_STATUSES.len() {
            clauses.push(Clause {
                dim: Dim::Status,
                sql: format!("m.status IN ({})", placeholders(st.len())),
                params: st
                    .iter()
                    .map(|s| Value::Text(s.as_str().to_string()))
                    .collect(),
            });
        }
        if let Some(a) = self
            .author
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            clauses.push(Clause {
                dim: Dim::Author,
                sql: "m.author_agent = ?".into(),
                params: vec![Value::Text(a.to_string())],
            });
        }
        if let Some(s) = self
            .session
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            clauses.push(Clause {
                dim: Dim::Session,
                sql: "m.author_session = ?".into(),
                params: vec![Value::Text(s.to_string())],
            });
        }
        if let Some(raw) = self.topic.as_deref() {
            for t in split(raw, "topic")? {
                // Stored topics are normalized: the filter is too.
                let topic = normalize_topic(&t).ok_or_else(|| {
                    AliceError::invalid(format!("topic \"{t}\" has no letters or digits"))
                })?;
                // `IN`, not a correlated `EXISTS`: SQLite then starts from the topic's rows
                // (`memory_topics_topic`) and looks each memory up by id. `EXISTS` made it read
                // every memory and ask its topics row by row, the whole table on each list and
                // count (Alula T-612: 0.9-1.3 s cold on 18k memories, 3-9 ms this way).
                clauses.push(Clause {
                    dim: Dim::Topic,
                    sql: "m.id IN (SELECT memory_id FROM memory_topics WHERE topic = ?)".into(),
                    params: vec![Value::Text(topic)],
                });
            }
        }
        if let Some(s) = self.since.as_deref().filter(|s| !s.trim().is_empty()) {
            clauses.push(Clause {
                dim: Dim::Time,
                sql: "m.created_at >= ?".into(),
                params: vec![Value::Text(time_bound(s, "since")?)],
            });
        }
        if let Some(b) = self.before.as_deref().filter(|s| !s.trim().is_empty()) {
            clauses.push(Clause {
                dim: Dim::Time,
                sql: "m.created_at < ?".into(),
                params: vec![Value::Text(time_bound(b, "before")?)],
            });
        }
        Ok(Compiled {
            clauses,
            unknown_project,
        })
    }
}

impl Compiled {
    /// Keeps the `topic` filter from matching a memory of a project whose topics the reader may
    /// not see (`hidden`, the read guard's; `None`: no topic may be seen, so a topic filter
    /// matches nothing). Without it a count would say whether such a project has a topic its
    /// labels hide. A filter without a topic is unchanged.
    pub fn hide_topics_of(&mut self, hidden: Option<&[String]>) {
        for c in self.clauses.iter_mut().filter(|c| c.dim == Dim::Topic) {
            match hidden {
                None => {
                    c.sql = "0".into();
                    c.params.clear();
                }
                Some([]) => {}
                Some(hidden) => {
                    c.sql = format!(
                        "({} AND m.project_id NOT IN (SELECT id FROM projects WHERE slug IN ({})))",
                        c.sql,
                        placeholders(hidden.len())
                    );
                    c.params.extend(hidden.iter().cloned().map(Value::Text));
                }
            }
        }
    }

    /// Whether the filter names a topic.
    pub fn has_topic(&self) -> bool {
        self.clauses.iter().any(|c| c.dim == Dim::Topic)
    }

    /// `WHERE …` of every clause but those of `skip`.
    fn where_sql(&self, skip: Option<Dim>) -> (String, Vec<Value>) {
        let mut sql = Vec::new();
        let mut params = Vec::new();
        if self.unknown_project.is_some() && skip != Some(Dim::Project) {
            sql.push("0".to_string());
        }
        for c in self.clauses.iter().filter(|c| Some(c.dim) != skip) {
            sql.push(c.sql.clone());
            params.extend(c.params.iter().cloned());
        }
        if sql.is_empty() {
            ("WHERE 1".into(), params)
        } else {
            (format!("WHERE {}", sql.join(" AND ")), params)
        }
    }

    /// How many memories match.
    pub fn count(&self, conn: &Connection) -> Result<u64> {
        let (w, p) = self.where_sql(None);
        let n: i64 = conn.query_row(
            &format!("SELECT COUNT(*) FROM memories m {w}"),
            params_from_iter(p),
            |r| r.get(0),
        )?;
        Ok(n as u64)
    }

    /// One page, newest first (`created_at`, then `seq`), after `cursor`. Returns the
    /// memories (topics loaded) and the cursor of the next page.
    pub fn page(
        &self,
        conn: &Connection,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<Memory>, Option<String>)> {
        let (w, mut p) = self.where_sql(None);
        let mut sql = format!("SELECT m.seq, m.created_at FROM memories m {w}");
        if let Some(c) = cursor.map(str::trim).filter(|c| !c.is_empty()) {
            let (at, seq) = parse_cursor(c)?;
            sql.push_str(" AND (m.created_at < ? OR (m.created_at = ? AND m.seq < ?))");
            p.push(Value::Text(at.clone()));
            p.push(Value::Text(at));
            p.push(Value::Integer(seq));
        }
        sql.push_str(" ORDER BY m.created_at DESC, m.seq DESC LIMIT ?");
        p.push(Value::Integer(limit as i64 + 1));
        let mut stmt = conn.prepare(&sql)?;
        let mut rows: Vec<(i64, String)> = stmt
            .query_map(params_from_iter(p), |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let next = if rows.len() > limit {
            rows.truncate(limit);
            rows.last().map(|(seq, at)| format!("{at}|{seq}"))
        } else {
            None
        };
        let seqs: Vec<i64> = rows.iter().map(|(s, _)| *s).collect();
        let found = memories::get_by_seqs(conn, &seqs)?;
        Ok((found.into_iter().map(|(_, m)| m).collect(), next))
    }

    /// Every memory that matches, newest first, up to `cap` (and whether there were more).
    pub fn all(&self, conn: &Connection, cap: usize) -> Result<(Vec<Memory>, bool)> {
        let (found, next) = self.page(conn, None, cap)?;
        Ok((found, next.is_some()))
    }

    fn group(
        &self,
        conn: &Connection,
        skip: Option<Dim>,
        select: &str,
        from: &str,
        extra: &str,
        extra_params: &[Value],
    ) -> Result<Vec<FacetCount>> {
        let (w, mut p) = self.where_sql(skip);
        p.extend(extra_params.iter().cloned());
        let sql = format!(
            "SELECT {select} AS v, COUNT(*) AS n FROM {from} {w} {extra} GROUP BY v ORDER BY n DESC, v LIMIT {MAX_FACET_VALUES}"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_from_iter(p), |r| {
                Ok(FacetCount {
                    value: r.get(0)?,
                    count: r.get::<_, i64>(1)? as u64,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// The counts per filter value; `shared` is left for the caller. `topics_hidden` names the
    /// projects whose topics the reader may not see (the read guard's); `None`: no topic may be
    /// shown, so the topic counts are empty.
    pub fn facets(&self, conn: &Connection, topics_hidden: Option<&[String]>) -> Result<Facets> {
        let joined = "memories m JOIN projects p ON p.id = m.project_id";
        let topic = match topics_hidden {
            None => Vec::new(),
            Some(hidden) => {
                let extra = if hidden.is_empty() {
                    String::new()
                } else {
                    format!("AND p.slug NOT IN ({})", placeholders(hidden.len()))
                };
                let params: Vec<Value> = hidden.iter().cloned().map(Value::Text).collect();
                self.group(
                    conn,
                    None,
                    "mt.topic",
                    "memories m JOIN projects p ON p.id = m.project_id JOIN memory_topics mt ON mt.memory_id = m.id",
                    &extra,
                    &params,
                )?
            }
        };
        Ok(Facets {
            project: self.group(conn, Some(Dim::Project), "p.slug", joined, "", &[])?,
            kind: self.group(conn, Some(Dim::Kind), "m.kind", "memories m", "", &[])?,
            status: self.group(conn, Some(Dim::Status), "m.status", "memories m", "", &[])?,
            author: self.group(
                conn,
                Some(Dim::Author),
                "m.author_agent",
                "memories m",
                "AND m.author_agent IS NOT NULL",
                &[],
            )?,
            session: self.group(
                conn,
                Some(Dim::Session),
                "m.author_session",
                "memories m",
                "AND m.author_session IS NOT NULL",
                &[],
            )?,
            topic,
            shared: Vec::new(),
        })
    }
}

fn parse_cursor(c: &str) -> Result<(String, i64)> {
    let bad = || {
        AliceError::invalid(format!(
            "cursor \"{c}\" is not one a list gave; pass next_cursor from the page before, or none for the first page"
        ))
    };
    let (at, seq) = c.rsplit_once('|').ok_or_else(bad)?;
    let seq: i64 = seq.parse().map_err(|_| bad())?;
    if at.is_empty() {
        return Err(bad());
    }
    Ok((at.to_string(), seq))
}

/// The page size a request asks for, checked.
pub fn page_limit(limit: Option<usize>) -> Result<usize> {
    match limit {
        None => Ok(DEFAULT_LIST_LIMIT),
        Some(n) if (1..=MAX_LIST_LIMIT).contains(&n) => Ok(n),
        Some(n) => Err(AliceError::invalid(format!(
            "limit {n} is out of range; use 1 to {MAX_LIST_LIMIT}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Author;
    use crate::project::ProjectRef;
    use crate::store::memories::{NewMemoryInput, insert, prepare};
    use crate::store::open_writer;

    fn db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let conn = open_writer(&dir.path().join("alice.db")).unwrap();
        (dir, conn)
    }

    fn add(
        conn: &Connection,
        project: &str,
        content: &str,
        kind: Kind,
        topics: &[&str],
        agent: &str,
    ) -> String {
        let p = projects::upsert_project(
            conn,
            &ProjectRef {
                key: format!("k-{project}"),
                slug: project.into(),
                name: project.into(),
                root: None,
                remote: None,
            },
        )
        .unwrap();
        let input = NewMemoryInput {
            content: content.into(),
            kind: Some(kind),
            topics: topics.iter().map(|t| t.to_string()).collect(),
            author: Author {
                agent: Some(agent.into()),
                session: Some(format!("s-{agent}")),
                ..Default::default()
            },
            ..Default::default()
        };
        let m = prepare(input, &p, "0".into()).unwrap();
        match insert(conn, &m).unwrap() {
            // A new memory waits for its judge as `pending`; these are judged.
            memories::InsertOutcome::New { id, seq } => {
                memories::set_status_by_seq(conn, seq, Status::Active).unwrap();
                id
            }
            other => panic!("{other:?}"),
        }
    }

    fn f(conn: &Connection, filter: MemoryFilter) -> Compiled {
        filter.compile(conn).unwrap()
    }

    #[test]
    fn filters_narrow_and_pages_reach_every_memory() {
        let (_d, c) = db();
        let mut ids = Vec::new();
        for i in 0..7 {
            ids.push(add(
                &c,
                "a",
                &format!("note {i}"),
                Kind::Fact,
                &["x"],
                "claude-code",
            ));
        }
        add(
            &c,
            "b",
            "other project",
            Kind::Decision,
            &["x", "y"],
            "codex",
        );
        let all = f(&c, MemoryFilter::default());
        assert_eq!(all.count(&c).unwrap(), 8);
        let only_a = f(
            &c,
            MemoryFilter {
                project: Some("a".into()),
                ..Default::default()
            },
        );
        assert_eq!(only_a.count(&c).unwrap(), 7);
        // Pages of 3 reach all 7, each once, newest first.
        let mut seen = Vec::new();
        let mut cursor = None;
        loop {
            let (page, next) = only_a.page(&c, cursor.as_deref(), 3).unwrap();
            seen.extend(page.into_iter().map(|m| m.id));
            match next {
                Some(n) => cursor = Some(n),
                None => break,
            }
        }
        let mut expected = ids.clone();
        expected.reverse();
        assert_eq!(seen, expected);
        let both_topics = f(
            &c,
            MemoryFilter {
                topic: Some("x,y".into()),
                ..Default::default()
            },
        );
        assert_eq!(both_topics.count(&c).unwrap(), 1);
        let by_author = f(
            &c,
            MemoryFilter {
                author: Some("codex".into()),
                session: Some("s-codex".into()),
                kind: Some("decision,fact".into()),
                ..Default::default()
            },
        );
        assert_eq!(by_author.count(&c).unwrap(), 1);
    }

    /// A topic filter finds the same memories, counts and pages as reading every memory and its
    /// topics would (one topic, several, with a project, with every status, with a project's
    /// topics hidden), and SQLite starts from the topic index instead of scanning the memories
    /// (Alula T-612: the scan read the whole table on each list).
    #[test]
    fn a_topic_filter_matches_a_full_read_and_starts_from_the_topic_index() {
        let (_d, c) = db();
        let topics = ["red", "green", "blue", "x"];
        for i in 0..40usize {
            let mine: Vec<&str> = topics
                .iter()
                .enumerate()
                .filter(|(t, _)| (i >> t) & 1 == 1)
                .map(|(_, t)| *t)
                .collect();
            let project = if i % 3 == 0 { "b" } else { "a" };
            let id = add(&c, project, &format!("note {i}"), Kind::Fact, &mine, "a");
            if i % 7 == 0 {
                let seq = memories::seq_of(&c, &id).unwrap().unwrap();
                memories::set_status_by_seq(&c, seq, Status::Trashed).unwrap();
            }
        }
        // Every memory with its project, status and topics, newest first.
        type Row = (String, String, String, Vec<String>);
        let rows: Vec<Row> = c
            .prepare(
                "SELECT m.id, p.slug, m.status FROM memories m JOIN projects p ON p.id = m.project_id
                 ORDER BY m.created_at DESC, m.seq DESC",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, Vec::new())))
            .unwrap()
            .map(|r| r.unwrap())
            .map(|(id, p, s, _): Row| {
                let t = c
                    .prepare("SELECT topic FROM memory_topics WHERE memory_id = ?1")
                    .unwrap()
                    .query_map([&id], |r| r.get(0))
                    .unwrap()
                    .map(|r| r.unwrap())
                    .collect();
                (id, p, s, t)
            })
            .collect();
        let cases: [(MemoryFilter, Option<Vec<String>>); 6] = [
            (filter_topics("red", None, None), Some(Vec::new())),
            (filter_topics("red,green", None, None), Some(Vec::new())),
            (filter_topics("green,blue,x", None, None), Some(Vec::new())),
            (filter_topics("blue", Some("a"), None), Some(Vec::new())),
            (filter_topics("x", None, Some("all")), Some(Vec::new())),
            (
                filter_topics("red", None, Some("all")),
                Some(vec!["b".into()]),
            ),
        ];
        for (filter, hidden) in cases {
            let matching = |any_status: bool| -> Vec<&String> {
                rows.iter()
                    .filter(|(_, p, s, t)| {
                        let wanted = filter.topic.as_deref().unwrap().split(',');
                        let all = any_status || filter.status.as_deref() == Some("all");
                        wanted.into_iter().all(|w| t.iter().any(|x| x == w))
                            && filter.project.as_deref().is_none_or(|fp| fp == p)
                            && (all || s == "active")
                            && hidden.as_ref().is_none_or(|h| !h.contains(p))
                    })
                    .map(|(id, ..)| id)
                    .collect()
            };
            let want = matching(false);
            assert!(!want.is_empty(), "{filter:?}");
            let mut compiled = f(&c, filter.clone());
            compiled.hide_topics_of(hidden.as_deref());
            assert_eq!(compiled.count(&c).unwrap(), want.len() as u64, "{filter:?}");
            let mut seen = Vec::new();
            let mut cursor = None;
            loop {
                let (page, next) = compiled.page(&c, cursor.as_deref(), 3).unwrap();
                seen.extend(page.into_iter().map(|m| m.id));
                match next {
                    Some(n) => cursor = Some(n),
                    None => break,
                }
            }
            assert_eq!(seen.iter().collect::<Vec<_>>(), want, "{filter:?}");
            // The status counts leave the status filter out, and keep the topic one.
            let facets = compiled.facets(&c, hidden.as_deref()).unwrap();
            let by_status: u64 = facets.status.iter().map(|s| s.count).sum();
            assert_eq!(by_status, matching(true).len() as u64, "{filter:?}");
            // The plan: from the topic's index rows to each memory by id, no scan of memories.
            let (w, p) = compiled.where_sql(None);
            for sql in [
                format!("SELECT COUNT(*) FROM memories m {w}"),
                format!(
                    "SELECT m.seq FROM memories m {w} ORDER BY m.created_at DESC, m.seq DESC LIMIT 4"
                ),
            ] {
                let plan: Vec<String> = c
                    .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                    .unwrap()
                    .query_map(params_from_iter(p.iter()), |r| r.get::<_, String>(3))
                    .unwrap()
                    .map(|r| r.unwrap())
                    .collect();
                let plan = plan.join("; ");
                assert!(plan.contains("memory_topics_topic"), "{plan}");
                assert!(!plan.contains("SCAN m"), "{plan}");
            }
        }
    }

    fn filter_topics(topic: &str, project: Option<&str>, status: Option<&str>) -> MemoryFilter {
        MemoryFilter {
            topic: Some(topic.into()),
            project: project.map(Into::into),
            status: status.map(Into::into),
            ..Default::default()
        }
    }

    #[test]
    fn status_defaults_to_active_and_all_includes_trashed() {
        let (_d, c) = db();
        let id = add(&c, "a", "one", Kind::Fact, &[], "a");
        add(&c, "a", "two", Kind::Fact, &[], "a");
        let seq = memories::seq_of(&c, &id).unwrap().unwrap();
        memories::set_status_by_seq(&c, seq, Status::Trashed).unwrap();
        assert_eq!(f(&c, MemoryFilter::default()).count(&c).unwrap(), 1);
        let all = MemoryFilter {
            status: Some("all".into()),
            ..Default::default()
        };
        assert_eq!(f(&c, all).count(&c).unwrap(), 2);
        let trashed = MemoryFilter {
            status: Some("trashed".into()),
            ..Default::default()
        };
        assert_eq!(f(&c, trashed.clone()).count(&c).unwrap(), 1);
        // The status facet leaves its own filter out.
        let facets = f(&c, trashed).facets(&c, Some(&[])).unwrap();
        let st: Vec<(String, u64)> = facets
            .status
            .into_iter()
            .map(|x| (x.value, x.count))
            .collect();
        assert_eq!(st, vec![("active".into(), 1), ("trashed".into(), 1)]);
    }

    #[test]
    fn facets_count_other_values_of_each_filter() {
        let (_d, c) = db();
        add(&c, "a", "one", Kind::Fact, &["t1"], "claude-code");
        add(&c, "a", "two", Kind::Decision, &["t1", "t2"], "claude-code");
        add(&c, "b", "three", Kind::Fact, &["t2"], "codex");
        let fl = f(
            &c,
            MemoryFilter {
                project: Some("a".into()),
                ..Default::default()
            },
        );
        let fc = fl.facets(&c, Some(&[])).unwrap();
        let pv = |v: &[FacetCount]| {
            v.iter()
                .map(|x| (x.value.clone(), x.count))
                .collect::<Vec<_>>()
        };
        assert_eq!(pv(&fc.project), vec![("a".into(), 2), ("b".into(), 1)]);
        assert_eq!(
            pv(&fc.kind),
            vec![("decision".into(), 1), ("fact".into(), 1)]
        );
        assert_eq!(pv(&fc.topic), vec![("t1".into(), 2), ("t2".into(), 1)]);
        assert_eq!(pv(&fc.author), vec![("claude-code".into(), 2)]);
        assert_eq!(pv(&fc.session), vec![("s-claude-code".into(), 2)]);
        // Topics of a project the reader may not see are not counted; none at all on doubt.
        let all = f(&c, MemoryFilter::default());
        let hidden = all.facets(&c, Some(&["a".to_string()])).unwrap();
        assert_eq!(pv(&hidden.topic), vec![("t2".into(), 1)]);
        assert!(all.facets(&c, None).unwrap().topic.is_empty());
    }

    #[test]
    fn a_topic_filter_does_not_match_a_project_whose_topics_are_hidden() {
        let (_d, c) = db();
        add(&c, "open", "one", Kind::Fact, &["shared-word"], "a");
        add(
            &c,
            "secret",
            "two",
            Kind::Fact,
            &["shared-word", "only-here"],
            "a",
        );
        let topic = |t: &str| MemoryFilter {
            topic: Some(t.into()),
            ..Default::default()
        };
        let hidden = ["secret".to_string()];
        let mut only = f(&c, topic("only-here"));
        only.hide_topics_of(Some(&hidden));
        assert_eq!(only.count(&c).unwrap(), 0);
        assert!(only.facets(&c, Some(&hidden)).unwrap().project.is_empty());
        let mut both = f(&c, topic("shared-word"));
        both.hide_topics_of(Some(&hidden));
        assert_eq!(both.count(&c).unwrap(), 1);
        // Nothing hidden: as before; marks unreadable: a topic filter matches nothing.
        let mut open = f(&c, topic("only-here"));
        open.hide_topics_of(Some(&[]));
        assert_eq!(open.count(&c).unwrap(), 1);
        let mut closed = f(&c, topic("shared-word"));
        closed.hide_topics_of(None);
        assert_eq!(closed.count(&c).unwrap(), 0);
        // A filter without a topic is unchanged.
        let mut all = f(&c, MemoryFilter::default());
        all.hide_topics_of(None);
        assert_eq!(all.count(&c).unwrap(), 2);
    }

    #[test]
    fn bad_input_is_refused_and_an_unknown_project_lists_nothing() {
        let (_d, c) = db();
        add(&c, "a", "one", Kind::Fact, &[], "a");
        for bad in [
            MemoryFilter {
                kind: Some("nope".into()),
                ..Default::default()
            },
            MemoryFilter {
                status: Some("gone".into()),
                ..Default::default()
            },
            MemoryFilter {
                since: Some("yesterday".into()),
                ..Default::default()
            },
        ] {
            assert!(matches!(bad.compile(&c), Err(AliceError::Invalid(_))));
        }
        let none = f(
            &c,
            MemoryFilter {
                project: Some("missing".into()),
                ..Default::default()
            },
        );
        assert_eq!(none.count(&c).unwrap(), 0);
        assert_eq!(none.facets(&c, Some(&[])).unwrap().project.len(), 1);
        let all = f(&c, MemoryFilter::default());
        assert!(all.page(&c, Some("nonsense"), 5).is_err());
        assert!(page_limit(Some(0)).is_err());
        assert!(page_limit(Some(MAX_LIST_LIMIT + 1)).is_err());
    }
}
