//! How memories, entities and projects relate, for a page that shows them (AL-4): counts per
//! project, the entities and the projects that use them, and a graph that grows one layer at a
//! time. Reads only. Everything here is capped: a layer has at most [`MAX_LIMIT`] neighbours (and the node they are around).

use crate::error::{AliceError, Result};
use crate::store::{projects, reviews};
use rusqlite::{Connection, OptionalExtension, params};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Nodes in one layer when the caller names no limit.
pub const DEFAULT_LIMIT: usize = 40;
/// The most nodes one call gives (the page's whole-graph cap).
pub const MAX_LIMIT: usize = 200;

/// One project with what it holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectCount {
    pub id: String,
    pub slug: String,
    pub name: String,
    /// Live memories: active, and those still waiting for the judge.
    pub memories: u64,
    /// Open review items about a memory of this project.
    pub pending_review: u64,
    /// The latest update of an active memory.
    pub last_at: Option<String>,
}

/// Live memories, open reviews and the last update of every project, by slug.
pub fn project_counts(conn: &Connection) -> Result<Vec<ProjectCount>> {
    let mut out: Vec<ProjectCount> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT p.id, p.slug, p.name,
                    (SELECT count(*) FROM memories m WHERE m.project_id = p.id AND m.status IN ('active', 'pending')),
                    (SELECT max(m.updated_at) FROM memories m WHERE m.project_id = p.id AND m.status IN ('active', 'pending'))
             FROM projects p ORDER BY p.slug",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ProjectCount {
                id: r.get(0)?,
                slug: r.get(1)?,
                name: r.get(2)?,
                memories: r.get::<_, i64>(3)? as u64,
                pending_review: 0,
                last_at: r.get(4)?,
            })
        })?;
        for r in rows {
            out.push(r?);
        }
    }
    let mut pending: HashMap<String, u64> = HashMap::new();
    let mut project_of = conn.prepare("SELECT project_id FROM memories WHERE id = ?1")?;
    for subjects in reviews::open_subjects(conn)? {
        // One item counts once for each project it is about.
        let mut seen: HashSet<String> = HashSet::new();
        for id in subjects {
            if let Some(pid) = project_of
                .query_row([&id], |r| r.get::<_, String>(0))
                .optional()?
                && seen.insert(pid.clone())
            {
                *pending.entry(pid).or_default() += 1;
            }
        }
    }
    for p in &mut out {
        p.pending_review = pending.get(&p.id).copied().unwrap_or(0);
    }
    Ok(out)
}

/// An entity and where it is used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EntityRow {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub entity_type: Option<String>,
    pub aliases: Vec<String>,
    /// Slugs of the projects with a memory that mentions it.
    pub projects: Vec<String>,
    /// Memories that mention it (not trashed).
    pub mentions: u64,
}

