//! The management page's reads and writes (Alula's Alice page): the filtered list with facet
//! counts (AL-1), changes to many memories at once as one undoable group (AL-3) and the export
//! of a filter as JSON or Markdown (AL-6). A child of `service`, kept in its own file.

use super::{Service, TEAM_PREFIX, Verdicts, refuse_off, unexpected};
use crate::gate::{Audience, Path as GatePath, Released, Subject};
use crate::writer::{BulkItem, WriteOp, WriteOutcome};
use alice_core::error::{AliceError, Result};
use alice_core::ids::now_rfc3339;
use alice_core::model::{Memory, limits};
use alice_core::normalize::normalize_topic;
use alice_core::store::browse::{
    self, FacetCount, Facets, ListItem, ListQuery, ListResponse, MemoryFilter,
};
use alice_core::store::events::Actor;
use alice_core::store::memories::{MemoryUpdate, UpdateAction};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The most memories one bulk request changes.
pub const MAX_BULK: usize = 1_000;
/// The most memories one export holds; a larger filter is cut (`truncated`).
pub const MAX_EXPORT: usize = 5_000;

/// What a bulk request does to each memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BulkAction {
    Archive,
    /// To the trash (purged after 30 days; `restore` takes it back).
    Forget,
    Restore,
    /// To the project `project` (a slug or alias; a new slug creates it).
    Move,
    /// Add `add_topics` and remove `remove_topics`.
    Retag,
}

/// `POST /api/v1/memories/bulk`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct BulkRequest {
    pub action: BulkAction,
    /// The memories, at most 1,000 (repeats are dropped).
    pub ids: Vec<String>,
    /// For `move`.
    #[serde(default)]
    pub project: Option<String>,
    /// For `retag`.
    #[serde(default)]
    pub add_topics: Vec<String>,
    /// For `retag`.
    #[serde(default)]
    pub remove_topics: Vec<String>,
    /// Who makes the change (the CLI, or the agent a client names).
    #[serde(default)]
    pub author: alice_core::model::Author,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BulkFailure {
    pub id: String,
    pub error: String,
}

/// What a bulk request did. Every change is in one event group: pass `event_id` (or any event
/// of the group) to `/api/v1/undo` to reverse them all at once.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BulkResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub changed: Vec<String>,
    /// Already as asked: nothing was recorded for them.
    pub unchanged: Vec<String>,
    /// Left as they were; the others changed all the same.
    pub failed: Vec<BulkFailure>,
}

/// `GET /api/v1/memories/export`: the list's filters, and `format` (`json`, the default, or
/// `markdown`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ExportQuery {
    #[serde(flatten)]
    pub filter: MemoryFilter,
    #[serde(default)]
    pub format: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Json,
    Markdown,
}

impl ExportQuery {
    pub fn format(&self) -> Result<ExportFormat> {
        match self.format.as_deref().map(str::trim) {
            None | Some("") | Some("json") => Ok(ExportFormat::Json),
            Some("markdown" | "md") => Ok(ExportFormat::Markdown),
            Some(other) => Err(AliceError::invalid(format!(
                "format \"{other}\" is not json or markdown"
            ))),
        }
    }
}

/// An export: the memories a filter matches, newest first. A value that looks like a secret is
/// not in it (replaced by `[REDACTED:<kind>]`, the memory named in `redacted`), and a memory
/// the read guard holds back from this reader is left out (named in `held`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ExportResponse {
    pub exported_at: String,
    pub filter: MemoryFilter,
    pub count: usize,
    /// More memories matched than one export holds (5,000): narrow the filter.
    pub truncated: bool,
    pub redacted: Vec<String>,
    pub held: Vec<String>,
    pub memories: Vec<Memory>,
}

/// Facets of a list whose `shared` filter asks for the side this store does not hold: nothing
/// matches but the `shared` count of the side it holds.
fn shared_only(side: bool, n: u64) -> Facets {
    Facets {
        shared: shared_facet(side, n),
        ..Default::default()
    }
}

fn shared_facet(side: bool, n: u64) -> Vec<FacetCount> {
    if n == 0 {
        return Vec::new();
    }
    vec![FacetCount {
        value: side.to_string(),
        count: n,
    }]
}

