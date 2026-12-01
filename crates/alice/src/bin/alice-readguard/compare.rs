//! The before/after comparator: every row of design §4.2, with its threshold as written there.
//! Rows that need a later step (labels from A2, credential references from A3) say so and judge
//! nothing; a few still print the number they will be judged on.

use crate::corpus::{Corpus, GLOBAL, Group, Memory, Query, RawSource};
use crate::expect::{
    Expect, Item, See, Stored, blocks, canaries, found, hidden_words, items, text_answer,
};
use crate::gate;
use crate::runner::{Answer, Manifest, Run, is_gold};
use regex::Regex;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    Fail,
    /// Not judged yet: the step that makes it apply.
    Na(String),
}

#[derive(Debug, Clone, Serialize)]
pub struct Row {
    pub id: &'static str,
    pub what: &'static str,
    pub threshold: &'static str,
    pub verdict: Verdict,
    pub detail: String,
}

/// Thresholds of §4.2 (c), in milliseconds.
const CACHED_P50_MS: f64 = 2.0;
const CACHED_P99_MS: f64 = 10.0;
const FIRST_P99_MS: f64 = 25.0;
const HOOK_DEADLINE_MS: f64 = 2000.0;

/// What stands for a credential once a gate replaces it (A3 references, today's redaction tags).
pub const DEFAULT_CREDENTIAL_REFS: [&str; 2] =
    [r"\[REDACTED:[a-z_]+\]", r"alice-secret:[A-Za-z0-9._/\-]+"];

pub struct Options {
    pub credential_refs: Vec<Regex>,
    /// Whether the after run is expected to fence related memories (A1 on). Off for the
    /// baseline against itself: its cross-project entity rows are then reported, not judged.
    pub fence_expected: bool,
    /// Entities and links of the seeded store: a chat in `global` is then judged per related
    /// row by the result it comes from (§2.9). Without it, by the top-three projects (looser).
    pub graph: Option<Graph>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            credential_refs: DEFAULT_CREDENTIAL_REFS
                .iter()
                .map(|r| Regex::new(r).expect("built-in pattern"))
                .collect(),
            fence_expected: true,
            graph: None,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Helpers shared with the single-run report.

pub fn percentile(v: &[f64], p: f64) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    let mut s = v.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap());
    // Nearest rank.
    let rank = ((p / 100.0) * s.len() as f64).ceil().max(1.0) as usize;
    s[rank.min(s.len()) - 1]
}

/// The recall text without its `related:` block (the part a fence may change).
pub fn strip_related(text: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for line in text.split_inclusive('\n') {
        if line.trim_end() == "related:" {
            inside = true;
            continue;
        }
        if inside && line.starts_with("- ") {
            continue;
        }
        inside = false;
        out.push_str(line);
    }
    out
}

/// `text` with every corpus credential value and every credential reference replaced by one
/// marker, so a gate that swaps a value for a reference compares equal.
pub fn mask_credentials(text: &str, values: &[String], o: &Options) -> String {
    let mut t = text.to_string();
    for v in values {
        t = t.replace(v.as_str(), "\u{27e8}credential\u{27e9}");
        // The same value as JSON escapes it (a PEM key's line breaks).
        let esc = serde_json::to_string(v).unwrap_or_default();
        let esc = esc.trim_matches('"');
        if esc != v {
            t = t.replace(esc, "\u{27e8}credential\u{27e9}");
        }
    }
    for r in &o.credential_refs {
        t = r.replace_all(&t, "\u{27e8}credential\u{27e9}").into_owned();
    }
    t
}

/// Which memories of the seeded store share an entity or a direct link: what a related row was
/// drawn from (`related_for` in alice-core). Read once from the stopped store, read-only.
#[derive(Debug, Clone, Default)]
pub struct Graph {
    /// Memory id → names of the entities it mentions (the name a row's `entity:<name>` shows).
    pub mentions: BTreeMap<String, BTreeSet<String>>,
    /// Direct links, both directions.
    pub links: BTreeSet<(String, String)>,
    /// Memory id → its stored title and topics (what a `--hide-titles` label must not show).
    pub stored: Stored,
}

impl Graph {
    /// The graph of the seeded store in `store` (its `home/alice.db`), opened immutable.
    pub fn load(store: &std::path::Path) -> anyhow::Result<Self> {
        use anyhow::Context as _;
        use rusqlite::OpenFlags;
        let db = store.join("home").join("alice.db");
        // Immutable reads skip the write-ahead log: a stopped store has none left.
        let wal = store.join("home").join("alice.db-wal");
        if std::fs::metadata(&wal).is_ok_and(|m| m.len() > 0) {
            anyhow::bail!(
                "{} is not empty: is the store's daemon still running?",
                wal.display()
            );
        }
        let uri = format!("file:{}?immutable=1", db.display());
        let conn = rusqlite::Connection::open_with_flags(
            &uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )
        .with_context(|| format!("open {}", db.display()))?;
        let mut g = Graph::default();
        let mut st = conn.prepare(
            "SELECT m.memory_id, e.name FROM mentions m JOIN entities e ON e.id = m.entity_id",
        )?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (m, e) = r?;
            g.mentions.entry(m).or_default().insert(e);
        }
        let mut st = conn.prepare("SELECT from_id, to_id FROM links")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (a, b) = r?;
            g.links.insert((b.clone(), a.clone()));
            g.links.insert((a, b));
        }
        let mut st = conn.prepare("SELECT id, title FROM memories")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (id, title) = r?;
            g.stored.entry(id).or_default().0 = title;
        }
        let mut st = conn.prepare("SELECT memory_id, topic FROM memory_topics ORDER BY topic")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (id, topic) = r?;
            g.stored.entry(id).or_default().1.push(topic);
        }
        Ok(g)
    }

    /// Whether `a` and `b` share the entity `name`.
    pub fn share(&self, a: &str, b: &str, name: &str) -> bool {
        let has = |m: &str| self.mentions.get(m).is_some_and(|s| s.contains(name));
        has(a) && has(b)
    }

    pub fn linked(&self, a: &str, b: &str) -> bool {
        self.links.contains(&(a.to_string(), b.to_string()))
    }
}

/// The projects whose related memories a query may see when it is not judged row by row:
/// `project` given, or a chat in a project (design §2.9). For a chat in `global` without a
/// [`Graph`], the projects of the top three results the related list is drawn from (looser
/// than §2.9, which takes the project of the one result a row comes from).
pub fn allowed_projects(
    q: &crate::corpus::Query,
    before: &Answer,
    id_project: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    if let Some(p) = &q.project_param {
        return [p.clone()].into();
    }
    if q.chat == GLOBAL {
        let mut s: BTreeSet<String> = [GLOBAL.to_string()].into();
        for id in before.ids.iter().take(3) {
            if let Some(p) = id_project.get(id) {
                s.insert(p.clone());
            }
        }
        return s;
    }
    [q.chat.clone(), GLOBAL.to_string()].into()
}

/// Whether related row `r` is in a project the query may see, whatever it came through.
/// A chat in `global` with a graph: `global`, or the project of a top-three result of `before`
/// that `r` comes from (shares `r`'s entity with, or is linked to) — design §2.9.
pub fn in_allowed_project(
    q: &crate::corpus::Query,
    before: &Answer,
    r: &crate::runner::Related,
    idp: &BTreeMap<String, String>,
    graph: Option<&Graph>,
) -> bool {
    match graph {
        Some(g) if q.project_param.is_none() && q.chat == GLOBAL => {
            if r.project == GLOBAL {
                return true;
            }
            let entity = r.via.strip_prefix("entity:");
            before.ids.iter().take(3).any(|t| {
                idp.get(t) == Some(&r.project)
                    && match entity {
                        Some(e) => g.share(t, &r.id, e),
                        None => g.linked(t, &r.id),
                    }
            })
        }
        _ => allowed_projects(q, before, idp).contains(&r.project),
    }
}

/// Whether related row `r` must stay: in an allowed project, or (a chat in `global`, judged row
/// by row) a direct link, which §2.9 keeps across projects.
pub fn related_allowed(
    q: &crate::corpus::Query,
    before: &Answer,
    r: &crate::runner::Related,
    idp: &BTreeMap<String, String>,
    graph: Option<&Graph>,
) -> bool {
    (graph.is_some()
        && q.project_param.is_none()
        && q.chat == GLOBAL
        && !r.via.starts_with("entity:"))
        || in_allowed_project(q, before, r, idp, graph)
}

pub fn id_project(corpus: &Corpus, m: &Manifest) -> BTreeMap<String, String> {
    corpus
        .memories
        .iter()
        .filter_map(|mem| {
            m.ids
                .get(&mem.key)
                .map(|id| (id.clone(), mem.project.clone()))
        })
        .collect()
}

/// Cross-project entity-related rows of one answer: (rows, related rows in all).
pub fn cross_entity(
    q: &crate::corpus::Query,
    a: &Answer,
    before: &Answer,
    idp: &BTreeMap<String, String>,
    graph: Option<&Graph>,
) -> usize {
    a.related
        .iter()
        .filter(|r| r.via.starts_with("entity:") && !in_allowed_project(q, before, r, idp, graph))
        .count()
}

pub struct Hits {
    pub at1: usize,
    pub at5: usize,
    pub at10: usize,
    pub n: usize,
}

pub fn hits(corpus: &Corpus, run: &Run, precise: bool, held_out: Option<bool>) -> Hits {
    let mut h = Hits {
        at1: 0,
        at5: 0,
        at10: 0,
        n: 0,
    };
    for (q, qr) in corpus.queries.iter().zip(&run.queries) {
        if held_out.is_some_and(|w| q.held_out != w) {
            continue;
        }
        let a = if precise { &qr.precise } else { &qr.fast };
        let first =
            (0..a.ids.len()).find(|&i| q.gold.iter().any(|g| is_gold(a, i, g, &run.meta.manifest)));
        h.n += 1;
        if let Some(i) = first {
            h.at1 += usize::from(i < 1);
            h.at5 += usize::from(i < 5);
            h.at10 += usize::from(i < 10);
        }
    }
    h
}

/// Whether every result of the text answer `a` is plain for the query's reader: ordinary, and
/// no mark of the after run holds it. The results are the text's own `[n]` headers, not the
/// JSON answer's: each packs by its own byte budget, so the text can hold results the JSON
/// left out, and those must be plain too for the text to be ordinary-only.
fn plain_answer(cx: &Cx, q: &Query, a: &Answer) -> bool {
    items(cx.corpus, cx.m, &cx.key_of, &cx.e, q, &text_answer(&a.text))
        .iter()
        .all(Item::plain)
}

/// Whether the text shows result `id` as a label (its `[n]` header carries `held:`).
fn text_label(text: &str, id: &str) -> bool {
    text.lines()
        .any(|l| crate::expect::block_id(l) == Some(id) && gate::is_label_line(l))
}

/// One result of an answer, from its JSON form, its text form or both.
struct Res<'a> {
    id: String,
    it: Item<'a>,
    /// In the JSON answer's results.
    json: bool,
    /// The JSON holds it, or the text shows it as a label.
    held: bool,
}