/// Entities whose name or an alias contains `q`, used by a memory of `project` when given, by
/// most-mentioned. At most `limit` (clamped to [`MAX_LIMIT`]).
pub fn entities(
    conn: &Connection,
    q: Option<&str>,
    project: Option<&str>,
    limit: Option<usize>,
) -> Result<Vec<EntityRow>> {
    let limit = limit.unwrap_or(50).clamp(1, MAX_LIMIT);
    let project_id = match project.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => Some(
            projects::resolve_slug(conn, p)?
                .ok_or_else(|| AliceError::NotFound(format!("project {p}")))?
                .id,
        ),
        None => None,
    };
    let q = q
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(str::to_lowercase);
    let mut stmt = conn.prepare(
        "SELECT e.id, e.name, e.type,
                (SELECT count(*) FROM mentions x JOIN memories m ON m.id = x.memory_id
                  WHERE x.entity_id = e.id AND m.status <> 'trashed'
                    AND (?1 IS NULL OR m.project_id = ?1)) AS n
         FROM entities e
         WHERE (?2 IS NULL OR instr(lower(e.name), ?2) > 0
                OR EXISTS (SELECT 1 FROM entity_aliases a WHERE a.entity_id = e.id AND instr(a.alias, ?2) > 0))
           AND (?1 IS NULL OR EXISTS (SELECT 1 FROM mentions x JOIN memories m ON m.id = x.memory_id
                  WHERE x.entity_id = e.id AND m.status <> 'trashed' AND m.project_id = ?1))
         ORDER BY n DESC, e.name, e.id
         LIMIT ?3",
    )?;
    let rows = stmt
        .query_map(params![project_id, q, limit as i64], |r| {
            Ok(EntityRow {
                id: r.get(0)?,
                name: r.get(1)?,
                entity_type: r.get(2)?,
                aliases: Vec::new(),
                projects: Vec::new(),
                mentions: r.get::<_, i64>(3)? as u64,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut aliases =
        conn.prepare("SELECT alias FROM entity_aliases WHERE entity_id = ?1 ORDER BY alias")?;
    let mut used = conn.prepare(
        "SELECT DISTINCT p.slug FROM mentions x JOIN memories m ON m.id = x.memory_id
           JOIN projects p ON p.id = m.project_id
         WHERE x.entity_id = ?1 AND m.status <> 'trashed' ORDER BY p.slug",
    )?;
    let mut out = Vec::with_capacity(rows.len());
    for mut e in rows {
        e.aliases = aliases
            .query_map([&e.id], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        e.projects = used
            .query_map([&e.id], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        out.push(e);
    }
    Ok(out)
}

/// Lines between two projects of one kind: a memory link type, `entity` (entities both use) or
/// `fact` (a fact of one project about an entity the other mentions).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectLink {
    /// Slug of the project the line starts at (the one the memory, link or fact is from).
    pub from: String,
    pub to: String,
    #[serde(rename = "type")]
    pub link_type: String,
    pub count: u64,
}

/// (from project id, to project id, type, count), for pairs that involve `only` (a project id)
/// or every pair.
fn pair_counts(
    conn: &Connection,
    only: Option<&str>,
) -> Result<Vec<(String, String, String, u64)>> {
    let mut out: Vec<(String, String, String, u64)> = Vec::new();
    let mut run = |sql: &str, kind: Option<&str>| -> Result<()> {
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([only], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)? as u64,
            ))
        })?;
        for r in rows {
            let (a, b, t, n) = r?;
            out.push((a, b, kind.map_or(t, str::to_string), n));
        }
        Ok(())
    };
    run(
        "SELECT a.project_id, b.project_id, l.type, count(*)
         FROM links l JOIN memories a ON a.id = l.from_id JOIN memories b ON b.id = l.to_id
         WHERE a.project_id <> b.project_id AND a.status <> 'trashed' AND b.status <> 'trashed'
           AND (?1 IS NULL OR a.project_id = ?1 OR b.project_id = ?1)
         GROUP BY a.project_id, b.project_id, l.type",
        None,
    )?;
    run(
        "SELECT a.project_id, b.project_id, 'entity', count(DISTINCT x.entity_id)
         FROM mentions x JOIN memories a ON a.id = x.memory_id
           JOIN mentions y ON y.entity_id = x.entity_id JOIN memories b ON b.id = y.memory_id
         WHERE a.project_id < b.project_id AND a.status <> 'trashed' AND b.status <> 'trashed'
           AND (?1 IS NULL OR a.project_id = ?1 OR b.project_id = ?1)
         GROUP BY a.project_id, b.project_id",
        None,
    )?;
    run(
        "SELECT s.project_id, b.project_id, 'fact', count(DISTINCT r.id)
         FROM relations r JOIN memories s ON s.id = r.source_memory_id
           JOIN mentions y ON y.entity_id IN (r.subject_id, r.object_entity_id)
           JOIN memories b ON b.id = y.memory_id
         WHERE s.project_id <> b.project_id AND s.status <> 'trashed' AND b.status <> 'trashed'
           AND r.valid_to IS NULL
           AND (?1 IS NULL OR s.project_id = ?1 OR b.project_id = ?1)
         GROUP BY s.project_id, b.project_id",
        None,
    )?;
    Ok(out)
}

