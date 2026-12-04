//! A session's labels and bounds in the service (Alula design `alice-core`, task AL-2; what
//! they are and how they are declared: [`crate::gate::Bounds`]).
//!
//! ## What a bounded session reaches
//!
//! * `recall`, `context`, the `SessionStart` briefing: only items of the projects in its
//!   [`Reach`], the related memories and the team's results included. Naming another project is
//!   refused, the same way whether that project exists or not.
//! * `get_memory`, `memory://m/<id>`: an id outside the reach is answered as an id nothing has.
//! * `query_facts`: a fact is its source memory's; one without a source is general memory.
//! * `remember`, `update_memory`, `assert_fact`: nothing with `X-Alice-Write: none`; never the
//!   team store with `private` or `X-Alice-Share: deny`; and with bounded reads, only inside the
//!   reach (a memory outside it cannot be superseded, edited or cited).
//! * Every other read or write through the daemon (reviews, history, stats, the project list,
//!   merges, undo, `mempalace_*`, the admin routes, the manager's list, bulk change, export,
//!   graph and "share with the team") is refused: [`refuse_bounded`] in the
//!   service's `*_for` calls, and the HTTP router's own list (`http::BOUNDED_ROUTES`).
//!
//! Without a declaration every function here returns at once and changes nothing.

use crate::gate::{Audience, GLOBAL_SLUG, Reach, ReadScope, refuse_bounded};
use crate::service::{ProjectResolver, Scope, Scoped, Service, TEAM_PREFIX};
use alice_core::api::*;
use alice_core::error::{AliceError, Result};
use alice_core::search::SearchOutput;
use alice_core::store::kg;
use alice_core::store::memories::{self, UpdateAction};
use std::collections::{HashMap, HashSet};

/// A memory as a bound check needs it.
#[derive(Debug, Clone)]
pub(crate) struct Located {
    /// Its project's slug.
    pub slug: String,
    pub topics: Vec<String>,
}

/// The answer for an id outside a session's reach: the one an id nothing has gets.
fn not_found(id: &str) -> AliceError {
    AliceError::NotFound(format!(
        "memory {id}; check the id returned by recall or remember"
    ))
}

/// Takes the results and related memories outside `reach` out of a search's output (the
/// search's own filter keeps this person's out already; the team's results and the memories
/// related through a link come from elsewhere). `memory_seqs` and `memory_importance` hold one
/// entry per knowledge result, in order, and stay so.
pub(crate) fn bound_search(out: &mut SearchOutput, reach: &Reach) {
    let ids = reach.ids();
    let keep: Vec<bool> = out.hits.iter().map(|h| reach.allows(&h.project)).collect();
    if keep.iter().any(|k| !k) {
        let hits = std::mem::take(&mut out.hits);
        let (seqs, importance) = (
            std::mem::take(&mut out.memory_seqs),
            std::mem::take(&mut out.memory_importance),
        );
        let mut knowledge = 0;
        for (h, keep) in hits.into_iter().zip(keep) {
            let memory = (h.tier == Tier::Knowledge).then(|| {
                knowledge += 1;
                knowledge - 1
            });
            if !keep {
                continue;
            }
            if let Some(k) = memory {
                // A list shorter than its results is not trusted to line up: nothing is counted.
                if let (Some(s), Some(i)) = (seqs.get(k), importance.get(k)) {
                    out.memory_seqs.push(*s);
                    out.memory_importance.push(*i);
                }
            }
            out.hits.push(h);
        }
    }
    let related = std::mem::take(&mut out.related);
    let projects = std::mem::take(&mut out.related_projects);
    for (r, p) in related.into_iter().zip(projects) {
        if ids.contains(&p) {
            out.related.push(r);
            out.related_projects.push(p);
        }
    }
}