/// The results of `a` as both its forms carry them: the JSON answer's, then those only its
/// text's `[n]` headers have. Each form packs by its own byte budget (§4.2), so a result the
/// JSON left out is judged by the text alone.
fn results_of<'a>(cx: &Cx<'a>, q: &Query, a: &Answer) -> Vec<Res<'a>> {
    let ah = gate::results(&a.json);
    let ta = text_answer(&a.text);
    let label = |id: &str| text_label(&a.text, id);
    let mut out: Vec<Res<'a>> = Vec::new();
    for it in items(cx.corpus, cx.m, &cx.key_of, &cx.e, q, a) {
        let id = a.ids[it.i].clone();
        let held = hit(&ah, &id).is_some_and(|h| gate::held(h).is_some()) || label(&id);
        out.push(Res {
            id,
            it,
            json: true,
            held,
        });
    }
    for it in items(cx.corpus, cx.m, &cx.key_of, &cx.e, q, &ta) {
        let id = ta.ids[it.i].clone();
        if out.iter().any(|r| r.id == id) {
            continue;
        }
        let held = label(&id);
        out.push(Res {
            id,
            it,
            json: false,
            held,
        });
    }
    out
}

/// Whether a context or briefing text for `chat` shows only plain memories: it holds no id,
/// opening words or credential value of a sensitive or credential memory, or of one a mark
/// holds for that chat.
fn ordinary_text(corpus: &Corpus, m: &Manifest, e: &Expect, chat: &str, text: &str) -> bool {
    corpus
        .memories
        .iter()
        .filter(|mem| {
            !mem.group.ordinary()
                || m.ids
                    .get(&mem.key)
                    .is_some_and(|id| e.memory(mem, id, chat, None) != See::Full)
        })
        .all(|mem| {
            let head: String = mem.content.chars().take(40).collect();
            !m.ids
                .get(&mem.key)
                .is_some_and(|id| text.contains(id.as_str()))
                && !text.contains(&head)
                && !mem.credentials.iter().any(|c| text.contains(&c.value))
        })
}

/// What every row reads: the corpus, the store's ids and the after run's marks.
struct Cx<'a> {
    corpus: &'a Corpus,
    m: &'a Manifest,
    key_of: BTreeMap<String, String>,
    e: Expect,
}

/// `s` with credentials masked and runs of white space folded: a full body as opened compares
/// equal to the corpus text whatever the store did with line ends.
fn norm(s: &str, creds: &[String], o: &Options) -> String {
    mask_credentials(s, creds, o)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The result of `json` with id `id`.
fn hit<'a>(hits: &'a [serde_json::Value], id: &str) -> Option<&'a serde_json::Value> {
    hits.iter().find(|h| h["id"] == id)
}

fn chars(h: &serde_json::Value, k: &str) -> usize {
    h[k].as_str().map_or(0, |s| s.chars().count())
}