impl Service {
    /// `GET /api/v1/memories` for `aud`: a page of the memories a filter matches, newest first,
    /// with its counts. Each item goes through the gate as a general read (not by id: a list
    /// names no memory), logged as P6; a held one shows its label and no snippet, and opening it
    /// by id (`/api/v1/get`) gives it whole as before.
    pub async fn list_memories_for(
        &self,
        q: ListQuery,
        aud: &Audience,
    ) -> Result<Released<ListResponse>> {
        let _busy = self.activity.enter();
        let guard = self.guard_for(aud, None).await?;
        let limit = browse::page_limit(q.limit)?;
        let side = self.is_team_store();
        let wanted = q.filter.shared()?;
        let facets = q.facets.unwrap_or(q.cursor.is_none());
        let filter = q.filter.clone();
        let cursor = q.cursor.clone();
        // A project whose labels hide topics shows none in the counts either.
        let topics_hidden = guard.hidden_topic_projects();
        let (page, mut out) = self
            .read(move |c| {
                let compiled = filter.compile(c)?;
                let total = compiled.count(c)?;
                if wanted.is_some_and(|w| w != side) {
                    let empty = ListResponse {
                        facets: facets.then(|| shared_only(side, total)),
                        ..Default::default()
                    };
                    return Ok((Vec::new(), empty));
                }
                let (page, next_cursor) = compiled.page(c, cursor.as_deref(), limit)?;
                let facets = if facets {
                    let mut f = compiled.facets(c, topics_hidden.as_deref())?;
                    f.shared = shared_facet(side, total);
                    Some(f)
                } else {
                    None
                };
                let out = ListResponse {
                    total,
                    next_cursor,
                    facets,
                    ..Default::default()
                };
                Ok((page, out))
            })
            .await?;
        let mut verdicts = Verdicts::new();
        for m in page {
            let held = if guard.passes_all() {
                None
            } else {
                let v = guard.decide(&Subject::new(&m.id, &m.project, &m.title, &m.body));
                verdicts.insert(m.id.clone(), v.log());
                v.held()
            };
            let mut item = ListItem::from_memory(m, side);
            if let Some(h) = held {
                item.title = h.label.clone();
                item.snippet = String::new();
                if h.hides_topics() {
                    item.topics.clear();
                }
                item.held = Some(h);
            }
            out.items.push(item);
        }
        self.record_json_with(aud, None, GatePath::P6, &out.items, verdicts);
        Ok(guard.release(out))
    }

    /// `POST /api/v1/memories/bulk`: one action on many memories, recorded as one event group
    /// (one `undo` reverses it all). A memory whose change fails is left as it was and named in
    /// `failed`; the others change. Team memories are not changed here (each goes through
    /// `/api/v1/update`, which checks its author), and the team store takes no bulk.
    pub async fn bulk_update(&self, req: BulkRequest, aud: &Audience) -> Result<BulkResponse> {
        let _busy = self.activity.enter();
        refuse_off(aud)?;
        if self.is_team_store() {
            return Err(AliceError::invalid(
                "the team store takes no bulk change; change team memories one at a time with /api/v1/update",
            ));
        }
        let mut ids: Vec<String> = Vec::with_capacity(req.ids.len());
        for id in &req.ids {
            let id = id.trim();
            if !id.is_empty() && !ids.iter().any(|x| x == id) {
                ids.push(id.to_string());
            }
        }
        if ids.is_empty() {
            return Err(AliceError::invalid(
                "ids is empty; name the memories to change",
            ));
        }
        if ids.len() > MAX_BULK {
            return Err(AliceError::invalid(format!(
                "{} memories in one request; send at most {MAX_BULK} at a time",
                ids.len()
            )));
        }
        let project_given = req.project.as_deref().is_some_and(|p| !p.trim().is_empty());
        let topics_given = !req.add_topics.is_empty() || !req.remove_topics.is_empty();
        match req.action {
            BulkAction::Move if !project_given => {
                return Err(AliceError::invalid(
                    "move needs project: the slug of the project to move them to",
                ));
            }
            BulkAction::Retag if !topics_given => {
                return Err(AliceError::invalid(
                    "retag needs add_topics or remove_topics",
                ));
            }
            _ => {}
        }
        if req.action != BulkAction::Move && project_given {
            return Err(AliceError::invalid("project is only for move"));
        }
        if req.action != BulkAction::Retag && topics_given {
            return Err(AliceError::invalid(
                "add_topics and remove_topics are only for retag",
            ));
        }
        let norm = |raw: &[String]| -> Result<Vec<String>> {
            if raw.len() > limits::MAX_TOPICS {
                return Err(AliceError::invalid(format!(
                    "too many topics ({}); use at most {}",
                    raw.len(),
                    limits::MAX_TOPICS
                )));
            }
            raw.iter()
                .map(|t| {
                    normalize_topic(t).ok_or_else(|| {
                        AliceError::invalid(format!("topic \"{t}\" has no letters or digits"))
                    })
                })
                .collect()
        };
        let (add, remove) = (norm(&req.add_topics)?, norm(&req.remove_topics)?);
        let actor = Actor::from_author(&req.author);
        let mut failed: Vec<BulkFailure> = Vec::new();
        let mut items: Vec<BulkItem> = Vec::with_capacity(ids.len());
        for id in ids {
            if id.starts_with(TEAM_PREFIX) {
                failed.push(BulkFailure {
                    id,
                    error: "a team memory is changed one at a time with /api/v1/update (by its author only)".into(),
                });
                continue;
            }
            match self
                .bulk_item(&id, req.action, req.project.as_deref(), &add, &remove)
                .await
            {
                Ok(item) => items.push(item),
                Err(e) => failed.push(BulkFailure {
                    id,
                    error: e.to_string(),
                }),
            }
        }
        let mut out = BulkResponse::default();
        if !items.is_empty() {
            let done = match self.writer.submit(WriteOp::Bulk { items, actor }).await? {
                WriteOutcome::Bulk(d) => d,
                other => return Err(unexpected(other)),
            };
            out.event_id = done.events.first().cloned();
            out.group = done.group;
            out.changed = done.changed;
            out.unchanged = done.unchanged;
            failed.extend(
                done.failed
                    .into_iter()
                    .map(|(id, error)| BulkFailure { id, error }),
            );
        }
        out.failed = failed;
        Ok(out)
    }