impl Service {
    /// The projects a session with bounded reads may see; `None` when its reads are not
    /// bounded. The project it works in is its own place: the working directory or project
    /// hint of the request (`own`, never the project a request names), else the place its
    /// audience declared; with neither, the general memory. An error resolving it fails the
    /// call (nothing is read).
    pub(crate) async fn reach_for(
        &self,
        aud: &Audience,
        own: Option<Scope<'_>>,
    ) -> Result<Option<Reach>> {
        if !aud.bounds.reads_bounded() {
            return Ok(None);
        }
        let placed = |s: &Scope<'_>| {
            s.cwd.is_some() || s.project_hint.is_some() || s.client_project.is_some()
        };
        let own = match own {
            Some(s) if placed(&s) => Scope { project: None, ..s },
            _ => Scope {
                project: None,
                cwd: aud.place.as_ref().and_then(|p| p.cwd.as_deref()),
                client_project: None,
                project_hint: aud.place.as_ref().and_then(|p| p.hint.as_deref()),
            },
        };
        let choice = self.choose(own).await?;
        let home = self
            .read(move |c| Ok(ProjectResolver::read_scope(c, choice, false)?.project))
            .await?;
        Ok(Some(Reach {
            home_id: (!home.id.is_empty()).then(|| home.id.clone()),
            home: home.slug,
            global: aud.bounds.read == ReadScope::ProjectGlobal,
        }))
    }

    /// Refuses a request that names a project outside `reach`, by the name as it was sent.
    pub(crate) fn check_named(
        reach: Option<&Reach>,
        named: Option<&str>,
        what: &str,
    ) -> Result<()> {
        let named = named.map(str::trim).filter(|s| !s.is_empty());
        match (reach, named) {
            (Some(r), Some(n)) if !r.allows_named(n) => Err(r.refusal(what)),
            _ => Ok(()),
        }
    }

    /// The memory `id` answers to (an id, a legacy id, or a `team:` id), or `None`.
    pub(crate) async fn locate(&self, id: &str) -> Result<Option<Located>> {
        if let Some(team_id) = id.strip_prefix(TEAM_PREFIX) {
            let got = self
                .team_get(GetRequest {
                    ids: vec![team_id.to_string()],
                    include_provenance: false,
                })
                .await?;
            return Ok(got.memories.into_iter().next().map(|m| Located {
                slug: m.memory.project,
                topics: m.memory.topics,
            }));
        }
        let asked = vec![id.to_string()];
        self.read(move |c| {
            Ok(memories::get_many(c, &asked)?
                .into_iter()
                .next()
                .map(|m| Located {
                    slug: m.project,
                    topics: m.topics,
                }))
        })
        .await
    }

    /// Whether the memory `id` is one a session with `reach` may touch. An id no memory has
    /// passes (the write itself then says what it says for any unknown id).
    async fn within(&self, reach: &Reach, id: &str) -> Result<bool> {
        Ok(self
            .locate(id)
            .await?
            .is_none_or(|m| reach.allows(&m.slug)))
    }

    /// `remember` for `aud`: the session's labels are put on the memory, and its bounds apply
    /// (see the module). Every responder remembers through this.
    pub async fn remember_for(
        &self,
        mut req: RememberRequest,
        aud: &Audience,
    ) -> Result<RememberResponse> {
        let b = &aud.bounds;
        b.check_write("remember")?;
        if req.shared {
            b.check_shared("remember")?;
        }
        let reach = self.reach_for(aud, Some(req.scope())).await?;
        Self::check_named(reach.as_ref(), req.project.as_deref(), "remember")?;
        if let Some(r) = &reach
            && !req.supersedes.is_empty()
        {
            // A memory outside the reach is left as it is, like an id no memory has.
            let mut kept = Vec::with_capacity(req.supersedes.len());
            for id in std::mem::take(&mut req.supersedes) {
                // A shared write supersedes in the team store, with or without the prefix.
                let asked = match req.shared && !id.starts_with(TEAM_PREFIX) {
                    true => format!("{TEAM_PREFIX}{id}"),
                    false => id.clone(),
                };
                if self.within(r, &asked).await? {
                    kept.push(id);
                }
            }
            req.supersedes = kept;
        }
        if let Some(s) = &aud.session {
            req.author.session = Some(s.clone());
        }
        req.topics = b.stamp_topics(&req.topics);
        let out = self.remember_or_spool(req).await?;
        // An idempotency key is looked up over every project: one that answers with a memory
        // outside the reach must not hand its id over.
        if let (Some(r), RememberStatus::Duplicate, Some(id)) = (&reach, out.status, &out.id)
            && !self.within(r, id).await?
        {
            return Err(AliceError::invalid(
                "this idempotency key is already used by a memory this session cannot see; nothing was saved. Send another key",
            ));
        }
        Ok(out)
    }

    /// What `update` may do for `aud`, checked before the change: nothing with writes off, no
    /// shared memory when sharing is off, and with bounded reads only a memory in reach, that
    /// stays in reach. The session's labels on the memory stay as they are.
    pub(crate) async fn bound_update(&self, req: &mut UpdateRequest, aud: &Audience) -> Result<()> {
        let b = &aud.bounds;
        if !b.bounded() && !b.labelled() {
            return Ok(());
        }
        b.check_write("update_memory")?;
        let shared = req.id.starts_with(TEAM_PREFIX)
            || req
                .update
                .superseded_by
                .as_deref()
                .is_some_and(|by| by.starts_with(TEAM_PREFIX));
        if shared {
            b.check_shared("update_memory")?;
        }
        let reach = self.reach_for(aud, None).await?;
        let found = if reach.is_some() || req.update.topics.is_some() {
            self.locate(&req.id).await?
        } else {
            None
        };
        if let Some(r) = &reach {
            if found.as_ref().is_some_and(|m| !r.allows(&m.slug)) {
                return Err(not_found(&req.id));
            }
            if req.update.action == UpdateAction::Move || req.update.project.is_some() {
                return Err(AliceError::invalid(
                    "a session bounded to its project cannot move a memory between projects; the user can, with `alice update <id> --action move --project <slug>`",
                ));
            }
            if let Some(by) = req.update.superseded_by.clone()
                && !self.within(r, &by).await?
            {
                return Err(not_found(&by));
            }
        }
        if let (Some(sent), Some(m)) = (&req.update.topics, &found) {
            req.update.topics = Some(b.edit_topics(sent, &m.topics));
        }
        Ok(())
    }

    /// `assert_fact` for `aud`. With bounded reads a fact may cite only a memory in reach, and
    /// `supersede` and `end` may end only facts the session can see.
    pub async fn assert_fact_for(
        &self,
        mut req: AssertFactRequest,
        aud: &Audience,
    ) -> Result<kg::FactOutcome> {
        aud.bounds.check_write("assert_fact")?;
        if let Some(reach) = self.reach_for(aud, None).await? {
            if let Some(src) = req.source_memory_id.clone()
                && !self.within(&reach, &src).await?
            {
                return Err(not_found(&src));
            }
            if req.action != kg::FactAction::Add {
                let mut current = self
                    .facts(FactsRequest {
                        entity: req.subject.clone(),
                        predicate: Some(req.predicate.clone()),
                        ..Default::default()
                    })
                    .await?
                    .facts;
                let before = current.len();
                self.bound_facts(&reach, &mut current).await;
                if current.len() != before {
                    return Err(AliceError::invalid(
                        "assert_fact with action supersede or end would end a fact this session cannot see (its launcher bounded its reads to its project); record the new fact with action add",
                    ));
                }
            }
        }
        if let Some(s) = &aud.session {
            req.author.session = Some(s.clone());
        }
        self.assert_fact(req).await
    }

    /// Takes the facts outside `reach` out: a fact is its source memory's; one that cites no
    /// source is general memory (in reach only with `project+global`); one whose source cannot
    /// be found, or cannot be read, is out.
    pub(crate) async fn bound_facts(&self, reach: &Reach, facts: &mut Vec<kg::Fact>) {
        if facts.is_empty() {
            return;
        }
        let ids: Vec<String> = facts
            .iter()
            .filter_map(|f| f.source_memory_id.clone())
            .collect();
        let slugs: Option<HashMap<String, String>> = self
            .read(move |c| {
                let mut out = HashMap::new();
                for m in memories::get_many(c, &ids)? {
                    if let Some(l) = &m.legacy_id {
                        out.insert(l.clone(), m.project.clone());
                    }
                    out.insert(m.id, m.project);
                }
                Ok(out)
            })
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "a bounded session's facts could not be placed: none is given");
            })
            .ok();
        facts.retain(|f| match (&f.source_memory_id, &slugs) {
            (_, None) => false,
            (None, Some(_)) => reach.allows(GLOBAL_SLUG),
            (Some(src), Some(slugs)) => slugs.get(src).is_some_and(|slug| reach.allows(slug)),
        });
    }

    /// Takes what is outside `reach` out of the team store's answer to a `get` of `asked`: an id
    /// that led to a memory out of reach (itself, or through a merge) is missing, like an id
    /// nothing has.
    pub(crate) fn bound_team_get(reach: &Reach, asked: &[String], shared: &mut GetResponse) {
        let mut gone: HashSet<String> = HashSet::new();
        shared.memories.retain(|m| {
            let keep = reach.allows(&m.memory.project);
            if !keep {
                gone.insert(m.memory.id.clone());
            }
            keep
        });
        if gone.is_empty() {
            return;
        }
        shared.redirects.retain(|r| !gone.contains(&r.to));
        let mut answered: HashSet<&str> = HashSet::new();
        for m in &shared.memories {
            answered.insert(m.memory.id.as_str());
            answered.extend(m.memory.legacy_id.as_deref());
        }
        answered.extend(shared.redirects.iter().map(|r| r.from.as_str()));
        let mut missing: Vec<String> = Vec::new();
        for id in asked {
            if !answered.contains(id.as_str()) && !missing.contains(id) {
                missing.push(id.clone());
            }
        }
        shared.missing = missing;
        // A note may name the memory a merge chain stopped at.
        shared.notes.clear();
    }

    /// Refuses a call a bounded session cannot make at all.
    pub(crate) fn wide(aud: &Audience, what: &str) -> Result<()> {
        refuse_bounded(&aud.bounds, what)
    }
}