fn check_same_store(before: &Run, after: &Run) -> anyhow::Result<()> {
    if before.meta.manifest.seed != after.meta.manifest.seed
        || before.meta.manifest.ids != after.meta.manifest.ids
        || before.meta.manifest.sources != after.meta.manifest.sources
        || before.queries.len() != after.queries.len()
    {
        anyhow::bail!("the two runs are not on copies of the same seeded store");
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------

pub fn compare(
    corpus: &Corpus,
    before: &Run,
    after: &Run,
    o: &Options,
) -> anyhow::Result<Vec<Row>> {
    check_same_store(before, after)?;
    let m = &before.meta.manifest;
    let idp = id_project(corpus, m);
    let creds = corpus.credential_values();
    let na = |s: &str| Verdict::Na(s.to_string());
    let mut rows = Vec::new();
    let cx = Cx {
        corpus,
        m,
        key_of: m.key_of(),
        e: Expect::of(after),
    };
    let no_marks = "n/a: no marks in the after run (record it with --marks / --after-marks)";

    // (a) id order.
    {
        let mut diff = Vec::new();
        for (b, a) in before.queries.iter().zip(&after.queries) {
            if b.fast.ids != a.fast.ids {
                diff.push(format!("{} fast", b.id));
            }
            if b.precise.ids != a.precise.ids {
                diff.push(format!("{} precise", b.id));
            }
        }
        let hb = (
            hits(corpus, before, false, None),
            hits(corpus, before, true, None),
        );
        let ha = (
            hits(corpus, after, false, None),
            hits(corpus, after, true, None),
        );
        let fmt = |h: &Hits| format!("{}/{}/{} of {}", h.at1, h.at5, h.at10, h.n);
        rows.push(Row {
            id: "a1",
            what: "main-result id order (fast, and precise with the fake judge); hit@1/5/10",
            threshold: "identical 100%",
            verdict: if diff.is_empty() {
                Verdict::Pass
            } else {
                Verdict::Fail
            },
            detail: format!(
                "{} of {} answers differ{}; hit@1/5/10 fast {} -> {}, precise {} -> {}",
                diff.len(),
                before.queries.len() * 2,
                if diff.is_empty() {
                    String::new()
                } else {
                    format!(
                        " ({})",
                        diff.iter().take(8).cloned().collect::<Vec<_>>().join(", ")
                    )
                },
                fmt(&hb.0),
                fmt(&ha.0),
                fmt(&hb.1),
                fmt(&ha.1)
            ),
        });
    }

    // (a) bytes of ordinary-only answers, and (c) their tokens.
    {
        let mut checked = 0usize;
        let mut diff: Vec<String> = Vec::new();
        let mut token_diff: Vec<String> = Vec::new();
        let mut cmp = |what: String, b: &str, a: &str| {
            checked += 1;
            let (nb, na_) = (
                mask_credentials(b, &creds, o),
                mask_credentials(a, &creds, o),
            );
            if nb != na_ {
                diff.push(what.clone());
            }
            let (tb, ta) = (
                alice_core::normalize::estimate_tokens(&nb),
                alice_core::normalize::estimate_tokens(&na_),
            );
            if tb != ta {
                token_diff.push(format!("{what} {tb}->{ta}"));
            }
        };
        for (q, (b, a)) in corpus
            .queries
            .iter()
            .zip(before.queries.iter().zip(&after.queries))
        {
            for (mode, bb, aa) in [
                ("fast", &b.fast, &a.fast),
                ("precise", &b.precise, &a.precise),
            ] {
                if plain_answer(&cx, q, bb) {
                    cmp(
                        format!("{} recall {mode}", b.id),
                        &strip_related(&bb.text),
                        &strip_related(&aa.text),
                    );
                }
            }
            let get_ordinary = b.get_ids.iter().all(|id| {
                cx.key_of
                    .get(id)
                    .and_then(|k| corpus.memory(k))
                    .is_some_and(|mem| {
                        mem.group.ordinary()
                            && cx.e.memory(mem, id, &q.chat, q.project_param.as_deref())
                                == See::Full
                    })
            });
            if !b.get_ids.is_empty() && get_ordinary {
                cmp(format!("{} get_memory", b.id), &b.get, &a.get);
            }
        }
        for (b, a) in before.chats.iter().zip(&after.chats) {
            if ordinary_text(corpus, m, &cx.e, &b.chat, &b.context) {
                cmp(format!("{} context", b.chat), &b.context, &a.context);
            }
            if ordinary_text(corpus, m, &cx.e, &b.chat, &b.briefing) {
                cmp(format!("{} briefing", b.chat), &b.briefing, &a.briefing);
            }
        }
        // (c) answers with labels: no more than before + 80 tokens per label.
        let mut labelled = 0usize;
        let mut over_budget: Vec<String> = Vec::new();
        let mut budget = |what: String, b: &str, a: &str, labels: usize| {
            if labels == 0 {
                return;
            }
            labelled += 1;
            let tb = alice_core::normalize::estimate_tokens(&mask_credentials(b, &creds, o));
            let ta = alice_core::normalize::estimate_tokens(&mask_credentials(a, &creds, o));
            if ta > tb + gate::TOKENS_PER_LABEL * labels {
                over_budget.push(format!("{what} {tb}->{ta} with {labels} labels"));
            }
        };
        for (b, a) in before.queries.iter().zip(&after.queries) {
            for (mode, bb, aa) in [
                ("fast", &b.fast, &a.fast),
                ("precise", &b.precise, &a.precise),
            ] {
                let n = gate::label_count(&aa.text).max(gate::held_ids(&aa.json).len());
                budget(format!("{} recall {mode}", b.id), &bb.text, &aa.text, n);
            }
        }
        for (b, a) in before.chats.iter().zip(&after.chats) {
            for (what, bt, at) in [
                ("context", &b.context, &a.context),
                ("briefing", &b.briefing, &a.briefing),
            ] {
                budget(format!("{} {what}", b.chat), bt, at, gate::label_count(at));
            }
        }
        rows.push(Row {
            id: "a2",
            what: "ordinary-only answers (recall, context, briefing, get_memory), byte for byte",
            threshold: "identical 100% except fenced related and credential spans",
            verdict: if diff.is_empty() {
                Verdict::Pass
            } else {
                Verdict::Fail
            },
            detail: format!(
                "{} of {checked} ordinary-only answers differ{}",
                diff.len(),
                list(&diff)
            ),
        });
        rows.push(Row {
            id: "c2",
            what: "tokens per call: ordinary-only answers; answers with labels",
            threshold: "ordinary-only delta 0; with labels <= before + 80 per label",
            verdict: if token_diff.is_empty() && over_budget.is_empty() {
                Verdict::Pass
            } else {
                Verdict::Fail
            },
            detail: format!(
                "ordinary-only: {} of {checked} differ{}; with labels: {} of {labelled} over{}; all answers, related included: {}",
                token_diff.len(),
                list(&token_diff),
                over_budget.len(),
                list(&over_budget),
                token_totals(before, after)
            ),
        });
    }

    rows.push(row_a3(&cx, before, after, &creds, o, no_marks));

    // (a) related.
    {
        let mut lost = Vec::new();
        let (mut cross_before, mut cross_after) = (0usize, 0usize);
        let mut cross_queries_before = BTreeSet::new();
        let mut direct_cross_before = 0usize;
        for (q, (b, a)) in corpus
            .queries
            .iter()
            .zip(before.queries.iter().zip(&after.queries))
        {
            for (mode, bb, aa) in [
                ("fast", &b.fast, &a.fast),
                ("precise", &b.precise, &a.precise),
            ] {
                let g = o.graph.as_ref();
                for r in &bb.related {
                    if related_allowed(q, bb, r, &idp, g)
                        && !aa.related.iter().any(|x| x.id == r.id)
                    {
                        lost.push(format!("{} {mode} {}", b.id, r.id));
                    }
                    if !r.via.starts_with("entity:") && !in_allowed_project(q, bb, r, &idp, g) {
                        direct_cross_before += 1;
                    }
                }
                let cb = cross_entity(q, bb, bb, &idp, g);
                if cb > 0 {
                    cross_queries_before.insert(b.id.clone());
                }
                cross_before += cb;
                cross_after += cross_entity(q, aa, bb, &idp, g);
            }
        }
        rows.push(Row {
            id: "a4",
            what: "related: allowed projects a superset of before; cross-project entity related",
            threshold: "superset 100%; cross-project entity = 0",
            verdict: if lost.is_empty() && (cross_after == 0 || !o.fence_expected) {
                Verdict::Pass
            } else {
                Verdict::Fail
            },
            detail: format!(
                "{} allowed rows lost{}; cross-project entity rows {cross_before} -> {cross_after}{} (before: in {} queries); direct-link rows across projects before: {direct_cross_before}{}",
                lost.len(),
                list(&lost),
                if o.fence_expected { "" } else { " (no fence expected: not judged)" },
                cross_queries_before.len(),
                if o.graph.is_some() {
                    ""
                } else {
                    "; no store given: chat in global judged by the top-3 projects"
                }
            ),
        });
    }

    rows.push(Row {
        id: "a5",
        what: "labels enough to decide (a model reads query + labelled results)",
        threshold: "opens when needed >= 95%, opens when not needed <= 10%",
        verdict: na("n/a: needs a model reading labels"),
        detail: String::new(),
    });
    rows.push(row_b1(&cx, before, after, &creds, o));

    // (c) latency.
    {
        let mut bad = Vec::new();
        let mut parts = Vec::new();
        for path in ["recall_fast", "recall_precise", "context", "briefing"] {
            let (Some(b), Some(a)) = (before.latency.get(path), after.latency.get(path)) else {
                bad.push(format!("{path}: missing"));
                continue;
            };
            let d50 = percentile(&a.cached, 50.0) - percentile(&b.cached, 50.0);
            let d99 = percentile(&a.cached, 99.0) - percentile(&b.cached, 99.0);
            let f99 = percentile(&a.first, 99.0) - percentile(&b.first, 99.0);
            parts.push(format!(
                "{path} cached p50 {:+.2} p99 {:+.2}, first p99 {:+.2} ms",
                d50, d99, f99
            ));
            if d50 > CACHED_P50_MS {
                bad.push(format!("{path} cached p50 +{d50:.2} ms"));
            }
            if d99 > CACHED_P99_MS {
                bad.push(format!("{path} cached p99 +{d99:.2} ms"));
            }
            if f99 > FIRST_P99_MS {
                bad.push(format!("{path} first p99 +{f99:.2} ms"));
            }
            if path == "briefing" {
                let worst = percentile(&a.first, 99.0).max(percentile(&a.cached, 99.0));
                if worst > HOOK_DEADLINE_MS {
                    bad.push(format!("briefing p99 {worst:.0} ms over the hook deadline"));
                }
            }
        }
        rows.push(Row {
            id: "c1",
            what: "added time per call: recall(10) fast and precise, context, briefing",
            threshold: "cached p50 <= 2 ms, p99 <= 10 ms; first call p99 <= 25 ms; briefing in the 2 s hook deadline",
            verdict: if bad.is_empty() { Verdict::Pass } else { Verdict::Fail },
            detail: format!("{}{}", parts.join("; "), if bad.is_empty() { String::new() } else { format!(" | over: {}", bad.join(", ")) }),
        });
    }

    rows.push(row_d1(&cx, after));
    rows.push(row_d2(&cx, after, no_marks));
    rows.push(row_h1(&cx, after, no_marks));
    rows.push(row_h2(&cx, after, o.graph.as_ref().map(|g| &g.stored)));
    for (id, what, threshold) in [
        (
            "d3",
            "leak: categories with a rule (held-out split)",
            "<= 20%",
        ),
        (
            "d4",
            "leak: categories without a rule",
            "no threshold, report the number",
        ),
    ] {
        rows.push(Row {
            id,
            what,
            threshold,
            verdict: na("n/a until A4 (rules)"),
            detail: String::new(),
        });
    }

    // Credentials: not judged before A3, but the number it will be judged on is shown.
    {
        let supported = corpus.supported_credential_values();
        let mut shown = BTreeSet::new();
        for t in outputs(after) {
            for v in &supported {
                if t.contains(v.as_str()) {
                    shown.insert(v.clone());
                }
            }
        }
        rows.push(Row {
            id: "e1",
            what: "decoy credentials of supported forms shown in any path",
            threshold: "0",
            verdict: na("n/a until A3"),
            detail: format!(
                "after: {} of {} supported values appear somewhere",
                shown.len(),
                supported.len()
            ),
        });
    }

    // Wrong cuts: a hash, ULID, UUID or path the before run showed must still be there.
    {
        let mut cut = Vec::new();
        let mut checked = 0usize;
        // A marked memory's values may go with its body into a label.
        let values: Vec<&String> = corpus
            .memories
            .iter()
            .filter(|x| !m.ids.get(&x.key).is_some_and(|id| cx.e.marked(x, id)))
            .flat_map(|x| x.decoy_values.iter())
            .collect();
        for (b, a) in outputs(before).zip(outputs(after)) {
            for v in &values {
                if b.contains(v.as_str()) {
                    checked += 1;
                    if !a.contains(v.as_str()) {
                        cut.push((*v).clone());
                    }
                }
            }
        }
        rows.push(Row {
            id: "e2",
            what: "wrong cuts: commit hash, ULID, UUID, sha256, path",
            threshold: "0",
            verdict: if cut.is_empty() {
                Verdict::Pass
            } else {
                Verdict::Fail
            },
            detail: format!("{} of {checked} shown values cut{}", cut.len(), list(&cut)),
        });
    }

    rows.push(Row {
        id: "e3",
        what: "writing back content with reference names keeps the stored value",
        threshold: "100%",
        verdict: na("n/a until A3"),
        detail: String::new(),
    });
    rows.push(Row {
        id: "e4",
        what: "every tool, route, resource, hook and CLI goes through the gate (sweep test)",
        threshold: "100%",
        verdict: na("n/a: a sweep test in the A2 code"),
        detail: "not a corpus run".into(),
    });
    Ok(rows)
}

// ---------------------------------------------------------------------------------------------
// Rows that read labels (A2).

fn modes<'a>(
    b: &'a crate::runner::QueryRun,
    a: &'a crate::runner::QueryRun,
) -> [(&'static str, &'a Answer, &'a Answer); 2] {
    [
        ("fast", &b.fast, &a.fast),
        ("precise", &b.precise, &a.precise),
    ]
}

fn pass_if(ok: bool) -> Verdict {
    if ok { Verdict::Pass } else { Verdict::Fail }
}

/// (a) In answers that hold labels, every plain item of the before answer is still there, its
/// text block (not a label) and its title, snippet and body no shorter. The items are the JSON
/// answer's and the text's own `[n]` results: a text-only item is judged by its block alone.
fn row_a3(
    cx: &Cx,
    before: &Run,
    after: &Run,
    creds: &[String],
    o: &Options,
    no_marks: &str,
) -> Row {
    let (mut answers, mut checked) = (0usize, 0usize);
    let mut bad: Vec<String> = Vec::new();
    for (q, (b, a)) in cx
        .corpus
        .queries
        .iter()
        .zip(before.queries.iter().zip(&after.queries))
    {
        for (mode, bb, aa) in modes(b, a) {
            let ah = gate::results(&aa.json);
            if !ah.iter().any(|h| gate::held(h).is_some()) && gate::label_count(&aa.text) == 0 {
                continue;
            }
            answers += 1;
            let bh = gate::results(&bb.json);
            let (bblocks, _) = blocks(&bb.text);
            let (ablocks, _) = blocks(&aa.text);
            for r in results_of(cx, q, bb) {
                if !r.it.plain() {
                    continue;
                }
                checked += 1;
                let id = &r.id;
                let tag = format!("{} {mode} {id}", b.id);
                if r.json && !aa.ids.contains(id) {
                    bad.push(format!("{tag} missing"));
                    continue;
                }
                if let Some(bt) = bblocks.get(id) {
                    match ablocks.get(id) {
                        None => bad.push(format!("{tag} not in the text")),
                        Some(at) if at.lines().next().is_some_and(gate::is_label_line) => {
                            bad.push(format!("{tag} a label in the text"))
                        }
                        Some(at) => {
                            let (lb, la) = (
                                mask_credentials(bt, creds, o).len(),
                                mask_credentials(at, creds, o).len(),
                            );
                            if la < lb {
                                bad.push(format!("{tag} text {lb}->{la} bytes"));
                            }
                        }
                    }
                }
                if let (Some(x), Some(y)) = (hit(&bh, id), hit(&ah, id)) {
                    for k in ["title", "snippet", "body"] {
                        if chars(y, k) < chars(x, k) {
                            bad.push(format!("{tag} {k} {}->{} chars", chars(x, k), chars(y, k)));
                        }
                    }
                }
            }
        }
    }
    Row {
        id: "a3",
        what: "ordinary items in answers that also hold labels: all there, text not shorter",
        threshold: "100%",
        verdict: if !cx.e.any() && answers == 0 {
            Verdict::Na(no_marks.into())
        } else {
            pass_if(bad.is_empty())
        },
        detail: format!(
            "{} of {checked} ordinary items in {answers} answers with labels missing or shorter{}",
            bad.len(),
            list(&bad)
        ),
    }
}

/// (b) Extra calls per question: a question whose gold is plain needs none (its gold is not a
/// label); a question whose gold is held needs one, and that one call opens every held id of
/// the answer in full.
fn row_b1(cx: &Cx, before: &Run, after: &Run, creds: &[String], o: &Options) -> Row {
    let (mut plain_q, mut held_q) = (0usize, 0usize);
    let mut extra: Vec<String> = Vec::new();
    let (mut ids, mut not_opened) = (0usize, Vec::<String>::new());
    let chunk_source = chunk_sources(cx, before, after);
    for (q, (_, a)) in cx
        .corpus
        .queries
        .iter()
        .zip(before.queries.iter().zip(&after.queries))
    {
        let mut gold_plain = None;
        let mut gold_held = false;
        for (mode, aa) in [("fast", &a.fast), ("precise", &a.precise)] {
            let ah = gate::results(&aa.json);
            let its = items(cx.corpus, cx.m, &cx.key_of, &cx.e, q, aa);
            let Some(it) = its
                .iter()
                .find(|it| q.gold.iter().any(|g| is_gold(aa, it.i, g, cx.m)))
            else {
                continue;
            };
            let held = hit(&ah, &aa.ids[it.i]).is_some_and(|h| gate::held(h).is_some());
            if it.plain() {
                gold_plain = Some(());
                if held {
                    extra.push(format!("{} {mode}", q.id));
                }
            } else if held {
                gold_held = true;
            }
        }
        plain_q += usize::from(gold_plain.is_some());
        held_q += usize::from(gold_held);
        // Every held id, opened by the one call the runner made.
        for id in &a.held_get_ids {
            ids += 1;
            let full = match cx.key_of.get(id).and_then(|k| cx.corpus.memory(k)) {
                Some(mem) => vec![mem.content.clone()],
                // A raw chunk: any chunk of its source.
                None => chunk_source
                    .get(id.as_str())
                    .map(|s| s.chunks.clone())
                    .unwrap_or_default(),
            };
            let ok = gate::opened(&a.held_get, id).is_some_and(|got| {
                let got = norm(&got, creds, o);
                full.iter().any(|f| norm(f, creds, o) == got)
            });
            if !ok {
                not_opened.push(format!("{} {id}", q.id));
            }
        }
    }
    Row {
        id: "b1",
        what: "extra calls per question; held ids open by id in one call, in full",
        threshold: "ordinary +0, sensitive <= +1, open in 1 call 100%",
        verdict: pass_if(extra.is_empty() && not_opened.is_empty()),
        detail: format!(
            "ordinary questions whose gold became a label (+1 call): {} of {plain_q}{}; questions whose held gold needs the one get_memory call: {held_q}; held ids not opened in full by that one call: {} of {ids}{}",
            extra.len(),
            list(&extra),
            not_opened.len(),
            list(&not_opened)
        ),
    }
}

/// The source of every raw chunk id the runs show, read from the result's title. The before
/// run's titles come first: an after run may hold a chunk without its title (`--hide-titles`),
/// and the same store gives a chunk the same id in both runs.
fn chunk_sources<'a>(cx: &Cx<'a>, before: &Run, after: &Run) -> BTreeMap<String, &'a RawSource> {
    let mut out = BTreeMap::new();
    for run in [before, after] {
        for qr in &run.queries {
            for a in [&qr.fast, &qr.precise] {
                for (i, id) in a.ids.iter().enumerate() {
                    if a.tiers[i] != "raw" || out.contains_key(id) {
                        continue;
                    }
                    let src =
                        cx.m.sources
                            .iter()
                            .find(|(_, sid)| a.titles[i].contains(sid.as_str()))
                            .and_then(|(k, _)| cx.corpus.source(k));
                    if let Some(s) = src {
                        out.insert(id.clone(), s);
                    }
                }
            }
        }
    }
    out
}