/// The lines between projects. With `project`, only those that start or end at it. Biggest
/// first.
pub fn project_links(conn: &Connection, project: Option<&str>) -> Result<Vec<ProjectLink>> {
    let id = match project.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => Some(
            projects::resolve_slug(conn, p)?
                .ok_or_else(|| AliceError::NotFound(format!("project {p}")))?
                .id,
        ),
        None => None,
    };
    let slugs: HashMap<String, String> = projects::list_projects(conn)?
        .into_iter()
        .map(|p| (p.id, p.slug))
        .collect();
    let mut out: Vec<ProjectLink> = pair_counts(conn, id.as_deref())?
        .into_iter()
        .filter_map(|(a, b, t, n)| {
            Some(ProjectLink {
                from: slugs.get(&a)?.clone(),
                to: slugs.get(&b)?.clone(),
                link_type: t,
                count: n,
            })
        })
        .collect();
    out.sort_by(|x, y| {
        y.count
            .cmp(&x.count)
            .then_with(|| x.from.cmp(&y.from))
            .then_with(|| x.to.cmp(&y.to))
            .then_with(|| x.link_type.cmp(&y.link_type))
    });
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GraphNode {
    pub id: String,
    /// `memory`, `entity` or `project`.
    pub kind: String,
    /// A memory's title, an entity's name or a project's name.
    pub label: String,
    /// Slug of the project a memory or a project node is in; none for an entity.
    pub project: Option<String>,
    /// Neighbours other than the ones already drawn from this node: what expanding it adds.
    pub more: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GraphEdge {
    pub from: String,
    pub to: String,
    /// A link type, `mention`, `fact` (label: the predicate), `entity` or `fact` between
    /// projects.
    #[serde(rename = "type")]
    pub edge_type: String,
    pub cross_project: bool,
    /// Lines this edge stands for (more than 1 only between projects).
    pub count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// For a `fact` edge: the memory the fact was taken from, so the read gate can judge the
    /// edge as it judges the fact. Never sent.
    #[serde(skip)]
    #[schemars(skip)]
    pub source_memory: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Graph {
    /// The node that was expanded (also in `nodes`).
    pub center: String,
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    /// Neighbours of `center` that this answer left out: ask again with `offset` to get them.
    pub remaining: u64,
    /// All the neighbours `center` has.
    pub total: u64,
}

struct Cand {
    id: String,
    kind: &'static str,
    edge: GraphEdge,
}

enum Center {
    Memory { id: String, project: String },
    Entity { id: String },
    Project { id: String },
}

fn resolve_center(conn: &Connection, node: &str) -> Result<Center> {
    let node = node.trim();
    if node.is_empty() {
        return Err(AliceError::invalid(
            "graph needs ?node=<memory id|entity id|project slug>",
        ));
    }
    if let Some(project) = conn
        .query_row(
            "SELECT id, project_id FROM memories WHERE id = ?1 OR legacy_id = ?1 LIMIT 1",
            [node],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?
    {
        return Ok(Center::Memory {
            id: project.0,
            project: project.1,
        });
    }
    if let Some(id) = conn
        .query_row("SELECT id FROM entities WHERE id = ?1", [node], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
    {
        return Ok(Center::Entity { id });
    }
    let slug = node.strip_prefix("project:").unwrap_or(node);
    if let Some(p) = projects::get_by_id(conn, slug)
        .ok()
        .or(projects::resolve_slug(conn, slug)?)
    {
        return Ok(Center::Project { id: p.id });
    }
    Err(AliceError::NotFound(format!("node {node}")))
}

fn memory_node(conn: &Connection, id: &str) -> Result<GraphNode> {
    Ok(conn.query_row(
        "SELECT m.id, m.title, p.slug FROM memories m JOIN projects p ON p.id = m.project_id WHERE m.id = ?1",
        [id],
        |r| {
            Ok(GraphNode {
                id: r.get(0)?,
                kind: "memory".into(),
                label: r.get(1)?,
                project: Some(r.get(2)?),
                more: 0,
            })
        },
    )?)
}

fn entity_node(conn: &Connection, id: &str) -> Result<GraphNode> {
    Ok(
        conn.query_row("SELECT id, name FROM entities WHERE id = ?1", [id], |r| {
            Ok(GraphNode {
                id: r.get(0)?,
                kind: "entity".into(),
                label: r.get(1)?,
                project: None,
                more: 0,
            })
        })?,
    )
}

fn project_node(conn: &Connection, id: &str) -> Result<GraphNode> {
    let p = projects::get_by_id(conn, id)?;
    Ok(GraphNode {
        id: p.id,
        kind: "project".into(),
        label: p.name,
        project: Some(p.slug),
        more: 0,
    })
}

fn memory_degree(conn: &Connection, id: &str) -> Result<u64> {
    let n: i64 = conn.query_row(
        "SELECT (SELECT count(*) FROM links l JOIN memories o
                   ON o.id = CASE WHEN l.from_id = ?1 THEN l.to_id ELSE l.from_id END
                 WHERE (l.from_id = ?1 OR l.to_id = ?1) AND o.status <> 'trashed')
              + (SELECT count(*) FROM mentions WHERE memory_id = ?1)",
        [id],
        |r| r.get(0),
    )?;
    Ok(n as u64)
}

fn entity_degree(conn: &Connection, id: &str) -> Result<u64> {
    let n: i64 = conn.query_row(
        "SELECT (SELECT count(*) FROM mentions x JOIN memories m ON m.id = x.memory_id
                 WHERE x.entity_id = ?1 AND m.status <> 'trashed')
              + (SELECT count(*) FROM relations
                 WHERE valid_to IS NULL AND object_entity_id IS NOT NULL
                   AND (subject_id = ?1 OR object_entity_id = ?1))",
        [id],
        |r| r.get(0),
    )?;
    Ok(n as u64)
}

fn edge(from: &str, to: &str, t: &str, cross: bool, label: Option<String>) -> GraphEdge {
    GraphEdge {
        from: from.into(),
        to: to.into(),
        edge_type: t.into(),
        cross_project: cross,
        count: 1,
        label,
        source_memory: None,
    }
}

/// The neighbours of a memory: other memories through a link, then the entities it mentions.
fn memory_neighbours(conn: &Connection, id: &str, project: &str) -> Result<Vec<Cand>> {
    let mut out = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT o.id, l.type, l.from_id = ?1, o.project_id <> ?2
         FROM links l JOIN memories o ON o.id = CASE WHEN l.from_id = ?1 THEN l.to_id ELSE l.from_id END
         WHERE (l.from_id = ?1 OR l.to_id = ?1) AND o.status <> 'trashed'
         ORDER BY l.created_at DESC, o.id, l.type",
    )?;
    let rows = stmt.query_map(params![id, project], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, bool>(2)?,
            r.get::<_, bool>(3)?,
        ))
    })?;
    for r in rows {
        let (other, t, outgoing, cross) = r?;
        let e = if outgoing {
            edge(id, &other, &t, cross, None)
        } else {
            edge(&other, id, &t, cross, None)
        };
        out.push(Cand {
            id: other,
            kind: "memory",
            edge: e,
        });
    }
    let mut stmt = conn.prepare(
        "SELECT x.entity_id FROM mentions x JOIN entities e ON e.id = x.entity_id
         WHERE x.memory_id = ?1 ORDER BY e.name, e.id",
    )?;
    for r in stmt.query_map([id], |r| r.get::<_, String>(0))? {
        let ent = r?;
        out.push(Cand {
            edge: edge(id, &ent, "mention", false, None),
            id: ent,
            kind: "entity",
        });
    }
    Ok(out)
}

