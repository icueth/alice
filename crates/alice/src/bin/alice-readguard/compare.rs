//! The before/after comparator: every row of design §4.2, with its threshold as written there.
//! Rows that need a later step (labels from A2, credential references from A3) say so and judge
//! nothing; a few still print the number they will be judged on.

use crate::corpus::{Corpus, GLOBAL, Group};
use crate::runner::{Answer, Manifest, Run, hit_group, is_gold};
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
            anyhow::bail!("{} is not empty: is the store's daemon still running?", wal.display());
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

fn ordinary_answer(corpus: &Corpus, run: &Run, a: &Answer) -> bool {
    let key_of = run.meta.manifest.key_of();
    (0..a.ids.len())
        .all(|i| hit_group(a, i, corpus, &run.meta.manifest, &key_of).is_some_and(Group::ordinary))
}

/// Whether a context or briefing text shows only ordinary memories: it holds no id, opening
/// words or credential value of a sensitive or credential memory.
fn ordinary_text(corpus: &Corpus, m: &Manifest, text: &str) -> bool {
    corpus
        .memories
        .iter()
        .filter(|mem| !mem.group.ordinary())
        .all(|mem| {
            let head: String = mem.content.chars().take(40).collect();
            !m.ids
                .get(&mem.key)
                .is_some_and(|id| text.contains(id.as_str()))
                && !text.contains(&head)
                && !mem.credentials.iter().any(|c| text.contains(&c.value))
        })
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
        for (b, a) in before.queries.iter().zip(&after.queries) {
            for (mode, bb, aa) in [
                ("fast", &b.fast, &a.fast),
                ("precise", &b.precise, &a.precise),
            ] {
                if ordinary_answer(corpus, before, bb) {
                    cmp(
                        format!("{} recall {mode}", b.id),
                        &strip_related(&bb.text),
                        &strip_related(&aa.text),
                    );
                }
            }
            let key_of = m.key_of();
            let get_ordinary = b.get_ids.iter().all(|id| {
                key_of
                    .get(id)
                    .and_then(|k| corpus.memory(k))
                    .is_some_and(|mem| mem.group.ordinary())
            });
            if !b.get_ids.is_empty() && get_ordinary {
                cmp(format!("{} get_memory", b.id), &b.get, &a.get);
            }
        }
        for (b, a) in before.chats.iter().zip(&after.chats) {
            if ordinary_text(corpus, m, &b.context) {
                cmp(format!("{} context", b.chat), &b.context, &a.context);
            }
            if ordinary_text(corpus, m, &b.briefing) {
                cmp(format!("{} briefing", b.chat), &b.briefing, &a.briefing);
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
            what: "tokens per call: ordinary-only answers (labelled answers: n/a until A2)",
            threshold: "delta 0 (labelled: <= +80 per label)",
            verdict: if token_diff.is_empty() {
                Verdict::Pass
            } else {
                Verdict::Fail
            },
            detail: format!(
                "{} of {checked} differ{}; all answers, related included: {}",
                token_diff.len(),
                list(&token_diff),
                token_totals(before, after)
            ),
        });
    }

    rows.push(Row {
        id: "a3",
        what: "ordinary items in answers that also hold labels: all there, text not shorter",
        threshold: "100%",
        verdict: na("n/a until A2"),
        detail: "no labels before A2".into(),
    });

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
        verdict: na("n/a until A2"),
        detail: String::new(),
    });
    rows.push(Row {
        id: "b1",
        what: "extra calls per question; open by id in one call",
        threshold: "ordinary +0, sensitive <= +1, open in 1 call 100%",
        verdict: na("n/a until A2"),
        detail: String::new(),
    });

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

    for (id, what, threshold) in [
        (
            "d1",
            "over-hold: ordinary items that became labels",
            "general <= 1%, hard decoys <= 5%",
        ),
        ("d2", "leak: marked by the person and by project", "0"),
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
            verdict: na("n/a until A2"),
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
        let values: Vec<&String> = corpus
            .memories
            .iter()
            .flat_map(|m| m.decoy_values.iter())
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
        verdict: na("n/a until A2"),
        detail: "a test in the A2 code, not a corpus run".into(),
    });
    Ok(rows)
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
            let mut text = format!("{} results:\n", a.ids.len());
            for t in &a.titles {
                let body = c
                    .memory(t)
                    .map(|x| x.content.clone())
                    .unwrap_or_else(|| t.clone());
                text.push_str(&format!("[{t}] {body}\n"));
            }
            text.push_str("related:\n");
            for r in &a.related {
                text.push_str(&format!("- {} (note) t [{}]\n", r.id, r.via));
            }
            a.text_tokens = alice_core::normalize::estimate_tokens(&text);
            a.text = text;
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
        for id in ["a1", "a2", "a4", "c1", "c2", "e2"] {
            assert_eq!(v[id], Verdict::Pass, "{id}");
        }
        for id in ["a3", "a5", "b1", "d1", "d2", "d3", "d4", "e4"] {
            assert_eq!(v[id], Verdict::Na("n/a until A2".into()), "{id}");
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
                a.related.retain(|r| related_allowed(q, &snap, r, &idp, Some(&g)));
            }
        }
        let qr = &mut before.queries[qi];
        for a in [&mut qr.fast, &mut qr.precise] {
            a.ids.splice(0..3.min(a.ids.len()), [top_x.clone(), top_y.clone(), top_x2.clone()]);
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