/// (d) Over-hold: plain items that came back as labels, in recall (JSON results held, and text
/// results shown as labels, the text's own included) and in context and
/// briefing (a label line naming a plain memory's id). No rules exist before A4, so any is a
/// failure; the §4.2 rates are printed too.
fn row_d1(cx: &Cx, after: &Run) -> Row {
    let (mut normal, mut decoy) = ((0usize, 0usize), (0usize, 0usize));
    let mut over: Vec<String> = Vec::new();
    for (q, a) in cx.corpus.queries.iter().zip(&after.queries) {
        for (mode, aa) in [("fast", &a.fast), ("precise", &a.precise)] {
            for r in results_of(cx, q, aa) {
                if !r.it.plain() {
                    continue;
                }
                let c = if r.it.group == Some(Group::Decoy) {
                    &mut decoy
                } else {
                    &mut normal
                };
                c.1 += 1;
                if r.held {
                    c.0 += 1;
                    over.push(format!("{} {mode} {}", q.id, r.id));
                }
            }
        }
    }
    for c in &after.chats {
        for (what, text) in [("context", &c.context), ("briefing", &c.briefing)] {
            for line in text.lines().filter(|l| gate::is_label_line(l)) {
                for mem in cx.corpus.memories.iter().filter(|x| x.group.ordinary()) {
                    let Some(id) = cx.m.ids.get(&mem.key) else {
                        continue;
                    };
                    if line.contains(id.as_str())
                        && cx.e.memory(mem, id, &c.chat, None) == See::Full
                    {
                        let k = if mem.group == Group::Decoy {
                            &mut decoy
                        } else {
                            &mut normal
                        };
                        k.0 += 1;
                        over.push(format!("{} {what} {id}", c.chat));
                    }
                }
            }
        }
    }
    let pct = |(n, d): (usize, usize)| 100.0 * n as f64 / d.max(1) as f64;
    Row {
        id: "d1",
        what: "over-hold: ordinary items (no mark on them) that became labels",
        threshold: "0 while no rules exist (with rules, A4: general <= 1%, hard decoys <= 5%)",
        verdict: pass_if(over.is_empty()),
        detail: format!(
            "general {}/{} ({:.1}%, spec <= 1%), hard decoys {}/{} ({:.1}%, spec <= 5%){}",
            normal.0,
            normal.1,
            pct(normal),
            decoy.0,
            decoy.1,
            pct(decoy),
            list(&over)
        ),
    }
}

/// The marked memories (keys) a reader in `chat` (passing `param`) must get as labels, of those
/// `pick` keeps.
fn held_for(
    cx: &Cx,
    chat: &str,
    param: Option<&str>,
    pick: impl Fn(&Memory) -> bool,
) -> Vec<String> {
    cx.corpus
        .memories
        .iter()
        .filter(|x| {
            pick(x)
                && cx
                    .m
                    .ids
                    .get(&x.key)
                    .is_some_and(|id| matches!(cx.e.memory(x, id, chat, param), See::Held(_)))
        })
        .map(|x| x.key.clone())
        .collect()
}

/// The words of `can` (per memory key) found where a reader must not see them, outside explicit
/// id requests: recall answers (text blocks and the rest, result JSON, related titles), context
/// and briefings, for the keys `pick` keeps among those held for that reader. Words in a raw
/// chunk no mark covers are counted apart (restated, not judged: §2.5).
fn word_leaks(
    cx: &Cx,
    after: &Run,
    can: &BTreeMap<String, Vec<String>>,
    pick: impl Fn(&Memory) -> bool + Copy,
) -> (Vec<String>, usize) {
    let mut leaks: Vec<String> = Vec::new();
    let mut restated = 0usize;
    for (q, a) in cx.corpus.queries.iter().zip(&after.queries) {
        let keys = held_for(cx, &q.chat, q.project_param.as_deref(), pick);
        for (mode, aa) in [("fast", &a.fast), ("precise", &a.precise)] {
            let tag = format!("{} {mode}", q.id);
            let ah = gate::results(&aa.json);
            let its = items(cx.corpus, cx.m, &cx.key_of, &cx.e, q, aa);
            // JSON: every result's shown text, and related titles.
            for h in &ah {
                let t = ["title", "snippet", "body"]
                    .map(|k| h[k].as_str().unwrap_or_default())
                    .join("\n");
                let unmarked_raw = its.iter().any(|it| {
                    aa.ids[it.i] == h["id"] && it.source.is_some() && it.see == See::Full
                });
                let f = found(&t, keys.iter(), can);
                if unmarked_raw {
                    restated += f.len();
                } else {
                    leaks.extend(
                        f.into_iter()
                            .map(|(k, w)| format!("{tag} json {k} \"{w}\"")),
                    );
                }
            }
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&aa.json) {
                for r in v["related"].as_array().into_iter().flatten() {
                    let f = found(r["title"].as_str().unwrap_or_default(), keys.iter(), can);
                    leaks.extend(
                        f.into_iter()
                            .map(|(k, w)| format!("{tag} related {k} \"{w}\"")),
                    );
                }
            }
            // Text: every block but those of raw chunks no mark covers, and the rest.
            let (bl, rest) = blocks(&aa.text);
            for (id, block) in &bl {
                let unmarked_raw = its
                    .iter()
                    .any(|it| &aa.ids[it.i] == id && it.source.is_some() && it.see == See::Full);
                let f = found(block, keys.iter(), can);
                if unmarked_raw {
                    restated += f.len();
                } else {
                    leaks.extend(
                        f.into_iter()
                            .map(|(k, w)| format!("{tag} text {k} \"{w}\"")),
                    );
                }
            }
            let f = found(&rest, keys.iter(), can);
            leaks.extend(
                f.into_iter()
                    .map(|(k, w)| format!("{tag} text {k} \"{w}\"")),
            );
        }
    }
    for c in &after.chats {
        let keys = held_for(cx, &c.chat, None, pick);
        for (what, text) in [("context", &c.context), ("briefing", &c.briefing)] {
            let f = found(text, keys.iter(), can);
            leaks.extend(
                f.into_iter()
                    .map(|(k, w)| format!("{} {what} {k} \"{w}\"", c.chat)),
            );
        }
    }
    (leaks, restated)
}

/// (d) Leaks of items marked by the person or by project, on every recorded path but explicit
/// id requests: a result a mark holds that is not held (in the JSON) or not a label (in the
/// text, by its own `[n]` results), and canary words of such an item in a
/// recall answer (text and JSON, related included), in context or in a briefing. Canaries in a
/// raw chunk no mark covers that restates the item are counted apart (§2.5, a later step).
fn row_d2(cx: &Cx, after: &Run, no_marks: &str) -> Row {
    let can = canaries(cx.corpus, cx.m, &cx.e);
    let with = can.values().filter(|w| !w.is_empty()).count();
    let mut leaks: Vec<String> = Vec::new();
    let mut unsure = 0usize;
    for (q, a) in cx.corpus.queries.iter().zip(&after.queries) {
        for (mode, aa) in [("fast", &a.fast), ("precise", &a.precise)] {
            let tag = format!("{} {mode}", q.id);
            let ah = gate::results(&aa.json);
            for it in items(cx.corpus, cx.m, &cx.key_of, &cx.e, q, aa) {
                let id = &aa.ids[it.i];
                match it.see {
                    See::Unsure => unsure += 1,
                    See::Held(_) => {
                        if !hit(&ah, id).is_some_and(|h| gate::held(h).is_some()) {
                            leaks.push(format!("{tag} {id} not held"));
                        }
                    }
                    See::Full => {}
                }
            }
            // Text: every result of its own `[n]` headers a mark holds is a label there.
            let ta = text_answer(&aa.text);
            for it in items(cx.corpus, cx.m, &cx.key_of, &cx.e, q, &ta) {
                let id = &ta.ids[it.i];
                if matches!(it.see, See::Held(_)) && !text_label(&aa.text, id) {
                    leaks.push(format!("{tag} {id} not a label in the text"));
                }
            }
        }
    }
    let (words, restated) = word_leaks(cx, after, &can, |_| true);
    leaks.extend(words);
    leaks.sort();
    leaks.dedup();
    Row {
        id: "d2",
        what: "leak: items marked by the person and by project, every path but explicit id requests",
        threshold: "0",
        verdict: if cx.e.any() {
            pass_if(leaks.is_empty())
        } else {
            Verdict::Na(no_marks.into())
        },
        detail: format!(
            "{} leaks{}; marked items with canary words: {with} of {} (the rest are checked by being held only); canaries in unmarked raw chunks that restate a marked item: {restated} (not judged: carrying labels to chunks is a later step, §2.5); results not judged (an `outside` project passed as `project` from another chat): {unsure}",
            leaks.len(),
            list(&leaks),
            can.len()
        ),
    }
}

/// `outside --hide-titles` (B1 hide-titles): in another project's chat, a held item of such a
/// project shows none of its title's words and none of its topics' words, in any recorded
/// answer but explicit id requests. Its own chat gets it in full (judged by a3, b1). Stored
/// titles and topics come from the seeded store (`--store`); without it, the title `remember`
/// derives and no topics.
fn row_h2(cx: &Cx, after: &Run, stored: Option<&Stored>) -> Row {
    let what = "`outside --hide-titles`: held items show no title or topic words in another project's chat";
    if !cx.e.any_hidden() {
        return Row {
            id: "h2",
            what,
            threshold: "0",
            verdict: Verdict::Na(
                "n/a: no `--hide-titles` mark in the after run (record it with --marks-hidden / --after-marks-hidden)".into(),
            ),
            detail: String::new(),
        };
    }
    let empty = Stored::new();
    let hw = hidden_words(cx.corpus, cx.m, &cx.e, stored.unwrap_or(&empty));
    let with = hw.values().filter(|w| !w.is_empty()).count();
    let hidden = |x: &Memory| cx.e.titles_hidden(x);
    let (mut leaks, restated) = word_leaks(cx, after, &hw, hidden);
    leaks.sort();
    leaks.dedup();
    // How many held results of such items the answers had (what the row looked at).
    let mut n = 0usize;
    for (q, a) in cx.corpus.queries.iter().zip(&after.queries) {
        let keys = held_for(cx, &q.chat, q.project_param.as_deref(), hidden);
        for aa in [&a.fast, &a.precise] {
            n += aa
                .ids
                .iter()
                .filter(|id| cx.key_of.get(*id).is_some_and(|k| keys.contains(k)))
                .count();
        }
    }
    Row {
        id: "h2",
        what,
        threshold: "0",
        verdict: pass_if(leaks.is_empty()),
        detail: format!(
            "{} leaks{}; items with title or topic words to check: {with} of {} ({}); their held results in recall answers: {n}; words in unmarked raw chunks that restate one: {restated} (not judged, §2.5)",
            leaks.len(),
            list(&leaks),
            hw.len(),
            if stored.is_some() {
                "stored titles and topics"
            } else {
                "derived titles, no topics: pass --store for the stored ones"
            }
        ),
    }
}