/// The neighbours of an entity: the memories that mention it (latest first), then the entities
/// a current fact joins it to.
fn entity_neighbours(conn: &Connection, id: &str) -> Result<Vec<Cand>> {
    let mut out = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT m.id FROM mentions x JOIN memories m ON m.id = x.memory_id
         WHERE x.entity_id = ?1 AND m.status <> 'trashed' ORDER BY m.updated_at DESC, m.id",
    )?;
    for r in stmt.query_map([id], |r| r.get::<_, String>(0))? {
        let m = r?;
        out.push(Cand {
            edge: edge(&m, id, "mention", false, None),
            id: m,
            kind: "memory",
        });
    }
    let mut stmt = conn.prepare(
        "SELECT subject_id, object_entity_id, predicate, source_memory_id FROM relations
         WHERE valid_to IS NULL AND object_entity_id IS NOT NULL
           AND (subject_id = ?1 OR object_entity_id = ?1)
         ORDER BY valid_from DESC, id",
    )?;
    let rows = stmt.query_map([id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<String>>(3)?,
        ))
    })?;
    for r in rows {
        let (s, o, predicate, source) = r?;
        let other = if s == id { o.clone() } else { s.clone() };
        let mut e = edge(&s, &o, "fact", false, Some(predicate));
        e.source_memory = source;
        out.push(Cand {
            edge: e,
            id: other,
            kind: "entity",
        });
    }
    Ok(out)
}