    /// One item of a bulk, screened as the single update screens it: a move with the
    /// destination's privacy rules, added topics with the memory's own.
    async fn bulk_item(
        &self,
        id: &str,
        action: BulkAction,
        project: Option<&str>,
        add: &[String],
        remove: &[String],
    ) -> Result<BulkItem> {
        let simple = |action| BulkItem {
            id: id.to_string(),
            update: MemoryUpdate {
                action,
                ..Default::default()
            },
            retag: None,
        };
        Ok(match action {
            BulkAction::Archive => simple(UpdateAction::Archive),
            BulkAction::Forget => simple(UpdateAction::Forget),
            BulkAction::Restore => simple(UpdateAction::Restore),
            BulkAction::Move => {
                let mut update = MemoryUpdate {
                    action: UpdateAction::Move,
                    project: project.map(|p| p.trim().to_string()),
                    ..Default::default()
                };
                update.screened = Some(self.screen_move(id, &update).await?);
                BulkItem {
                    id: id.to_string(),
                    update,
                    retag: None,
                }
            }
            BulkAction::Retag => {
                let r = self.redactor_for_memory(id.to_string()).await?;
                let add = add
                    .iter()
                    .map(|t| super::redact_field(&r, "topic", t))
                    .collect::<Result<Vec<_>>>()?;
                BulkItem {
                    id: id.to_string(),
                    update: MemoryUpdate {
                        action: UpdateAction::Edit,
                        ..Default::default()
                    },
                    retag: Some((add, remove.to_vec())),
                }
            }
        })
    }