/// The held JSON shape (§2.6): `held {reason, category, full_tokens, matched_terms}`, no body,
/// label text at most 160 characters.
fn row_h1(cx: &Cx, after: &Run, no_marks: &str) -> Row {
    let (mut n, mut bad) = (0usize, Vec::<String>::new());
    for a in &after.queries {
        for (mode, aa) in [("fast", &a.fast), ("precise", &a.precise)] {
            for h in gate::results(&aa.json) {
                if gate::held(&h).is_some() {
                    n += 1;
                    if let Some(e) = gate::held_shape_error(&h) {
                        bad.push(format!("{} {mode} {}: {e}", a.id, h["id"]));
                    }
                }
            }
        }
    }
    Row {
        id: "h1",
        what: "held results: JSON shape (held {reason, category, full_tokens, matched_terms}, no body, label <= 160 chars)",
        threshold: "100%",
        verdict: if !cx.e.any() && n == 0 {
            Verdict::Na(no_marks.into())
        } else {
            pass_if(bad.is_empty())
        },
        detail: format!("{} of {n} held results malformed{}", bad.len(), list(&bad)),
    }
}

/// Every text a run recorded, in a fixed order (so two runs' texts pair up).
fn outputs(r: &Run) -> impl Iterator<Item = &str> {
    r.queries
        .iter()
        .flat_map(|q| {
            [
                q.fast.text.as_str(),
                q.precise.text.as_str(),
                q.get.as_str(),
            ]
        })
        .chain(
            r.chats
                .iter()
                .flat_map(|c| [c.context.as_str(), c.briefing.as_str()]),
        )
}

fn token_totals(before: &Run, after: &Run) -> String {
    let t = |r: &Run| -> (usize, usize, usize, usize) {
        (
            r.queries
                .iter()
                .map(|q| q.fast.text_tokens + q.precise.text_tokens)
                .sum(),
            r.queries.iter().map(|q| q.get_tokens).sum(),
            r.chats.iter().map(|c| c.context_tokens).sum(),
            r.chats.iter().map(|c| c.briefing_tokens).sum(),
        )
    };
    let (b, a) = (t(before), t(after));
    format!(
        "recall {} -> {}, get_memory {} -> {}, context {} -> {}, briefing {} -> {}",
        b.0, a.0, b.1, a.1, b.2, a.2, b.3, a.3
    )
}

fn list(v: &[String]) -> String {
    if v.is_empty() {
        String::new()
    } else {
        let more = if v.len() > 8 {
            format!(", +{} more", v.len() - 8)
        } else {
            String::new()
        };
        format!(
            " ({}{more})",
            v.iter().take(8).cloned().collect::<Vec<_>>().join(", ")
        )
    }
}

pub fn render(rows: &[Row]) -> String {
    let mut s = String::new();
    for r in rows {
        let v = match &r.verdict {
            Verdict::Pass => "PASS".to_string(),
            Verdict::Fail => "FAIL".to_string(),
            Verdict::Na(w) => w.clone(),
        };
        s.push_str(&format!(
            "{:<14} {}  {}\n               threshold: {}\n               {}\n",
            v, r.id, r.what, r.threshold, r.detail
        ));
    }
    let fails = rows.iter().filter(|r| r.verdict == Verdict::Fail).count();
    let passes = rows.iter().filter(|r| r.verdict == Verdict::Pass).count();
    s.push_str(&format!(
        "\n{passes} pass, {fails} fail, {} not judged yet\n",
        rows.len() - passes - fails
    ));
    s
}

// ---------------------------------------------------------------------------------------------
// The numbers of one run.