/// The neighbours of a project: the projects it has lines to, most-connected first, one edge for
/// each kind of line. Also the degree of every project (the nodes' `more`).
fn project_neighbours(conn: &Connection, id: &str) -> Result<(Vec<Cand>, HashMap<String, u64>)> {
    let all = pair_counts(conn, None)?;
    let mut degree: HashMap<String, HashSet<String>> = HashMap::new();
    for (a, b, _, _) in &all {
        degree.entry(a.clone()).or_default().insert(b.clone());
        degree.entry(b.clone()).or_default().insert(a.clone());
    }
    let mut weight: BTreeMap<String, u64> = BTreeMap::new();
    let mut edges: BTreeMap<String, Vec<GraphEdge>> = BTreeMap::new();
    for (a, b, t, n) in all {
        let other = if a == id {
            b.clone()
        } else if b == id {
            a.clone()
        } else {
            continue;
        };
        *weight.entry(other.clone()).or_default() += n;
        edges.entry(other).or_default().push(GraphEdge {
            from: a,
            to: b,
            edge_type: t,
            cross_project: true,
            count: n,
            label: None,
            source_memory: None,
        });
    }
    let mut order: Vec<(String, u64)> = weight.into_iter().collect();
    order.sort_by(|x, y| y.1.cmp(&x.1).then_with(|| x.0.cmp(&y.0)));
    let mut cands = Vec::new();
    for (other, _) in order {
        let mut es = edges.remove(&other).unwrap_or_default();
        es.sort_by(|a, b| a.edge_type.cmp(&b.edge_type));
        let mut es = es.into_iter();
        // The first edge rides on the candidate; the rest are added with it below.
        if let Some(first) = es.next() {
            cands.push(Cand {
                id: other.clone(),
                kind: "project",
                edge: first,
            });
        }
        for e in es {
            cands.push(Cand {
                id: other.clone(),
                kind: "project-extra",
                edge: e,
            });
        }
    }
    let degree = degree
        .into_iter()
        .map(|(k, v)| (k, v.len() as u64))
        .collect();
    Ok((cands, degree))
}