    /// `GET /api/v1/memories/export` for `aud`: every memory a filter matches (at most
    /// [`MAX_EXPORT`]), whole, without values that look like a secret (whatever the privacy
    /// settings say: an export leaves the store) and without what the read guard holds back.
    pub async fn export_for(
        &self,
        q: ExportQuery,
        aud: &Audience,
    ) -> Result<Released<ExportResponse>> {
        let _busy = self.activity.enter();
        let guard = self.guard_for(aud, None).await?;
        let side = self.is_team_store();
        let wanted = q.filter.shared()?;
        let filter = q.filter.clone();
        let (found, truncated) = self
            .read(move |c| {
                let compiled = filter.compile(c)?;
                if wanted.is_some_and(|w| w != side) {
                    return Ok((Vec::new(), false));
                }
                compiled.all(c, MAX_EXPORT)
            })
            .await?;
        let secrets = self.redactors.for_root_always_on(None);
        let mut out = ExportResponse {
            exported_at: now_rfc3339(),
            filter: q.filter,
            truncated,
            ..Default::default()
        };
        let mut verdicts = Verdicts::new();
        for mut m in found {
            if !guard.passes_all() {
                let v = guard.decide(&Subject::new(&m.id, &m.project, &m.title, &m.body));
                verdicts.insert(m.id.clone(), v.log());
                if v.held().is_some() {
                    out.held.push(m.id);
                    continue;
                }
            }
            let mut found_secret = false;
            let mut clean = |t: &mut String| {
                let r = secrets.apply(t);
                if !r.found.is_empty() {
                    found_secret = true;
                    *t = r.text;
                }
            };
            clean(&mut m.title);
            clean(&mut m.body);
            for t in &mut m.topics {
                clean(t);
            }
            if found_secret {
                out.redacted.push(m.id.clone());
            }
            out.memories.push(m);
        }
        out.count = out.memories.len();
        self.record_json_with(aud, None, GatePath::P6, &out.memories, verdicts);
        Ok(guard.release(out))
    }
}

/// An export as Markdown: a header that says what it holds, then one section per memory.
pub fn export_markdown(e: &ExportResponse) -> String {
    let mut s = String::new();
    s.push_str("# Alice export\n\n");
    s.push_str(&format!("- Exported at: {}\n", e.exported_at));
    let f = &e.filter;
    let named: Vec<String> = [
        ("project", &f.project),
        ("kind", &f.kind),
        ("status", &f.status),
        ("author", &f.author),
        ("session", &f.session),
        ("topic", &f.topic),
        ("shared", &f.shared),
        ("since", &f.since),
        ("before", &f.before),
    ]
    .into_iter()
    .filter_map(|(k, v)| v.as_deref().map(|v| format!("{k}={v}")))
    .collect();
    let filter = if named.is_empty() {
        "none (active memories of every project)".to_string()
    } else {
        named.join(", ")
    };
    s.push_str(&format!("- Filter: {filter}\n"));
    s.push_str(&format!("- Memories: {}\n", e.count));
    if e.truncated {
        s.push_str(&format!(
            "- Cut at {MAX_EXPORT}: more memories matched; narrow the filter\n"
        ));
    }
    if !e.redacted.is_empty() {
        s.push_str(&format!(
            "- Values that look like secrets were left out of {} memories\n",
            e.redacted.len()
        ));
    }
    if !e.held.is_empty() {
        s.push_str(&format!(
            "- {} memories held back by the read guard are not included\n",
            e.held.len()
        ));
    }
    for m in &e.memories {
        s.push_str(&format!("\n## {}\n\n", m.title.replace('\n', " ")));
        s.push_str(&format!(
            "- id: `{}` · project: {} · kind: {} · status: {} · importance: {}\n",
            m.id,
            m.project,
            m.kind.as_str(),
            m.status.as_str(),
            m.importance
        ));
        if !m.topics.is_empty() {
            s.push_str(&format!("- topics: {}\n", m.topics.join(", ")));
        }
        let mut by = Vec::new();
        if let Some(a) = &m.author.agent {
            by.push(a.clone());
        }
        if let Some(sess) = &m.author.session {
            by.push(format!("session {sess}"));
        }
        if !by.is_empty() {
            s.push_str(&format!("- author: {}\n", by.join(", ")));
        }
        s.push_str(&format!(
            "- created: {} · updated: {}\n\n",
            m.created_at, m.updated_at
        ));
        s.push_str(m.body.trim_end());
        s.push('\n');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_says_what_the_export_holds() {
        let e = ExportResponse {
            exported_at: "2026-12-04T00:00:00.000Z".into(),
            filter: MemoryFilter {
                project: Some("app".into()),
                ..Default::default()
            },
            count: 0,
            truncated: true,
            redacted: vec!["a".into()],
            held: vec!["b".into(), "c".into()],
            memories: Vec::new(),
        };
        let md = export_markdown(&e);
        assert!(md.contains("- Filter: project=app"), "{md}");
        assert!(md.contains("Cut at 5000"), "{md}");
        assert!(md.contains("left out of 1 memories"), "{md}");
        assert!(md.contains("2 memories held back"), "{md}");
    }
}