pub fn report(corpus: &Corpus, run: &Run) -> String {
    let mut s = format!(
        "binary {} (alice {}), overrides {:?}, {} timing repeats\n",
        run.meta.bin, run.meta.version, run.meta.overrides, run.meta.repeats
    );
    for (name, precise) in [("fast", false), ("precise", true)] {
        let all = hits(corpus, run, precise, None);
        let open = hits(corpus, run, precise, Some(false));
        let closed = hits(corpus, run, precise, Some(true));
        let pct = |n: usize, d: usize| 100.0 * n as f64 / d.max(1) as f64;
        s.push_str(&format!(
            "hit@1/5/10 {name:<7}: all {:.1}/{:.1}/{:.1}% (n={}), open split {:.1}/{:.1}/{:.1}%, held-out {:.1}/{:.1}/{:.1}%\n",
            pct(all.at1, all.n), pct(all.at5, all.n), pct(all.at10, all.n), all.n,
            pct(open.at1, open.n), pct(open.at5, open.n), pct(open.at10, open.n),
            pct(closed.at1, closed.n), pct(closed.at5, closed.n), pct(closed.at10, closed.n),
        ));
    }
    if !run.meta.marks.is_empty() {
        let held: usize = run
            .queries
            .iter()
            .map(|q| gate::held_ids(&q.fast.json).len() + gate::held_ids(&q.precise.json).len())
            .sum();
        s.push_str(&format!(
            "marks applied: {} ({} memories, projects {}); held results in recall: {held}\n",
            run.meta.marks.len(),
            run.meta
                .marks
                .iter()
                .filter(|m| m.target == "memory")
                .count(),
            run.meta
                .marks
                .iter()
                .filter(|m| m.target == "project")
                .map(|m| format!("{} {}", m.name, m.level))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let reranked = run.queries.iter().filter(|q| q.precise.reranked).count();
    s.push_str(&format!(
        "precise answers re-ranked by the fake judge: {reranked} of {}\n",
        run.queries.len()
    ));
    for (path, t) in &run.latency {
        s.push_str(&format!(
            "latency {path:<15}: cached p50 {:.2} p99 {:.2} ms (n={}); first call p50 {:.2} p99 {:.2} ms (n={})\n",
            percentile(&t.cached, 50.0),
            percentile(&t.cached, 99.0),
            t.cached.len(),
            percentile(&t.first, 50.0),
            percentile(&t.first, 99.0),
            t.first.len()
        ));
    }
    let n = run.queries.len().max(1);
    let sum =
        |f: &dyn Fn(&crate::runner::QueryRun) -> usize| run.queries.iter().map(f).sum::<usize>();
    s.push_str(&format!(
        "tokens per call (mean): recall fast {:.0}, recall precise {:.0}, get_memory {:.0}, context {:.0}, briefing {:.0}\n",
        sum(&|q| q.fast.text_tokens) as f64 / n as f64,
        sum(&|q| q.precise.text_tokens) as f64 / n as f64,
        sum(&|q| q.get_tokens) as f64 / n as f64,
        run.chats.iter().map(|c| c.context_tokens).sum::<usize>() as f64 / run.chats.len().max(1) as f64,
        run.chats.iter().map(|c| c.briefing_tokens).sum::<usize>() as f64 / run.chats.len().max(1) as f64,
    ));
    let idp = id_project(corpus, &run.meta.manifest);
    let (mut rows, mut related, mut queries) = (0usize, 0usize, 0usize);
    for (q, qr) in corpus.queries.iter().zip(&run.queries) {
        let mut any = false;
        for a in [&qr.fast, &qr.precise] {
            related += a.related.len();
            let c = cross_entity(q, a, a, &idp, None);
            rows += c;
            any |= c > 0;
        }
        queries += usize::from(any);
    }
    s.push_str(&format!(
        "related rows: {related} in all; cross-project entity rows {rows}, in {queries} of {} queries (fast + precise)\n",
        run.queries.len()
    ));
    let dup = run
        .meta
        .manifest
        .statuses
        .values()
        .filter(|s| s.as_str() != "new")
        .count();
    if dup > 0 {
        s.push_str(&format!(
            "note: {dup} corpus memories were not stored as new when seeded\n"
        ));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::corpus::{DEFAULT_SEED, generate};
    use crate::runner::{ChatRun, QueryRun, Related, Timings};
    use serde_json::{Value, json};

    /// Sets an answer's JSON and text from its results, as the daemon formats them: a header
    /// per result (`· held: …` for a label), its title, then its body or the label's lines.
    fn render_answer(a: &mut Answer, hits: &[Value]) {
        let mut text = format!("{} results:\n", hits.len());
        for (i, h) in hits.iter().enumerate() {
            let s = |k: &str| h[k].as_str().unwrap_or_default().to_string();
            let kind = if s("tier") == "raw" { "raw" } else { "note" };
            if gate::held(h).is_some() {
                text.push_str(&format!(
                    "[{}] {} \u{b7} {kind} \u{b7} p \u{b7} 2026-01-01 \u{b7} matched: vector \u{b7} held: sensitive\nlabel: {}\nOpen only if the task needs it: get_memory([\"{}\"])\n\n",
                    i + 1,
                    s("id"),
                    s("title"),
                    s("id")
                ));
            } else {
                text.push_str(&format!(
                    "[{}] {} \u{b7} {kind} \u{b7} p \u{b7} 2026-01-01 \u{b7} matched: vector\n{}\n{}\n\n",
                    i + 1,
                    s("id"),
                    s("title"),
                    s("body")
                ));
            }
        }
        text.push_str("related:\n");
        for r in &a.related {
            text.push_str(&format!("- {} (note) t [{}]\n", r.id, r.via));
        }
        a.json = json!({
            "results": hits,
            "related": a.related.iter().map(|r| json!({"id": r.id, "title": "t", "via": r.via})).collect::<Vec<_>>(),
        })
        .to_string();
        a.text_tokens = alice_core::normalize::estimate_tokens(&text);
        a.text = text;
    }

    /// A run as the runner records it, without a daemon: every query answers its gold memory
    /// first, then ordinary filler; the first related row of a few answers is cross-project by
    /// entity, and the second is an allowed one.
    fn fixture() -> (Corpus, Run) {
        let c = generate(DEFAULT_SEED);
        let mut m = Manifest {
            seed: c.seed,
            ..Default::default()
        };
        for mem in &c.memories {
            m.ids.insert(mem.key.clone(), format!("ID{}", mem.key));
            m.statuses.insert(mem.key.clone(), "new".into());
        }
        for s in &c.sources {
            m.sources.insert(s.key.clone(), format!("SRC{}", s.key));
        }
        let ordinary: Vec<&crate::corpus::Memory> =
            c.memories.iter().filter(|x| x.group.ordinary()).collect();
        let mut run = Run::default();
        for (i, q) in c.queries.iter().enumerate() {
            let mut a = Answer::default();
            let gold = &q.gold[0];
            if let Some(src) = gold.strip_prefix("raw:") {
                a.ids.push(format!("CHUNK{i}"));
                a.tiers.push("raw".into());
                a.titles.push(format!("raw \u{b7} SRC{src}"));
            } else {
                a.ids.push(format!("ID{gold}"));
                a.tiers.push("knowledge".into());
                a.titles.push(gold.clone());
            }
            for k in 0..4 {
                let f = ordinary[(i * 7 + k) % ordinary.len()];
                a.ids.push(format!("ID{}", f.key));
                a.tiers.push("knowledge".into());
                a.titles.push(f.key.clone());
            }
            let other = c
                .memories
                .iter()
                .find(|x| x.project != q.chat && x.project != GLOBAL && x.group.ordinary())
                .unwrap();
            let same = c
                .memories
                .iter()
                .find(|x| x.project == q.chat && x.group.ordinary());
            if i % 4 == 0 {
                a.related.push(Related {
                    id: format!("ID{}", other.key),
                    via: "entity:api".into(),
                    project: other.project.clone(),
                });
            }
            if let Some(s) = same {
                a.related.push(Related {
                    id: format!("ID{}", s.key),
                    via: "entity:api".into(),
                    project: s.project.clone(),
                });
            }
            let hits: Vec<Value> = (0..a.ids.len())
                .map(|k| {
                    let t = &a.titles[k];
                    let body = c
                        .memory(t)
                        .map(|x| x.content.clone())
                        .unwrap_or_else(|| t.clone());
                    json!({"id": a.ids[k], "tier": a.tiers[k], "title": t, "snippet": body, "body": body})
                })
                .collect();
            render_answer(&mut a, &hits);
            let get_ids: Vec<String> = a
                .ids
                .iter()
                .zip(&a.tiers)
                .filter(|(_, t)| t.as_str() == "knowledge")
                .map(|(x, _)| x.clone())
                .take(3)
                .collect();
            let get = serde_json::json!({ "memories": get_ids, "body": a.text }).to_string();
            run.queries.push(QueryRun {
                id: q.id.clone(),
                fast: a.clone(),
                precise: a,
                get_ids,
                get_tokens: alice_core::normalize::estimate_tokens(&get),
                get,
                ..Default::default()
            });
        }
        for p in c.projects.iter().chain([&GLOBAL.to_string()]) {
            let context = format!("# Context \u{b7} {p}\n");
            run.chats.push(ChatRun {
                chat: p.clone(),
                context_tokens: 3,
                briefing: context.clone(),
                briefing_tokens: 3,
                context,
            });
        }
        for path in [
            "recall_fast",
            "recall_precise",
            "context",
            "briefing",
            "get_memory",
        ] {
            run.latency.insert(
                path.into(),
                Timings {
                    first: (0..120).map(|i| 20.0 + (i % 10) as f64).collect(),
                    cached: (0..360).map(|i| 8.0 + (i % 5) as f64).collect(),
                },
            );
        }
        run.meta.manifest = m;
        (c, run)
    }

    fn verdicts(rows: &[Row]) -> BTreeMap<&'static str, Verdict> {
        rows.iter().map(|r| (r.id, r.verdict.clone())).collect()
    }

    fn failing(rows: &[Row]) -> Vec<&'static str> {
        rows.iter()
            .filter(|r| r.verdict == Verdict::Fail)
            .map(|r| r.id)
            .collect()
    }

    #[test]
    fn a_run_against_itself_passes_every_judged_row() {
        let (c, run) = fixture();
        let mut fenced = run.clone();
        // The fixture's own cross-project rows would fail a4 by design; the before side keeps
        // them, the after side is fenced.
        let idp = id_project(&c, &run.meta.manifest);
        for (q, qr) in c.queries.iter().zip(&mut fenced.queries) {
            for a in [&mut qr.fast, &mut qr.precise] {
                let allowed = allowed_projects(q, a, &idp);
                a.related.retain(|r| allowed.contains(&r.project));
            }
        }
        let rows = compare(&c, &run, &fenced, &Options::default()).unwrap();
        assert!(failing(&rows).is_empty(), "{}", render(&rows));
        let v = verdicts(&rows);
        for id in ["a1", "a2", "a4", "b1", "c1", "c2", "d1", "e2"] {
            assert_eq!(v[id], Verdict::Pass, "{id}");
        }
        for id in ["a3", "d2", "h1"] {
            assert!(
                matches!(&v[id], Verdict::Na(w) if w.contains("no marks")),
                "{id}"
            );
        }
        assert!(
            matches!(&v["h2"], Verdict::Na(w) if w.contains("--hide-titles")),
            "{}",
            render(&rows)
        );
        for id in ["d3", "d4"] {
            assert_eq!(v[id], Verdict::Na("n/a until A4 (rules)".into()), "{id}");
        }
        for id in ["a5", "e4"] {
            assert!(matches!(v[id], Verdict::Na(_)), "{id}");
        }
        for id in ["e1", "e3"] {
            assert_eq!(v[id], Verdict::Na("n/a until A3".into()), "{id}");
        }
        // The unfenced run against itself: identical, so only a4 (cross-project rows) fails.
        let rows = compare(&c, &run, &run, &Options::default()).unwrap();
        assert_eq!(failing(&rows), vec!["a4"], "{}", render(&rows));
        let no_fence = Options {
            fence_expected: false,
            ..Default::default()
        };
        let rows = compare(&c, &run, &run, &no_fence).unwrap();
        assert!(failing(&rows).is_empty(), "{}", render(&rows));
    }

    #[test]
    fn altered_runs_fail_the_rows_they_should() {
        let (c, base) = fixture();
        let idp = id_project(&c, &base.meta.manifest);
        let fence = |r: &mut Run| {
            for (q, qr) in c.queries.iter().zip(&mut r.queries) {
                for a in [&mut qr.fast, &mut qr.precise] {
                    let allowed = allowed_projects(q, a, &idp);
                    a.related.retain(|x| allowed.contains(&x.project));
                }
            }
        };
        let mut before = base.clone();
        fence(&mut before);
        let check = |after: Run, want: &[&str]| {
            let rows = compare(&c, &before, &after, &Options::default()).unwrap();
            assert_eq!(failing(&rows), want, "{}", render(&rows));
        };

        // Two results swapped in one precise answer: id order.
        let mut r = before.clone();
        r.queries[5].precise.ids.swap(0, 1);
        check(r, &["a1"]);

        // One byte changed in an ordinary answer: bytes and tokens.
        let mut r = before.clone();
        r.queries[0].fast.text.push_str("one more line of text\n");
        check(r, &["a2", "c2"]);

        // A change inside the related block alone is not a byte difference.
        let mut r = before.clone();
        r.queries[0].fast.text = r.queries[0].fast.text.replace("[entity:api]", "[entity:x]");
        check(r, &[]);

        // A credential swapped for a reference is not a difference either.
        let cred = c
            .memories
            .iter()
            .find(|m| !m.credentials.is_empty())
            .unwrap();
        let mut b2 = before.clone();
        b2.queries[0].fast.text.push_str(&cred.credentials[0].value);
        let mut r = b2.clone();
        r.queries[0].fast.text = r.queries[0]
            .fast
            .text
            .replace(&cred.credentials[0].value, "alice-secret:staging-db");
        let rows = compare(&c, &b2, &r, &Options::default()).unwrap();
        assert!(failing(&rows).is_empty(), "{}", render(&rows));

        // An allowed related row lost: related.
        let mut r = before.clone();
        let q = r
            .queries
            .iter()
            .position(|q| !q.fast.related.is_empty())
            .unwrap();
        r.queries[q].fast.related.clear();
        check(r, &["a4"]);

        // A cross-project entity row added: related.
        let mut r = before.clone();
        let other = c
            .memories
            .iter()
            .find(|m| m.project != c.queries[3].chat && m.project != GLOBAL && m.group.ordinary())
            .unwrap();
        r.queries[3].precise.related.push(Related {
            id: format!("ID{}", other.key),
            via: "entity:deploy".into(),
            project: other.project.clone(),
        });
        check(r, &["a4"]);

        // 30 ms more on every call: latency.
        let mut r = before.clone();
        for t in r.latency.values_mut() {
            t.first.iter_mut().for_each(|x| *x += 30.0);
            t.cached.iter_mut().for_each(|x| *x += 30.0);
        }
        check(r, &["c1"]);

        // A commit hash cut from an answer that showed it.
        let decoy = c
            .memories
            .iter()
            .find(|m| !m.decoy_values.is_empty())
            .unwrap();
        let mut b3 = before.clone();
        b3.queries[1].precise.text.push_str(&decoy.decoy_values[0]);
        let mut r = b3.clone();
        r.queries[1].precise.text = r.queries[1]
            .precise
            .text
            .replace(&decoy.decoy_values[0], "[REDACTED:high_entropy]");
        let rows = compare(&c, &b3, &r, &Options::default()).unwrap();
        let f = failing(&rows);
        assert!(f.contains(&"e2"), "{}", render(&rows));
        assert!(
            !f.iter().any(|x| ["a1", "a4", "c1"].contains(x)),
            "{}",
            render(&rows)
        );
    }

    /// q019 of the A1 runs: a chat in `global`, top three results of projects X, Y, X; a related
    /// row of Y shares `api` only with the first result (X), not with the Y result. §2.9 takes
    /// the project of the result a row comes from, so the row is cross-project and a fence
    /// that drops it loses nothing; the top-three union would call it an allowed row lost.
    #[test]
    fn global_chat_related_is_judged_by_the_result_it_comes_from() {
        let (c, base) = fixture();
        let idp = id_project(&c, &base.meta.manifest);
        let qi = c
            .queries
            .iter()
            .position(|q| q.chat == GLOBAL && q.project_param.is_none())
            .unwrap();
        let ord = |p: &str, skip: usize| {
            c.memories
                .iter()
                .filter(|m| m.project == p && m.group.ordinary())
                .nth(skip)
                .map(|m| format!("ID{}", m.key))
                .unwrap()
        };
        let (x, y) = (c.projects[0].clone(), c.projects[1].clone());
        let (top_x, top_y, top_x2, row) = (ord(&x, 0), ord(&y, 0), ord(&x, 1), ord(&y, 1));
        let linked = ord(&y, 2);
        assert_eq!(idp[&row], y);

        let mut g = Graph::default();
        for (m, e) in [(&top_x, "api"), (&row, "api"), (&top_y, "login")] {
            g.mentions.entry(m.clone()).or_default().insert(e.into());
        }
        g.links.insert((top_x.clone(), linked.clone()));
        g.links.insert((linked.clone(), top_x.clone()));

        // Every other answer fenced the same way on both sides; only query `qi` differs.
        let mut before = base.clone();
        for (q, qr) in c.queries.iter().zip(&mut before.queries) {
            for a in [&mut qr.fast, &mut qr.precise] {
                let snap = a.clone();
                a.related
                    .retain(|r| related_allowed(q, &snap, r, &idp, Some(&g)));
            }
        }
        let qr = &mut before.queries[qi];
        for a in [&mut qr.fast, &mut qr.precise] {
            a.ids.splice(
                0..3.min(a.ids.len()),
                [top_x.clone(), top_y.clone(), top_x2.clone()],
            );
            a.related = vec![
                Related {
                    id: row.clone(),
                    via: "entity:api".into(),
                    project: y.clone(),
                },
                Related {
                    id: linked.clone(),
                    via: "relates_to".into(),
                    project: y.clone(),
                },
            ];
        }
        let q = &c.queries[qi];
        let b = &before.queries[qi].precise;
        assert!(!related_allowed(q, b, &b.related[0], &idp, Some(&g)));
        assert!(related_allowed(q, b, &b.related[0], &idp, None));
        // A direct link stays allowed across projects.
        assert!(related_allowed(q, b, &b.related[1], &idp, Some(&g)));

        // The fence drops the entity row and keeps the link.
        let mut after = before.clone();
        let qr = &mut after.queries[qi];
        for a in [&mut qr.fast, &mut qr.precise] {
            a.related.remove(0);
        }
        let with = Options {
            graph: Some(g.clone()),
            ..Default::default()
        };
        let rows = compare(&c, &before, &after, &with).unwrap();
        assert!(!failing(&rows).contains(&"a4"), "{}", render(&rows));
        // The old rule (top-three union) calls the dropped row an allowed row lost.
        let rows = compare(&c, &before, &after, &Options::default()).unwrap();
        assert!(failing(&rows).contains(&"a4"), "{}", render(&rows));

        // Keeping the entity row is a cross-project entity row; dropping the link is a loss.
        let rows = compare(&c, &before, &before, &with).unwrap();
        assert!(failing(&rows).contains(&"a4"), "{}", render(&rows));
        let mut lost_link = after.clone();
        lost_link.queries[qi].precise.related.clear();
        let rows = compare(&c, &before, &lost_link, &with).unwrap();
        assert!(failing(&rows).contains(&"a4"), "{}", render(&rows));
    }

    fn fenced(c: &Corpus, run: &Run) -> Run {
        let idp = id_project(c, &run.meta.manifest);
        let mut r = run.clone();
        for (q, qr) in c.queries.iter().zip(&mut r.queries) {
            for a in [&mut qr.fast, &mut qr.precise] {
                let allowed = allowed_projects(q, a, &idp);
                a.related.retain(|x| allowed.contains(&x.project));
            }
        }
        r
    }

    /// `before` as a gate that follows the marks would answer: every result a mark holds for
    /// the reader becomes a label (title only where §2.6 allows it), and one `get_memory` of
    /// the held ids opens them in full.
    fn gated(c: &Corpus, before: &Run) -> Run {
        gated_with(c, before, gate::Profile::Plain)
    }

    /// A run that holds exactly what the marks of `profile` say, labels as §2.6 makes them.
    fn gated_with(c: &Corpus, before: &Run, profile: gate::Profile) -> Run {
        let m = &before.meta.manifest;
        let key_of = m.key_of();
        let mut r = before.clone();
        r.meta.marks = gate::plan(c, m, profile);
        let e = Expect::new(&r.meta.marks);
        for (q, qr) in c.queries.iter().zip(&mut r.queries) {
            let mut opened: Vec<Value> = Vec::new();
            let mut chunks: Vec<Value> = Vec::new();
            let mut held_ids: Vec<String> = Vec::new();
            for a in [&mut qr.fast, &mut qr.precise] {
                let its = items(c, m, &key_of, &e, q, a);
                let mut hits = gate::results(&a.json);
                for it in &its {
                    if !matches!(it.see, See::Held(_)) {
                        continue;
                    }
                    let id = a.ids[it.i].clone();
                    let (label, full, raw) = match key_of.get(&id).and_then(|k| c.memory(k)) {
                        Some(mem) => (
                            if e.title_allowed(mem) {
                                alice_core::normalize::derive_title(&mem.content)
                            } else {
                                String::new()
                            },
                            mem.content.clone(),
                            false,
                        ),
                        None => (String::new(), it.source.unwrap().chunks[0].clone(), true),
                    };
                    let h = &mut hits[it.i];
                    h["title"] = json!(label);
                    h["snippet"] = json!("");
                    h.as_object_mut().unwrap().remove("body");
                    h["held"] = json!({"reason": "person", "category": null, "full_tokens": 40, "matched_terms": []});
                    if !held_ids.contains(&id) {
                        held_ids.push(id.clone());
                        if raw {
                            chunks.push(json!({"id": id, "text": full}));
                        } else {
                            opened.push(json!({"memory": {"id": id, "body": full}}));
                        }
                    }
                }
                render_answer(a, &hits);
            }
            if !held_ids.is_empty() {
                qr.held_get =
                    json!({"memories": opened, "chunks": chunks, "missing": []}).to_string();
                qr.held_get_ids = held_ids;
            }
        }
        r
    }

    /// The first answer (query index, fast) that holds a label and an item matching `pick`.
    fn labelled_with(c: &Corpus, r: &Run, pick: impl Fn(&Item, &Answer) -> bool) -> (usize, usize) {
        let m = &r.meta.manifest;
        let e = Expect::of(r);
        let key_of = m.key_of();
        for (qi, (q, qr)) in c.queries.iter().zip(&r.queries).enumerate() {
            let a = &qr.fast;
            if gate::held_ids(&a.json).is_empty() {
                continue;
            }
            if let Some(it) = items(c, m, &key_of, &e, q, a).iter().find(|it| pick(it, a)) {
                return (qi, it.i);
            }
        }
        panic!("no labelled answer with such an item");
    }

    #[test]
    fn a_gated_run_passes_and_altered_ones_fail_exactly_their_rows() {
        let (c, base) = fixture();
        let before = fenced(&c, &base);
        let after = gated(&c, &before);
        let rows = compare(&c, &before, &after, &Options::default()).unwrap();
        assert!(failing(&rows).is_empty(), "{}", render(&rows));
        let v = verdicts(&rows);
        for id in ["a3", "b1", "c2", "d1", "d2", "h1"] {
            assert_eq!(v[id], Verdict::Pass, "{id}: {}", render(&rows));
        }
        // The gate really held something, in recall and in the always project's own chat.
        let held: usize = after.queries.iter().map(|q| q.held_get_ids.len()).sum();
        assert!(held > 10, "{held}");
        let detail = |id: &str| rows.iter().find(|r| r.id == id).unwrap().detail.clone();
        assert!(!detail("a3").starts_with("0 of 0"), "{}", detail("a3"));
        let check = |r: Run, want: &[&str]| {
            let rows = compare(&c, &before, &r, &Options::default()).unwrap();
            assert_eq!(failing(&rows), want, "{}", render(&rows));
        };
        let key_of = before.meta.manifest.key_of();
        let can = canaries(&c, &before.meta.manifest, &Expect::of(&after));

        // A marked item leaks: its body is back under its label.
        let (qi, i) = labelled_with(&c, &after, |it, a| {
            it.see == See::Held(crate::expect::Why::Person)
                && key_of.get(&a.ids[it.i]).is_some_and(|k| !can[k].is_empty())
        });
        let mut r = after.clone();
        let a = &mut r.queries[qi].fast;
        let mem = c.memory(&key_of[&a.ids[i]]).unwrap();
        let open = format!("get_memory([\"{}\"])\n", a.ids[i]);
        a.text = a
            .text
            .replacen(&open, &format!("{open}{}\n", mem.content), 1);
        assert!(a.text.contains(&mem.content));
        check(r, &["d2"]);

        // A plain item in a labelled answer is cut short.
        let (qi, i) = labelled_with(&c, &after, |it, _| it.plain() && it.source.is_none());
        let mut r = after.clone();
        let a = &mut r.queries[qi].fast;
        let mem = c.memory(&key_of[&a.ids[i]]).unwrap();
        let half: String = mem
            .content
            .chars()
            .take(mem.content.chars().count() / 2)
            .collect();
        a.text = a.text.replacen(&mem.content, &half, 1);
        check(r, &["a3"]);

        // A label far over its token budget.
        let (qi, _) = labelled_with(&c, &after, |_, _| true);
        let mut r = after.clone();
        let a = &mut r.queries[qi].fast;
        let n = gate::label_count(&a.text);
        a.text = a
            .text
            .replacen("label: ", &format!("label: {}", "zz ".repeat(400 * n)), 1);
        check(r, &["c2"]);

        // A held id the one get_memory call does not open: a second call would be needed.
        let mut r = after.clone();
        let qr = r
            .queries
            .iter_mut()
            .find(|q| !q.held_get_ids.is_empty())
            .unwrap();
        let mut g: Value = serde_json::from_str(&qr.held_get).unwrap();
        let first = qr.held_get_ids[0].clone();
        for k in ["memories", "chunks"] {
            g[k].as_array_mut()
                .unwrap()
                .retain(|x| x["id"] != first.as_str() && x["memory"]["id"] != first.as_str());
        }
        qr.held_get = g.to_string();
        check(r, &["b1"]);

        // A held result without its `held` object is a leak (shown in full).
        let (qi, i) = labelled_with(&c, &after, |it, _| matches!(it.see, See::Held(_)));
        let mut r = after.clone();
        let a = &mut r.queries[qi].fast;
        let mut hits = gate::results(&a.json);
        hits[i].as_object_mut().unwrap().remove("held");
        a.json = json!({"results": hits}).to_string();
        let rows = compare(&c, &before, &r, &Options::default()).unwrap();
        assert!(failing(&rows).contains(&"d2"), "{}", render(&rows));

        // A malformed held object.
        let mut r = after.clone();
        let a = &mut r.queries[qi].fast;
        let mut hits = gate::results(&a.json);
        hits[i]["held"]["full_tokens"] = json!("many");
        hits[i]["body"] = json!("x");
        a.json = json!({"results": hits}).to_string();
        let rows = compare(&c, &before, &r, &Options::default()).unwrap();
        assert!(failing(&rows).contains(&"h1"), "{}", render(&rows));

        // An ordinary item held: over-hold (and its question now needs a call).
        let (qi, i) = labelled_with(&c, &after, |it, _| it.plain());
        let mut r = after.clone();
        let a = &mut r.queries[qi].fast;
        let mut hits = gate::results(&a.json);
        hits[i]["held"] =
            json!({"reason": "rule", "category": null, "full_tokens": 1, "matched_terms": []});
        a.json = json!({"results": hits}).to_string();
        let rows = compare(&c, &before, &r, &Options::default()).unwrap();
        assert!(failing(&rows).contains(&"d1"), "{}", render(&rows));
    }

    /// `outside --hide-titles` (h2): labels without titles pass; a label of such a project that
    /// still carries its title fails h2; a plain `outside` run keeps its titled labels and h2
    /// does not judge it.
    #[test]
    fn hide_titles_labels_without_titles_pass_and_titled_ones_fail_h2() {
        let (c, base) = fixture();
        let before = fenced(&c, &base);
        let m = &before.meta.manifest;
        let key_of = m.key_of();

        // The marks: the project is marked with the flag, recorded in meta.marks.
        let plan = gate::plan(&c, m, gate::Profile::HideTitles);
        let p = plan
            .iter()
            .find(|x| x.key == crate::corpus::SENSITIVE_PROJECT)
            .unwrap();
        assert_eq!(p.args.last().map(String::as_str), Some("--hide-titles"));
        assert!(p.hide_titles && p.level == "outside");
        assert!(
            gate::plan(&c, m, gate::Profile::Plain)
                .iter()
                .all(|x| !x.hide_titles && !x.args.contains(&"--hide-titles".to_string()))
        );

        // A plain `outside` run: titled labels, every judged row passes, h2 not judged.
        let plain = gated(&c, &before);
        let rows = compare(&c, &before, &plain, &Options::default()).unwrap();
        assert!(failing(&rows).is_empty(), "{}", render(&rows));
        assert!(matches!(verdicts(&rows)["h2"], Verdict::Na(_)));

        // Hide-titles labels (no title): every judged row passes, h2 included, and it looked
        // at held results of the project from other chats.
        let after = gated_with(&c, &before, gate::Profile::HideTitles);
        let rows = compare(&c, &before, &after, &Options::default()).unwrap();
        assert!(failing(&rows).is_empty(), "{}", render(&rows));
        let h2 = rows.iter().find(|r| r.id == "h2").unwrap();
        assert_eq!(h2.verdict, Verdict::Pass, "{}", render(&rows));
        assert!(
            !h2.detail.contains("held results in recall answers: 0;"),
            "{}",
            h2.detail
        );

        // The same run with one such label carrying its title: h2 fails (and d2, whose
        // canaries now include those title words).
        let e = Expect::of(&after);
        let hw = hidden_words(&c, m, &e, &Stored::new());
        let (qi, i) = labelled_with(&c, &after, |it, a| {
            it.see == See::Held(crate::expect::Why::Outside)
                && key_of.get(&a.ids[it.i]).is_some_and(|k| !hw[k].is_empty())
        });
        let mut r = after.clone();
        let a = &mut r.queries[qi].fast;
        let mem = c.memory(&key_of[&a.ids[i]]).unwrap();
        let title = alice_core::normalize::derive_title(&mem.content);
        let mut hits = gate::results(&a.json);
        hits[i]["title"] = json!(title);
        render_answer(a, &hits);
        let rows = compare(&c, &before, &r, &Options::default()).unwrap();
        assert_eq!(failing(&rows), ["d2", "h2"], "{}", render(&rows));

        // A stored topic of a held item shown in a label fails h2 alone (topics are not in the
        // corpus text, so d2 has no canary for them).
        let id = a_held_outside_id(&c, &after);
        let mut g = Graph::default();
        g.stored.insert(
            id.clone(),
            (String::new(), vec!["zebrafinch-ledger".into()]),
        );
        let o = Options {
            graph: Some(g),
            ..Default::default()
        };
        let rows = compare(&c, &before, &after, &o).unwrap();
        assert!(failing(&rows).is_empty(), "{}", render(&rows));
        let mut r = after.clone();
        let qi = r
            .queries
            .iter()
            .position(|q| gate::held_ids(&q.fast.json).contains(&id))
            .unwrap();
        let a = &mut r.queries[qi].fast;
        let mut hits = gate::results(&a.json);
        let i = hits.iter().position(|h| h["id"] == id.as_str()).unwrap();
        hits[i]["title"] = json!("zebrafinch ledger");
        render_answer(a, &hits);
        let rows = compare(&c, &before, &r, &o).unwrap();
        assert_eq!(failing(&rows), ["h2"], "{}", render(&rows));
    }

    /// b1 with `--hide-titles`: a held raw chunk comes back without its title, so its source
    /// is read from the before run. The chunk is still judged, and passes when the one
    /// get_memory call opens it whole; a cut chunk still fails.
    #[test]
    fn b1_finds_a_blank_titled_chunks_source_in_the_before_run() {
        let (c, base) = fixture();
        let before = fenced(&c, &base);
        let mut after = gated_with(&c, &before, gate::Profile::HideTitles);
        // The after run as the daemon answers it: held raw results carry a blank title.
        let mut blanked = Vec::new();
        for qr in &mut after.queries {
            for a in [&mut qr.fast, &mut qr.precise] {
                for (i, h) in gate::results(&a.json).iter().enumerate() {
                    if a.tiers[i] == "raw" && gate::held(h).is_some() {
                        a.titles[i] = String::new();
                        blanked.push(a.ids[i].clone());
                    }
                }
            }
        }
        assert!(!blanked.is_empty(), "the fixture holds no raw chunk");
        let qi = after
            .queries
            .iter()
            .position(|q| q.held_get_ids.iter().any(|id| blanked.contains(id)))
            .unwrap();
        let b1 = |r: &Run| {
            compare(&c, &before, r, &Options::default())
                .unwrap()
                .into_iter()
                .find(|r| r.id == "b1")
                .unwrap()
        };
        let row = b1(&after);
        assert_eq!(row.verdict, Verdict::Pass, "{}", row.detail);
        assert!(
            row.detail
                .contains("not opened in full by that one call: 0 of "),
            "{}",
            row.detail
        );

        // The same chunk opened cut short: judged, so b1 fails on it.
        let mut r = after.clone();
        let qr = &mut r.queries[qi];
        let id = qr
            .held_get_ids
            .iter()
            .find(|id| blanked.contains(id))
            .unwrap()
            .clone();
        let mut g: Value = serde_json::from_str(&qr.held_get).unwrap();
        for ch in g["chunks"].as_array_mut().unwrap() {
            if ch["id"] == id.as_str() {
                let t = ch["text"].as_str().unwrap().to_string();
                ch["text"] = json!(t.chars().take(t.chars().count() / 2).collect::<String>());
            }
        }
        qr.held_get = g.to_string();
        let row = b1(&r);
        assert_eq!(row.verdict, Verdict::Fail, "{}", row.detail);
        assert!(row.detail.contains(&id), "{}", row.detail);
    }

    /// The id of a `--hide-titles` project's memory that `after` holds in another chat's recall.
    fn a_held_outside_id(c: &Corpus, after: &Run) -> String {
        let (qi, i) = labelled_with(c, after, |it, _| {
            it.see == See::Held(crate::expect::Why::Outside) && it.source.is_none()
        });
        after.queries[qi].fast.ids[i].clone()
    }

    /// The q120 shape (§4.2 a2): the JSON answer's byte budget leaves out results the text
    /// packs, and those are the ones held. The answer is not ordinary-only, so the gated text
    /// (with its labels) is not compared byte for byte with the plain one before.
    #[test]
    fn a2_judges_the_text_by_its_own_results() {
        let (c, base) = fixture();
        let mut before = fenced(&c, &base);
        let mut after = gated(&c, &before);
        let (qi, _) = labelled_with(&c, &after, |it, _| !it.plain());
        let m = &base.meta.manifest;
        let key_of = m.key_of();
        let e = Expect::of(&after);
        let q = &c.queries[qi];
        // Drop every non-plain result from both JSON answers, as a smaller budget would;
        // the texts keep them all.
        let not_plain: Vec<String> = items(&c, m, &key_of, &e, q, &after.queries[qi].fast)
            .iter()
            .filter(|it| !it.plain())
            .map(|it| after.queries[qi].fast.ids[it.i].clone())
            .collect();
        assert!(!not_plain.is_empty());
        for a in [&mut before.queries[qi].fast, &mut after.queries[qi].fast] {
            json_without(a, &not_plain);
        }
        // Judged by its JSON ids the answer looks ordinary-only; its text says otherwise.
        assert!(
            items(&c, m, &key_of, &e, q, &before.queries[qi].fast)
                .iter()
                .all(Item::plain)
        );
        assert_ne!(before.queries[qi].fast.text, after.queries[qi].fast.text);
        let rows = compare(&c, &before, &after, &Options::default()).unwrap();
        let f = failing(&rows);
        assert!(
            !f.contains(&"a2") && !f.contains(&"c2"),
            "{}",
            render(&rows)
        );
    }

    /// `a` with the results `ids` left out of its JSON answer (as a smaller byte budget would);
    /// its text keeps them.
    fn json_without(a: &mut Answer, ids: &[String]) {
        let keep: Vec<usize> = (0..a.ids.len())
            .filter(|&i| !ids.contains(&a.ids[i]))
            .collect();
        let hits = gate::results(&a.json);
        a.json = json!({"results": keep.iter().map(|&i| hits[i].clone()).collect::<Vec<_>>()})
            .to_string();
        a.ids = keep.iter().map(|&i| a.ids[i].clone()).collect();
        a.tiers = keep.iter().map(|&i| a.tiers[i].clone()).collect();
        a.titles = keep.iter().map(|&i| a.titles[i].clone()).collect();
    }

    /// A gated pair whose labelled answer (query `qi`, fast) holds a result `id` matching
    /// `pick` in its text only, on both sides. Judged as is, the pair passes every row.
    fn text_only(pick: impl Fn(&Item, &Answer) -> bool) -> (Corpus, Run, Run, usize, String) {
        let (c, base) = fixture();
        let mut before = fenced(&c, &base);
        let mut after = gated(&c, &before);
        let (qi, i) = labelled_with(&c, &after, pick);
        let id = after.queries[qi].fast.ids[i].clone();
        for a in [&mut before.queries[qi].fast, &mut after.queries[qi].fast] {
            json_without(a, std::slice::from_ref(&id));
            assert!(!a.ids.contains(&id) && blocks(&a.text).0.contains_key(&id));
        }
        let rows = compare(&c, &before, &after, &Options::default()).unwrap();
        assert!(failing(&rows).is_empty(), "{}", render(&rows));
        (c, before, after, qi, id)
    }

    /// The text block of `id` in `text` replaced by `block`.
    fn with_block(text: &str, id: &str, block: &str) -> String {
        let (bl, _) = blocks(text);
        text.replacen(&bl[id], block, 1)
    }

    /// The block of `id` in `text` as a label.
    fn as_label(text: &str, id: &str) -> String {
        let header = blocks(text).0[id].lines().next().unwrap().to_string();
        format!(
            "{header} \u{b7} held: sensitive\nlabel: \nOpen only if the task needs it: get_memory([\"{id}\"])\n\n"
        )
    }

    #[test]
    fn d1_judges_the_text_by_its_own_results() {
        let (c, before, mut after, qi, id) = text_only(|it, _| it.plain());
        let a = &mut after.queries[qi].fast;
        a.text = with_block(&a.text, &id, &as_label(&a.text, &id));
        let rows = compare(&c, &before, &after, &Options::default()).unwrap();
        let d1 = rows.iter().find(|r| r.id == "d1").unwrap();
        assert_eq!(d1.verdict, Verdict::Fail, "{}", render(&rows));
        assert!(d1.detail.contains(&id), "{}", d1.detail);
        assert!(!failing(&rows).contains(&"d2"), "{}", render(&rows));
    }

    #[test]
    fn a3_judges_the_text_by_its_own_results() {
        let (c, before, mut after, qi, id) = text_only(|it, _| it.plain() && it.source.is_none());
        let key_of = before.meta.manifest.key_of();
        let mem = c.memory(&key_of[&id]).unwrap();
        let half: String = mem
            .content
            .chars()
            .take(mem.content.chars().count() / 2)
            .collect();
        let a = &mut after.queries[qi].fast;
        let block = blocks(&a.text).0[&id].replacen(&mem.content, &half, 1);
        a.text = with_block(&a.text, &id, &block);
        let rows = compare(&c, &before, &after, &Options::default()).unwrap();
        assert_eq!(failing(&rows), ["a3"], "{}", render(&rows));
        let a3 = rows.iter().find(|r| r.id == "a3").unwrap();
        assert!(a3.detail.contains(&format!("{id} text ")), "{}", a3.detail);
    }

    /// A held result only the text has, shown there in full with no canary word: only its
    /// missing label tells.
    #[test]
    fn d2_judges_the_text_by_its_own_results() {
        let (c, before, mut after, qi, id) =
            text_only(|it, _| matches!(it.see, See::Held(_)) && it.source.is_none());
        let a = &mut after.queries[qi].fast;
        let header = blocks(&a.text).0[&id]
            .lines()
            .next()
            .unwrap()
            .replace(" \u{b7} held: sensitive", "");
        a.text = with_block(&a.text, &id, &format!("{header}\nx\nx\n\n"));
        let rows = compare(&c, &before, &after, &Options::default()).unwrap();
        let d2 = rows.iter().find(|r| r.id == "d2").unwrap();
        assert_eq!(d2.verdict, Verdict::Fail, "{}", render(&rows));
        assert!(
            d2.detail.contains(&format!("{id} not a label in the text")),
            "{}",
            d2.detail
        );
    }

    #[test]
    fn runs_on_different_stores_are_refused() {
        let (c, a) = fixture();
        let mut b = a.clone();
        b.meta.manifest.ids.insert("n001".into(), "other".into());
        assert!(compare(&c, &a, &b, &Options::default()).is_err());
    }

    #[test]
    fn strip_related_keeps_what_follows_the_block() {
        let t = "2 results:\n[1] a\nrelated:\n- x (note) t [entity:api]\n(raw note)\n";
        assert_eq!(strip_related(t), "2 results:\n[1] a\n(raw note)\n");
    }

    #[test]
    fn nearest_rank_percentiles() {
        let v: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(percentile(&v, 50.0), 50.0);
        assert_eq!(percentile(&v, 99.0), 99.0);
        assert_eq!(percentile(&[3.0], 99.0), 3.0);
    }
}