/// One layer of the graph around `node`: a memory id, an entity id, or a project (slug, alias,
/// id or `project:<slug>`). `limit` nodes (default [`DEFAULT_LIMIT`], at most [`MAX_LIMIT`])
/// from the `offset`-th neighbour on; `remaining` says how many were left out. `depth` is
/// accepted for the day a page asks for more and is capped at 1.
pub fn graph(
    conn: &Connection,
    node: &str,
    depth: Option<usize>,
    limit: Option<usize>,
    offset: Option<usize>,
) -> Result<Graph> {
    let _ = depth.unwrap_or(1).clamp(1, 1);
    let limit = limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let offset = offset.unwrap_or(0);
    let center = resolve_center(conn, node)?;
    let (center_id, mut center_node, cands, project_degree) = match &center {
        Center::Memory { id, project } => (
            id.clone(),
            memory_node(conn, id)?,
            memory_neighbours(conn, id, project)?,
            None,
        ),
        Center::Entity { id } => (
            id.clone(),
            entity_node(conn, id)?,
            entity_neighbours(conn, id)?,
            None,
        ),
        Center::Project { id } => {
            let (c, d) = project_neighbours(conn, id)?;
            (id.clone(), project_node(conn, id)?, c, Some(d))
        }
    };
    // A project's extra edges ride with their neighbour: count neighbours, not edges.
    let mut distinct: Vec<usize> = Vec::new();
    let mut seen: HashSet<(&str, &str)> = HashSet::new();
    for (i, c) in cands.iter().enumerate() {
        if seen.insert((c.id.as_str(), c.kind.trim_end_matches("-extra"))) {
            distinct.push(i);
        }
    }
    let total = distinct.len();
    let page: Vec<usize> = distinct.iter().copied().skip(offset).take(limit).collect();
    let shown_ids: HashSet<&str> = page.iter().map(|&i| cands[i].id.as_str()).collect();
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    let mut done: HashSet<String> = HashSet::new();
    for c in &cands {
        if !shown_ids.contains(c.id.as_str()) {
            continue;
        }
        edges.push(c.edge.clone());
        if !done.insert(c.id.clone()) {
            continue;
        }
        let mut n = match c.kind.trim_end_matches("-extra") {
            "memory" => memory_node(conn, &c.id)?,
            "entity" => entity_node(conn, &c.id)?,
            _ => project_node(conn, &c.id)?,
        };
        let deg = match (n.kind.as_str(), &project_degree) {
            ("memory", _) => memory_degree(conn, &n.id)?,
            ("entity", _) => entity_degree(conn, &n.id)?,
            (_, Some(d)) => d.get(&n.id).copied().unwrap_or(0),
            _ => 0,
        };
        // The edge back to the centre is already drawn.
        n.more = deg.saturating_sub(1);
        nodes.push(n);
    }
    let remaining = total.saturating_sub(offset + page.len()) as u64;
    center_node.more = remaining;
    nodes.insert(0, center_node);
    Ok(Graph {
        center: center_id,
        nodes,
        edges,
        remaining,
        total: total as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::open_writer;

    fn db() -> (tempfile::TempDir, Connection) {
        let d = tempfile::tempdir().unwrap();
        let c = open_writer(&d.path().join("a.db")).unwrap();
        (d, c)
    }

    pub(crate) fn project(c: &Connection, slug: &str) -> String {
        let id = format!("P-{slug}");
        c.execute(
            "INSERT INTO projects (id, key, slug, name, created_at) VALUES (?1, ?2, ?3, ?3, '2026-12-01T00:00:00.000Z')",
            params![id, format!("path:/{slug}"), slug],
        )
        .unwrap();
        id
    }

    pub(crate) fn memory(c: &Connection, id: &str, project_id: &str, title: &str, status: &str) {
        c.execute(
            "INSERT INTO memories (id, project_id, kind, title, body, status, content_hash, created_at, updated_at, hlc)
             VALUES (?1, ?2, 'note', ?3, 'b', ?4, ?1, '2026-12-01T00:00:00.000Z', '2026-12-02T00:00:00.000Z', 'h')",
            params![id, project_id, title, status],
        )
        .unwrap();
    }

    fn link(c: &Connection, a: &str, b: &str, t: &str) {
        c.execute(
            "INSERT INTO links (from_id, to_id, type, created_by, created_at) VALUES (?1, ?2, ?3, 't', '2026-12-01T00:00:00.000Z')",
            params![a, b, t],
        )
        .unwrap();
    }

    fn entity(c: &Connection, id: &str, name: &str, memories: &[&str]) {
        c.execute(
            "INSERT INTO entities (id, name, created_at) VALUES (?1, ?2, '2026-12-01T00:00:00.000Z')",
            params![id, name],
        )
        .unwrap();
        for m in memories {
            c.execute(
                "INSERT INTO mentions (memory_id, entity_id) VALUES (?1, ?2)",
                params![m, id],
            )
            .unwrap();
        }
    }

    /// Two projects: a1, a2 in `alpha`, b1 in `beta`; a1 relates to a2 and (across) to b1;
    /// entity `Rust` is used by a1 and b1.
    fn fixture() -> (tempfile::TempDir, Connection) {
        let (d, c) = db();
        let a = project(&c, "alpha");
        let b = project(&c, "beta");
        memory(&c, "a1", &a, "Alpha one", "active");
        memory(&c, "a2", &a, "Alpha two", "active");
        memory(&c, "b1", &b, "Beta one", "active");
        memory(&c, "bt", &b, "Beta trashed", "trashed");
        link(&c, "a1", "a2", "relates_to");
        link(&c, "a1", "b1", "contradicts");
        link(&c, "a1", "bt", "relates_to");
        entity(&c, "e1", "Rust", &["a1", "b1"]);
        c.execute(
            "INSERT INTO entity_aliases (alias, entity_id) VALUES ('rustlang', 'e1')",
            [],
        )
        .unwrap();
        (d, c)
    }

    #[test]
    fn counts_count_active_memories_and_open_reviews_per_project() {
        let (_d, c) = fixture();
        c.execute(
            "INSERT INTO review_items (id, type, payload_json, status, created_at)
             VALUES ('r1', 'contradiction', '{\"new_id\":\"a1\",\"old_id\":\"b1\"}', 'open', '2026-12-01T00:00:00.000Z')",
            [],
        )
        .unwrap();
        let counts = project_counts(&c).unwrap();
        let by = |s: &str| counts.iter().find(|p| p.slug == s).unwrap().clone();
        assert_eq!((by("alpha").memories, by("alpha").pending_review), (2, 1));
        // The trashed one does not count; the item counts for the project of each subject.
        assert_eq!((by("beta").memories, by("beta").pending_review), (1, 1));
        assert_eq!(
            by("alpha").last_at.as_deref(),
            Some("2026-12-02T00:00:00.000Z")
        );
    }

    #[test]
    fn an_entity_lists_the_projects_that_use_it() {
        let (_d, c) = fixture();
        let all = entities(&c, Some("RUST"), None, None).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].projects, vec!["alpha", "beta"]);
        assert_eq!(all[0].mentions, 2);
        assert_eq!(all[0].aliases, vec!["rustlang"]);
        // An alias finds it; a project filter keeps only what that project uses.
        assert_eq!(entities(&c, Some("rustl"), None, None).unwrap().len(), 1);
        let only = entities(&c, None, Some("beta"), None).unwrap();
        assert_eq!(only[0].mentions, 1);
        assert!(entities(&c, Some("zzz"), None, None).unwrap().is_empty());
        assert!(matches!(
            entities(&c, None, Some("nope"), None),
            Err(AliceError::NotFound(_))
        ));
    }

    #[test]
    fn project_links_count_by_kind_and_skip_trashed() {
        let (_d, c) = fixture();
        let l = project_links(&c, None).unwrap();
        let find = |t: &str| l.iter().find(|x| x.link_type == t).cloned();
        let contra = find("contradicts").unwrap();
        assert_eq!(
            (contra.from.as_str(), contra.to.as_str(), contra.count),
            ("alpha", "beta", 1)
        );
        // The link to the trashed memory is not counted.
        assert!(find("relates_to").is_none());
        let shared = find("entity").unwrap();
        assert_eq!(
            (shared.from.as_str(), shared.to.as_str(), shared.count),
            ("alpha", "beta", 1)
        );
        assert_eq!(project_links(&c, Some("beta")).unwrap().len(), l.len());
        assert!(project_links(&c, Some("zzz")).is_err());
    }

    #[test]
    fn a_memory_graph_marks_edges_that_cross_projects_and_says_what_is_left() {
        let (_d, c) = fixture();
        let g = graph(&c, "a1", None, None, None).unwrap();
        assert_eq!(g.center, "a1");
        let ids: Vec<&str> = g.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, ["a1", "a2", "b1", "e1"]);
        let cross: Vec<(&str, bool)> = g
            .edges
            .iter()
            .map(|e| (e.to.as_str(), e.cross_project))
            .collect();
        assert!(cross.contains(&("b1", true)) && cross.contains(&("a2", false)));
        assert!(
            g.nodes
                .iter()
                .find(|n| n.id == "b1")
                .unwrap()
                .project
                .as_deref()
                == Some("beta")
        );
        // `more` of b1: its link back to a1 is drawn; the entity is not.
        assert_eq!(g.nodes.iter().find(|n| n.id == "b1").unwrap().more, 1);
        assert_eq!((g.total, g.remaining), (3, 0));
        // A limit leaves some out, and the next page has the rest.
        let first = graph(&c, "a1", Some(1), Some(2), None).unwrap();
        assert_eq!((first.nodes.len(), first.remaining), (3, 1));
        let next = graph(&c, "a1", Some(1), Some(2), Some(2)).unwrap();
        assert_eq!((next.nodes.len(), next.remaining), (2, 0));
        assert!(matches!(
            graph(&c, "nope", None, None, None),
            Err(AliceError::NotFound(_))
        ));
    }

    #[test]
    fn an_entity_and_a_project_can_be_expanded() {
        let (_d, c) = fixture();
        let e = graph(&c, "e1", None, None, None).unwrap();
        assert_eq!(e.nodes.iter().filter(|n| n.kind == "memory").count(), 2);
        let p = graph(&c, "alpha", None, None, None).unwrap();
        assert_eq!(
            p.nodes.iter().map(|n| n.kind.as_str()).collect::<Vec<_>>(),
            ["project", "project"]
        );
        assert_eq!(p.total, 1);
        assert!(p.edges.iter().all(|e| e.cross_project));
        assert_eq!(p.edges.len(), 2); // contradicts + entity between the same two projects
        let by_prefix = graph(&c, "project:beta", None, None, None).unwrap();
        assert_eq!(by_prefix.center, "P-beta");
    }
}
