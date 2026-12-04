//! Recall pipeline: candidates -> fusion -> filters and boosts -> raw fallback -> related.

pub mod fusion;
pub mod lexical;
pub mod pack;
pub mod stopwords;

use crate::api::{Hit, MatchVia, RelatedRef, Tier};
use crate::embed::Embedder;
use crate::error::{AliceError, Result};
use crate::model::{Kind, Memory, Origin, Status, limits};
use crate::normalize::{nfc, normalize_topic};
use crate::store::embeddings::{self, VecKey};
use crate::store::projects::GLOBAL_ID;
use crate::store::sources::ChunkRow;
use crate::store::{ReaderPool, memories, sources};
use crate::vector::{KeyFilter, VectorIndex};
use chrono::{DateTime, SecondsFormat, Utc};
use fusion::{BoostInput, Fusion, HalfLives, ItemRef, Weights, boost, rrf};
use rusqlite::Connection;
use std::collections::{HashMap, HashSet};

/// Candidates taken from each list.
const CANDIDATES: usize = 100;
/// Candidates per list when filters will drop many of them.
const FILTERED_CANDIDATES: usize = 400;
/// A word list shorter than this also brings in trigram candidates (spec §4.4 step 1).
const SHORT_LIST: usize = 10;
const SNIPPET_CHARS: usize = 240;
/// Only the start of a longer query is searched and embedded (the e5 window is 512 tokens).
const MAX_QUERY_CHARS: usize = 2_000;
const MAX_RELATED: usize = 5;
/// The knowledge tier's vector-only policy (spec §4.4 step 5), for multilingual-e5-small, on
/// the exact cosine of the stored vectors: a candidate at or above [`DEFAULT_RELEVANCE_SURE`]
/// is relevant; below it, one at or above the rescue floor [`DEFAULT_RELEVANCE_FLOOR`] is
/// relevant only if it is within [`DEFAULT_RELEVANCE_MARGIN`] of the query's best vector match.
/// The rescue floor is the highest unrelated similarity of the real-model gold set (0.786) plus
/// 0.015 of cross-CPU drift, rounded up; sure floor and margin were chosen by leave-one-query-out
/// on Jev's grades of a synthetic corpus (`docs/benchmarks/m2-jev.md`, "Floor policy chosen in
/// Task 13"). The gold set with the real model asserts them:
/// `crates/alice-embed/tests/real_search_quality.rs`.
pub const DEFAULT_RELEVANCE_FLOOR: f32 = 0.805;
pub const DEFAULT_RELEVANCE_SURE: f32 = 0.825;
pub const DEFAULT_RELEVANCE_MARGIN: f32 = 0.015;
/// The raw tier's vector floor (no sure floor, no margin): chunks have not been measured like
/// memories, so they keep the M1 value.
pub const CHUNK_RELEVANCE_FLOOR: f32 = 0.82;

/// Which candidate lists recall uses (evaluation only; agents always get `Hybrid`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Lists {
    #[default]
    Hybrid,
    LexicalOnly,
    VectorOnly,
}

#[derive(Debug, Clone, Default)]
pub struct SearchParams {
    pub query: String,
    /// Restrict to this project id.
    pub project_filter_id: Option<String>,
    /// Restrict to these project ids (a session with bounded reads; `None`: no restriction).
    /// Applied with `project_filter_id`: a row passes both. An empty list passes nothing.
    pub project_scope_ids: Option<Vec<String>>,
    /// Boost this project id.
    pub current_project_id: Option<String>,
    pub topics: Vec<String>,
    pub kinds: Vec<Kind>,
    pub since: Option<String>,
    pub before: Option<String>,
    pub include_raw: bool,
    pub limit: usize,
    /// Knowledge tier: the rescue floor, below the sure floor a vector-only candidate needs it
    /// and the margin.
    pub relevance_floor: f32,
    /// Knowledge tier: at or above this a vector-only candidate is always relevant (`None`:
    /// no sure floor).
    pub relevance_sure: Option<f32>,
    /// Knowledge tier: below the sure floor a vector-only candidate more than this below the
    /// best vector similarity among the candidates that pass the filters is dropped (0 = no
    /// relative cut). A lexical match passes at any similarity.
    pub relevance_margin: f32,
    /// Raw tier: its vector floor, nothing else (`None`: `relevance_floor`, as before).
    pub chunk_floor: Option<f32>,
    pub raw_min_results: usize,
    /// Precise recall's near-floor band (cosine; 0 = off, as in fast mode): candidates found
    /// only by meaning whose similarity misses the floor that applies to them by at most this
    /// much are returned apart, in [`SearchOutput::near`], for the judge to rule on.
    pub near_band: f32,
    /// At most this many near-floor candidates are returned.
    pub near_limit: usize,
    /// Recency half-lives per kind and for raw chunks (`search.half_life`).
    pub half_lives: HalfLives,
    /// How the lists and the priors combine (`search.rrf_k`, `search.boost_exponent`).
    pub fusion: Fusion,
    /// Which candidate lists to use (evaluation only).
    pub lists: Lists,
    /// Which projects memories related through a shared entity may come from (default: all).
    pub related_fence: RelatedFence,
}

/// Whether a row of `project_id` is outside the projects the search is bounded to.
fn outside_scope(p: &SearchParams, project_id: &str) -> bool {
    p.project_scope_ids
        .as_ref()
        .is_some_and(|ids| !ids.iter().any(|id| id == project_id))
}

#[derive(Debug, Clone, Default)]
pub struct SearchOutput {
    pub hits: Vec<Hit>,
    pub related: Vec<RelatedRef>,
    /// The project id of each of `related`.
    pub related_projects: Vec<String>,
    /// `(id, project id)` of the related memories the unfenced list showed and the fence left
    /// out (empty with [`RelatedFence::All`]).
    pub related_dropped: Vec<(String, String)>,
    pub raw_fallback: bool,
    /// Sequence numbers of returned memories (for access counting), in hit order.
    pub memory_seqs: Vec<i64>,
    /// Importance (1 to 5) of each returned memory, parallel to `memory_seqs`: precise mode
    /// hands it to the judge with the memory.
    pub memory_importance: Vec<u8>,
    /// Near-floor candidates (precise mode only, see [`SearchParams::near_band`]), best score
    /// first. They are not results: the judge keeps the ones it grades relevant.
    pub near: Vec<NearCandidate>,
}

/// A candidate that missed its vector floor by less than the near-floor band.
#[derive(Debug, Clone)]
pub struct NearCandidate {
    pub hit: Hit,
    /// Sequence number and importance of a memory (`None` for a raw chunk).
    pub memory: Option<(i64, u8)>,
}

#[derive(Default)]
struct Signals {
    via: HashSet<MatchVia>,
    lexical: bool,
    similarity: f32,
}

type Candidates = (HashMap<ItemRef, f64>, HashMap<ItemRef, Signals>);

/// Where the raw tier's chunk vector list reads the stored vectors it rescores with.
#[derive(Clone, Copy)]
pub enum ChunkReads<'a> {
    /// On the query's own connection, after the lexical lists.
    Inline,
    /// On a connection of this pool, on a thread of its own, while the lexical lists run on
    /// the query's connection: the raw tier then takes as long as the slower of the two
    /// instead of their sum. A query takes one connection of this pool at most, after its
    /// own; it never asks the pool its own connection came from for a second one, so queries
    /// cannot wait for each other in a cycle. Use a pool other than the query's.
    Pool(&'a ReaderPool),
}

/// The raw tier's chunk vector list, maybe still being computed.
enum ChunkVectors<'scope> {
    /// No index or no query vector.
    Nothing,
    /// To be computed on the query's connection.
    Inline,
    Running(std::thread::ScopedJoinHandle<'scope, Vec<(ItemRef, f32)>>),
}

/// The chunk vector list: the sign-bit shortlist, re-ranked in RAM and rescored with the stored
/// vectors (`VectorIndex::search_chunks`). A failure is logged and means no chunk vector
/// candidates: the raw tier keeps its word and code matches.
fn chunk_vector_list(
    index: &VectorIndex,
    conn: &Connection,
    v: &[f32],
    k: usize,
) -> Vec<(ItemRef, f32)> {
    index
        .search_chunks(conn, v, k)
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e, "chunk vector search failed; using word matches only");
            Vec::new()
        })
        .into_iter()
        .filter_map(|(key, sim)| match key {
            VecKey::Chunk(s) => Some((ItemRef::Chunk(s), sim)),
            VecKey::Memory(_) => None,
        })
        .collect()
}

/// What every candidate list needs.
struct Query<'a> {
    conn: &'a Connection,
    index: Option<&'a VectorIndex>,
    vector: Option<Vec<f32>>,
    text: &'a str,
    k: usize,
    /// The k of reciprocal rank fusion.
    rrf_k: f64,
    reads: ChunkReads<'a>,
    lists: Lists,
}

impl Query<'_> {
    /// Start the raw tier's chunk vector list: on a thread of `scope` with a connection of its
    /// own pool, or (inline) when the raw lists are collected.
    fn chunk_vectors<'s>(&'s self, scope: &'s std::thread::Scope<'s, '_>) -> ChunkVectors<'s> {
        let (Some(index), Some(v)) = (self.index, self.vector.as_deref()) else {
            return ChunkVectors::Nothing;
        };
        if self.lists == Lists::LexicalOnly {
            return ChunkVectors::Nothing;
        }
        let ChunkReads::Pool(pool) = self.reads else {
            return ChunkVectors::Inline;
        };
        let k = self.k;
        let job = move || {
            pool.with(|c| Ok(chunk_vector_list(index, c, v, k)))
                .unwrap_or_else(|e| {
                    tracing::warn!(error = %e, "no connection for the chunk vector search; using word matches only");
                    Vec::new()
                })
        };
        match std::thread::Builder::new()
            .name("alice-chunk-vectors".into())
            .spawn_scoped(scope, job)
        {
            Ok(handle) => ChunkVectors::Running(handle),
            Err(e) => {
                tracing::warn!(error = %e, "cannot start a thread for the chunk vector search; running it after the word lists");
                ChunkVectors::Inline
            }
        }
    }

    /// Nearest memories, rescored with their stored f16 vectors. The int8 HNSW similarity can
    /// sit a little low, and the relevance floor compares the exact cosine (as it does for
    /// chunks). A failure is logged and means no vector candidates; a failed rescoring keeps
    /// the index's own similarities.
    fn memory_vector_hits(&self) -> Vec<(VecKey, f32)> {
        let (Some(index), Some(v)) = (self.index, self.vector.as_deref()) else {
            return Vec::new();
        };
        if self.lists == Lists::LexicalOnly {
            return Vec::new();
        }
        let mut hits = index
            .search(v, self.k, KeyFilter::Memories)
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, "vector search failed; using word matches only");
                Vec::new()
            });
        if index.model().is_empty() || hits.is_empty() {
            return hits;
        }
        let keys: Vec<VecKey> = hits.iter().map(|(k, _)| *k).collect();
        match embeddings::get_many(self.conn, index.model(), &keys) {
            Ok(stored) => {
                let exact: HashMap<VecKey, f32> = stored
                    .into_iter()
                    .map(|(k, stored)| (k, crate::embed::cosine(v, &stored)))
                    .collect();
                for (key, sim) in &mut hits {
                    if let Some(e) = exact.get(key) {
                        *sim = *e;
                    }
                }
                // Best first; ties go to the newer memory, as for chunks.
                hits.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.0.cmp(&a.0)));
            }
            Err(e) => {
                tracing::warn!(error = %e, "rescoring memory vectors failed; using the index similarities")
            }
        }
        hits
    }

    fn knowledge(&self) -> Candidates {
        let (c, q, k) = (self.conn, self.text, self.k);
        let mut lists = Vec::new();
        if self.lists != Lists::VectorOnly {
            let words = lexical::memory_words(c, q, k);
            let use_trigram = lexical::should_use_trigram(q) || words.len() < SHORT_LIST;
            lists.push(LexList::new(MatchVia::Words, refs(words, ItemRef::Memory)));
            lists.push(LexList::new(
                MatchVia::Code,
                refs(lexical::memory_code(c, q, k), ItemRef::Memory),
            ));
            if use_trigram {
                lists.push(LexList::trigram(
                    lexical::memory_trigram_hits(c, q, k),
                    ItemRef::Memory,
                ));
            }
            let like = lexical::memory_like(c, q, k);
            if !like.is_empty() {
                lists.push(LexList::new(MatchVia::Words, refs(like, ItemRef::Memory)));
            }
        }
        let vector = self
            .memory_vector_hits()
            .into_iter()
            .filter_map(|(key, sim)| match key {
                VecKey::Memory(s) => Some((ItemRef::Memory(s), sim)),
                VecKey::Chunk(_) => None,
            })
            .collect();
        collect(lists, vector, self.rrf_k)
    }

    /// The raw tier's lists: word, code and trigram lists here, and the chunk vector list
    /// started by [`Self::chunk_vectors`] (joined last, so the two overlap).
    fn raw(&self, chunks: ChunkVectors<'_>) -> Candidates {
        let (c, q, k) = (self.conn, self.text, self.k);
        let mut lists = Vec::new();
        if self.lists != Lists::VectorOnly {
            let words = lexical::chunk_words(c, q, k);
            let use_trigram = lexical::should_use_trigram(q) || words.len() < SHORT_LIST;
            lists.push(LexList::new(MatchVia::Words, refs(words, ItemRef::Chunk)));
            lists.push(LexList::new(
                MatchVia::Code,
                refs(lexical::chunk_code(c, q, k), ItemRef::Chunk),
            ));
            if use_trigram {
                lists.push(LexList::trigram(
                    lexical::chunk_trigram_hits(c, q, k),
                    ItemRef::Chunk,
                ));
            }
        }
        // Sign-bit candidates rescored with the stored vectors: exact cosine similarities.
        let vector = match chunks {
            ChunkVectors::Nothing => Vec::new(),
            ChunkVectors::Inline => match (self.index, self.vector.as_deref()) {
                (Some(index), Some(v)) if self.lists != Lists::LexicalOnly => {
                    chunk_vector_list(index, c, v, k)
                }
                _ => Vec::new(),
            },
            ChunkVectors::Running(handle) => handle.join().unwrap_or_else(|_| {
                tracing::error!("the chunk vector search panicked; using word matches only");
                Vec::new()
            }),
        };
        collect(lists, vector, self.rrf_k)
    }
}

fn refs(seqs: Vec<i64>, f: fn(i64) -> ItemRef) -> Vec<ItemRef> {
    seqs.into_iter().map(f).collect()
}

/// One lexical candidate list: how it found its items, in rank order, and the items that
/// matched only in part. A partial match is ranked with the rest but is no evidence of a
/// lexical match (neither `matched` nor the relevance rule counts it).
struct LexList {
    via: MatchVia,
    items: Vec<ItemRef>,
    weak: HashSet<ItemRef>,
}

impl LexList {
    fn new(via: MatchVia, items: Vec<ItemRef>) -> Self {
        Self {
            via,
            items,
            weak: HashSet::new(),
        }
    }

    fn trigram(hits: lexical::TrigramHits, f: fn(i64) -> ItemRef) -> Self {
        Self {
            via: MatchVia::Words,
            items: refs(hits.ids, f),
            weak: hits.weak.into_iter().map(f).collect(),
        }
    }
}

/// Fuse the lexical lists and the vector list, remembering how each item was found.
fn collect(lists: Vec<LexList>, vector: Vec<(ItemRef, f32)>, rrf_k: f64) -> Candidates {
    let mut signals: HashMap<ItemRef, Signals> = HashMap::new();
    let mut ranked: Vec<Vec<ItemRef>> = Vec::with_capacity(lists.len() + 1);
    for list in lists {
        for item in list.items.iter().filter(|i| !list.weak.contains(i)) {
            let s = signals.entry(*item).or_default();
            s.via.insert(list.via);
            s.lexical = true;
        }
        ranked.push(list.items);
    }
    for (item, sim) in &vector {
        let s = signals.entry(*item).or_insert_with(|| Signals {
            similarity: f32::NEG_INFINITY,
            ..Default::default()
        });
        s.via.insert(MatchVia::Vector);
        s.similarity = s.similarity.max(*sim);
    }
    ranked.push(vector.into_iter().map(|(i, _)| i).collect());
    (rrf(&ranked, rrf_k), signals)
}

fn ordered_via(s: &Signals) -> Vec<MatchVia> {
    [MatchVia::Vector, MatchVia::Words, MatchVia::Code]
        .into_iter()
        .filter(|v| s.via.contains(v))
        .collect()
}

fn age_days(created_at: &str, now: DateTime<Utc>) -> f64 {
    DateTime::parse_from_rfc3339(created_at)
        .map(|t| (now - t.with_timezone(&Utc)).num_milliseconds() as f64 / 86_400_000.0)
        .unwrap_or(0.0)
}

/// A `since`/`before` bound comparable with stored timestamps as text: RFC 3339 input becomes
/// UTC with milliseconds; a date (YYYY-MM-DD) or anything else is compared as given.
fn time_bound(s: &Option<String>) -> Option<String> {
    let s = s.as_deref()?.trim();
    if s.is_empty() {
        return None;
    }
    Some(match DateTime::parse_from_rfc3339(s) {
        Ok(t) => t
            .with_timezone(&Utc)
            .to_rfc3339_opts(SecondsFormat::Millis, true),
        Err(_) => s.to_string(),
    })
}

struct Window {
    since: Option<String>,
    before: Option<String>,
}

impl Window {
    fn contains(&self, created_at: &str) -> bool {
        self.since.as_deref().is_none_or(|s| created_at >= s)
            && self.before.as_deref().is_none_or(|b| created_at < b)
    }
}

enum Row {
    Memory { seq: i64, memory: Memory },
    Chunk { chunk: ChunkRow, project: String },
}

struct Scored {
    row: Row,
    score: f64,
    relevant: bool,
    /// Not relevant, but within the near-floor band of the floor that applies to it.
    near: bool,
    matched: Vec<MatchVia>,
    /// Found by a word, code or trigram list.
    lexical: bool,
    /// Cosine similarity of the vector match (negative infinity: none).
    similarity: f32,
}

impl Scored {
    fn is_knowledge(&self) -> bool {
        matches!(self.row, Row::Memory { .. })
    }

    /// Ties go to knowledge, then to the newer item.
    fn tie_key(&self) -> (bool, i64) {
        match &self.row {
            Row::Memory { seq, .. } => (true, *seq),
            Row::Chunk { chunk, .. } => (false, chunk.seq),
        }
    }

    fn into_hit(self, terms: &[String]) -> Hit {
        match self.row {
            Row::Memory { memory: m, .. } => Hit {
                held: None,
                snippet: pack::make_snippet(&m.body, terms, SNIPPET_CHARS),
                status: (m.status != Status::Active && m.status != Status::Pending)
                    .then_some(m.status),
                origin: (m.origin == Origin::Distill).then(|| m.origin.as_str().to_string()),
                id: m.id,
                tier: Tier::Knowledge,
                kind: Some(m.kind),
                project: m.project,
                title: m.title,
                body: Some(m.body),
                created_at: m.created_at,
                score: self.score,
                relevance: None,
                matched: self.matched,
                source: None,
                author: None,
                cloud_ok: None,
            },
            Row::Chunk { chunk: c, project } => {
                let created_at = c.authored_at.unwrap_or(c.created_at);
                Hit {
                    held: None,
                    snippet: pack::make_snippet(&c.text, terms, SNIPPET_CHARS),
                    id: c.id,
                    tier: Tier::Raw,
                    kind: None,
                    project,
                    title: format!("raw · {}", c.source_id),
                    body: Some(c.text),
                    created_at,
                    score: self.score,
                    relevance: None,
                    matched: self.matched,
                    status: None,
                    source: None,
                    author: None,
                    cloud_ok: None,
                    origin: None,
                }
            }
        }
    }
}

/// The text a query searches and embeds: NFC, trimmed, at most the first 2,000 characters.
/// Fails for an empty query.
pub fn query_text(query: &str) -> Result<String> {
    let mut normalized = nfc(query.trim());
    if normalized.is_empty() {
        return Err(AliceError::invalid(
            "query is empty; pass keywords or a question",
        ));
    }
    if let Some((cut, _)) = normalized.char_indices().nth(MAX_QUERY_CHARS) {
        normalized.truncate(cut);
    }
    Ok(normalized)
}

/// [`query_text`] for a recall: a query with no letter or digit (`?`, `...`) is as empty as a
/// blank one, so nothing is searched for it.
pub fn recall_query_text(query: &str) -> Result<String> {
    let text = query_text(query)?;
    if !text.chars().any(char::is_alphanumeric) {
        return Err(AliceError::invalid(
            "query is empty; pass keywords or a question",
        ));
    }
    Ok(text)
}

/// The query vector for `text` (from [`query_text`]), or `None` when there is no index (it is
/// being rebuilt) or the embedder fails: the search then uses the word and code lists only.
pub fn embed_query(
    index: Option<&VectorIndex>,
    embedder: &dyn Embedder,
    text: &str,
) -> Option<Vec<f32>> {
    embed_query_or_why(index, embedder, text).ok()
}

/// Said when the vector index is being rebuilt and a search uses word matches only.
pub const INDEX_REBUILDING: &str =
    "this search used word matches only: the vector index is being rebuilt";

/// [`embed_query`], with why there is no vector: a sentence for the person, saying that the
/// search used word matches only (the embedder's own text when it says so, as the reload of an
/// unloaded model does; never a provider's error details).
pub fn embed_query_or_why(
    index: Option<&VectorIndex>,
    embedder: &dyn Embedder,
    text: &str,
) -> std::result::Result<Vec<f32>, String> {
    if index.is_none() {
        return Err(INDEX_REBUILDING.into());
    }
    embedder.embed_query(text).map_err(|e| {
        if embed_failure_level(&e) == tracing::Level::DEBUG {
            tracing::debug!(error = %e, "query embedding skipped; using word matches only");
        } else {
            tracing::warn!(error = %e, "query embedding failed; using word matches only");
        }
        match &e {
            AliceError::Other(m) if m.starts_with(crate::embed::MODEL_LOADING) => {
                crate::embed::MODEL_LOADING.to_string()
            }
            AliceError::Unavailable(_) => {
                "this search used word matches only: the embedding provider is unavailable".into()
            }
            _ => "this search used word matches only: the query could not be embedded".into(),
        }
    })
}

/// How a query embedding failure is logged: a model reloading after an idle period is
/// expected (debug; a reload that fails is logged where it fails), anything else warns.
fn embed_failure_level(e: &AliceError) -> tracing::Level {
    match e {
        AliceError::Other(m) if m.starts_with(crate::embed::MODEL_LOADING) => tracing::Level::DEBUG,
        // A provider that did not answer a moment ago is not asked again for a while; each
        // search that skips it is not a new event.
        AliceError::Unavailable(m) if m.contains("a moment ago") => tracing::Level::DEBUG,
        _ => tracing::Level::WARN,
    }
}

/// Run the recall pipeline. Fails only for an empty query or a database error; a missing
/// index (`None` while it is rebuilt) or a failing embedder leaves the word and code lists.
pub fn run(
    conn: &Connection,
    index: Option<&VectorIndex>,
    embedder: &dyn Embedder,
    weights: &Weights,
    p: &SearchParams,
    now: DateTime<Utc>,
) -> Result<SearchOutput> {
    let vector = embed_query(index, embedder, &query_text(&p.query)?);
    run_with_vector(conn, index, vector, weights, p, now)
}

/// [`run`] with the query already embedded ([`embed_query`]). The daemon embeds before it takes
/// a pooled connection, so a recall waiting for the model holds no connection.
pub fn run_with_vector(
    conn: &Connection,
    index: Option<&VectorIndex>,
    vector: Option<Vec<f32>>,
    weights: &Weights,
    p: &SearchParams,
    now: DateTime<Utc>,
) -> Result<SearchOutput> {
    run_with_chunk_reads(conn, index, vector, ChunkReads::Inline, weights, p, now)
}

/// [`run_with_vector`] with the raw tier's chunk vector list reading where `reads` says: with
/// [`ChunkReads::Pool`] it runs on a thread of its own, started as soon as the raw tier is
/// known to be needed (at once for `include_raw`, after the knowledge tier for the raw
/// fallback), while this connection runs the lexical lists.
pub fn run_with_chunk_reads(
    conn: &Connection,
    index: Option<&VectorIndex>,
    vector: Option<Vec<f32>>,
    reads: ChunkReads<'_>,
    weights: &Weights,
    p: &SearchParams,
    now: DateTime<Utc>,
) -> Result<SearchOutput> {
    let normalized = query_text(&p.query)?;
    let limit = p.limit.clamp(1, limits::MAX_RECALL_LIMIT);
    let topics: Vec<String> = p.topics.iter().filter_map(|t| normalize_topic(t)).collect();
    let window = Window {
        since: time_bound(&p.since),
        before: time_bound(&p.before),
    };
    let filtered = p.project_filter_id.is_some()
        || p.project_scope_ids.is_some()
        || !p.kinds.is_empty()
        || !topics.is_empty()
        || window.since.is_some()
        || window.before.is_some();
    let vector = index.and(vector);
    let query = Query {
        conn,
        index,
        vector,
        text: &normalized,
        k: if filtered {
            FILTERED_CANDIDATES
        } else {
            CANDIDATES
        },
        rrf_k: p.fusion.rrf_k,
        reads,
        lists: p.lists,
    };
    let filters = Filters {
        p,
        topics: &topics,
        window: &window,
        now,
        weights,
    };

    // Raw chunks have no kind or topics, so those filters leave the knowledge tier only.
    let raw_allowed = p.kinds.is_empty() && topics.is_empty();
    let (mut ranked, near, raw_fallback) = std::thread::scope(|scope| -> Result<_> {
        let with_raw = p.include_raw && raw_allowed;
        // Started first, so it also overlaps the knowledge tier.
        let chunks = if with_raw {
            query.chunk_vectors(scope)
        } else {
            ChunkVectors::Nothing
        };
        let (mut scores, mut signals) = query.knowledge();
        if with_raw {
            // Both tiers ranked together; the raw tier weight (0.6) keeps knowledge ahead on ties.
            let (s, sig) = query.raw(chunks);
            scores.extend(s);
            signals.extend(sig);
        }
        // Only relevant results are returned: a lexical match or vector similarity >=
        // relevance_floor. The lexical lists search content terms only (English stopwords are
        // left out whenever the query has other words), so a lexical match is a content-term
        // match.
        let mut near: Vec<Scored> = Vec::new();
        let mut ranked: Vec<Scored> = Vec::new();
        for s in filters.score(conn, &scores, &signals)? {
            if s.relevant {
                ranked.push(s);
            } else if s.near {
                near.push(s);
            }
        }
        let mut raw_fallback = false;
        let knowledge_relevant = ranked.iter().filter(|s| s.is_knowledge()).count();
        if !p.include_raw && raw_allowed && knowledge_relevant < p.raw_min_results {
            let (s, sig) = query.raw(query.chunk_vectors(scope));
            let mut extra: Vec<Scored> = Vec::new();
            for s in filters.score(conn, &s, &sig)? {
                if s.relevant {
                    extra.push(s);
                } else if s.near {
                    near.push(s);
                }
            }
            raw_fallback = !extra.is_empty();
            // Spec §4.4 step 5: appended after the knowledge results.
            ranked.extend(extra);
        }
        near.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| b.tie_key().cmp(&a.tie_key()))
        });
        near.truncate(p.near_limit);
        Ok((ranked, near, raw_fallback))
    })?;
    ranked.truncate(limit);

    let mut terms = lexical::content_terms(&normalized);
    terms.extend(lexical::variant_terms(&normalized));
    let mut memory_seqs = Vec::new();
    let mut memory_importance = Vec::new();
    let mut memory_ids = Vec::new();
    let hits: Vec<Hit> = ranked
        .into_iter()
        .map(|s| {
            if let Row::Memory { seq, memory } = &s.row {
                memory_seqs.push(*seq);
                memory_importance.push(memory.importance);
                memory_ids.push(memory.id.clone());
            }
            s.into_hit(&terms)
        })
        .collect();
    let near: Vec<NearCandidate> = near
        .into_iter()
        .map(|s| {
            let memory = match &s.row {
                Row::Memory { seq, memory } => Some((*seq, memory.importance)),
                Row::Chunk { .. } => None,
            };
            NearCandidate {
                hit: s.into_hit(&terms),
                memory,
            }
        })
        .collect();
    let related = related_for(conn, &memory_ids, &p.related_fence)?;
    Ok(SearchOutput {
        hits,
        related: related.refs,
        related_projects: related.projects,
        related_dropped: related.dropped,
        raw_fallback,
        memory_seqs,
        memory_importance,
        near,
    })
}

struct Filters<'a> {
    p: &'a SearchParams,
    topics: &'a [String],
    window: &'a Window,
    now: DateTime<Utc>,
    weights: &'a Weights,
}

impl Filters<'_> {
    /// Fetch the rows, drop trashed, unjudged distilled and filtered-out items, apply boosts;
    /// best first.
    fn score(
        &self,
        conn: &Connection,
        scores: &HashMap<ItemRef, f64>,
        signals: &HashMap<ItemRef, Signals>,
    ) -> Result<Vec<Scored>> {
        let p = self.p;
        let mut mem_seqs: Vec<i64> = Vec::new();
        let mut chunk_seqs: Vec<i64> = Vec::new();
        for item in scores.keys() {
            match item {
                ItemRef::Memory(s) => mem_seqs.push(*s),
                ItemRef::Chunk(s) => chunk_seqs.push(*s),
            }
        }
        if mem_seqs.is_empty() && chunk_seqs.is_empty() {
            return Ok(Vec::new());
        }
        let slug_by_id = project_slugs(conn)?;
        let id_by_slug: HashMap<&str, &str> = slug_by_id
            .iter()
            .map(|(id, slug)| (slug.as_str(), id.as_str()))
            .collect();
        let empty = Signals::default();
        let mut out: Vec<Scored> = Vec::new();
        let mut push = |item: ItemRef, row: Row, input: BoostInput| {
            let s = signals.get(&item).unwrap_or(&empty);
            let score = self
                .p
                .fusion
                .combine(scores[&item], boost(self.weights, &input));
            out.push(Scored {
                row,
                score,
                relevant: false,
                near: false,
                matched: ordered_via(s),
                lexical: s.lexical,
                similarity: s.similarity,
            });
        };
        let found = memories::get_by_seqs(conn, &mem_seqs)?;
        let unjudged = unjudged_distilled(conn, &found)?;
        for (seq, m) in found {
            if m.status == Status::Trashed || unjudged.contains(&seq) {
                continue;
            }
            let project_id = id_by_slug.get(m.project.as_str()).copied().unwrap_or("");
            if p.project_filter_id
                .as_deref()
                .is_some_and(|f| f != project_id)
                || outside_scope(p, project_id)
                || (!p.kinds.is_empty() && !p.kinds.contains(&m.kind))
                || (!self.topics.is_empty() && !self.topics.iter().any(|t| m.topics.contains(t)))
                || !self.window.contains(&m.created_at)
            {
                continue;
            }
            let input = BoostInput {
                raw: false,
                same_project: p.current_project_id.as_deref() == Some(project_id),
                is_global: project_id == GLOBAL_ID,
                age_days: age_days(&m.created_at, self.now),
                half_life_days: p.half_lives.days(m.kind),
                importance: m.importance,
                access_count: m.access_count,
                status: m.status,
            };
            push(ItemRef::Memory(seq), Row::Memory { seq, memory: m }, input);
        }
        for c in sources::get_chunks_by_seqs(conn, &chunk_seqs)? {
            let when = c.authored_at.as_deref().unwrap_or(&c.created_at);
            if p.project_filter_id
                .as_deref()
                .is_some_and(|f| f != c.project_id)
                || outside_scope(p, &c.project_id)
                || !self.window.contains(when)
            {
                continue;
            }
            let input = BoostInput {
                raw: true,
                same_project: p.current_project_id.as_deref() == Some(c.project_id.as_str()),
                is_global: c.project_id == GLOBAL_ID,
                age_days: age_days(when, self.now),
                half_life_days: p.half_lives.raw_days(),
                importance: 3,
                access_count: 0,
                status: Status::Active,
            };
            let project = slug_by_id.get(&c.project_id).cloned().unwrap_or_default();
            push(
                ItemRef::Chunk(c.seq),
                Row::Chunk { chunk: c, project },
                input,
            );
        }
        // Relevant: a lexical match; for a memory a vector match at the sure floor, or at the
        // rescue floor and within the margin of the best vector match among what passed the
        // filters; for a chunk a vector match at the chunk floor.
        let best_memory = out
            .iter()
            .filter(|s| s.is_knowledge())
            .map(|s| s.similarity)
            .fold(f32::NEG_INFINITY, f32::max);
        for s in &mut out {
            // The similarity a vector-only candidate needs: a memory passes at the sure floor,
            // or at the rescue floor and within the margin of the best one, i.e. at the lower
            // of the sure floor and the higher of the rescue floor and `best - margin`.
            let needed = if s.is_knowledge() {
                let rescue = if p.relevance_margin <= 0.0 {
                    p.relevance_floor
                } else {
                    p.relevance_floor.max(best_memory - p.relevance_margin)
                };
                p.relevance_sure.map_or(rescue, |sure| sure.min(rescue))
            } else {
                p.chunk_floor.unwrap_or(p.relevance_floor)
            };
            s.relevant = s.lexical || s.similarity >= needed;
            // Only precise recall asks for the band; a similarity of negative infinity (no
            // vector match) is never near.
            s.near = p.near_band > 0.0
                && !s.relevant
                && s.similarity.is_finite()
                && s.similarity >= needed - p.near_band;
        }
        out.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| b.tie_key().cmp(&a.tie_key()))
        });
        Ok(out)
    }
}

/// The seqs among `found` of distilled memories whose judge stage is not over: a recall skips
/// them until it is, so a near-copy of an explicit memory never shows twice while the judge
/// works or is unreachable (SP2 spec §6.6). Read only when one of them is distilled, one query
/// per batch of seqs (as `memories::get_by_seqs` reads them).
fn unjudged_distilled(conn: &Connection, found: &[(i64, Memory)]) -> Result<HashSet<i64>> {
    let distilled: Vec<i64> = found
        .iter()
        .filter(|(_, m)| m.origin == Origin::Distill)
        .map(|(s, _)| *s)
        .collect();
    let mut out = HashSet::new();
    for batch in distilled.chunks(memories::IN_BATCH) {
        let sql = format!(
            "SELECT seq FROM memories WHERE NOT {} AND seq IN ({})",
            memories::judged_sql(""),
            vec!["?"; batch.len()].join(",")
        );
        let mut stmt = conn.prepare(&sql)?;
        for seq in stmt.query_map(rusqlite::params_from_iter(batch), |r| r.get(0))? {
            out.insert(seq?);
        }
    }
    Ok(out)
}

fn project_slugs(conn: &Connection) -> Result<HashMap<String, String>> {
    let mut stmt = conn.prepare_cached("SELECT id, slug FROM projects")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// `(id, kind, title, via, origin, project id, source)` of a related memory; `source` is the
/// index (in the results) of the result it was found from.
type RelatedRow = (String, String, String, String, String, String, usize);

fn related_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RelatedRow> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        0,
    ))
}

/// Which projects a memory related through a shared entity may come from (read guard A1,
/// design §2.9). Memories related through a link (supersedes, contradicts, ...) are never
/// fenced: a link is a relation someone made on purpose.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum RelatedFence {
    /// Every project, as before the fence (`gate.related = "all"`).
    #[default]
    All,
    /// Only these project ids; with `source_project`, also the project of the result the
    /// memory is related to (a recall asked from `global`).
    Projects {
        ids: Vec<String>,
        source_project: bool,
    },
}

impl RelatedFence {
    /// The fence for a recall: `explicit` is the project the caller named (`project` param),
    /// `current` the project the recall resolved to (the one it boosts; `None` for a project
    /// that is not stored). Allowed: the named project only; else the current one and
    /// `global`, and when the current one is `global`, the result's own project too.
    pub fn for_recall(explicit: Option<&str>, current: Option<&str>) -> Self {
        if let Some(p) = explicit {
            return Self::Projects {
                ids: vec![p.to_string()],
                source_project: false,
            };
        }
        let mut ids = vec![GLOBAL_ID.to_string()];
        let in_global = match current {
            Some(c) if c != GLOBAL_ID => {
                ids.push(c.to_string());
                false
            }
            Some(_) => true,
            // A project never written to has no memories of its own: only `global` is near.
            None => false,
        };
        Self::Projects {
            ids,
            source_project: in_global,
        }
    }
}

/// What [`related_for`] found.
#[derive(Debug, Clone, Default)]
pub struct Related {
    /// Shown, in order (at most five).
    pub refs: Vec<RelatedRef>,
    /// The project id of each of `refs`.
    pub projects: Vec<String>,
    /// `(id, project id)` of the memories the unfenced list showed and the fence left out.
    pub dropped: Vec<(String, String)>,
}

/// Up to five memories one hop from the top three results, through links or shared entities.
/// Results themselves, trashed memories and distilled ones the judge has not finished (SP2 spec
/// §6.6) are left out.
///
/// With a fence (read guard A1, design §2.9), memories related through a shared entity come
/// only from the projects it allows. The list is the unfenced one (the list of before the
/// fence, [`RelatedFence::All`]) with its entity rows of other projects taken out, in its order;
/// the places they leave are filled from the fenced search, whose filter is in the query
/// before its row limit. So every link and every allowed memory the unfenced list showed is
/// still shown, and the rows taken out are [`Related::dropped`].
pub fn related_for(conn: &Connection, ids: &[String], fence: &RelatedFence) -> Result<Related> {
    let unfenced = related_rows(conn, ids, &RelatedFence::All, true)?;
    let mut out = Related::default();
    let shown = match fence {
        RelatedFence::All => unfenced,
        RelatedFence::Projects {
            ids: allowed,
            source_project,
        } => {
            // From `global`, an entity row of another project is related to a result of its
            // own project when it shares an entity with one, whichever result it was first
            // found from (T-4 a4: a row found through the first result and also related to
            // the second, of its own project).
            let mut own: HashSet<String> = HashSet::new();
            if *source_project {
                for r in &unfenced {
                    if r.3.starts_with("entity:")
                        && !allowed.contains(&r.5)
                        && shares_entity_with_own_result(conn, ids, &r.0, &r.5)?
                    {
                        own.insert(r.0.clone());
                    }
                }
            }
            let ok = |r: &RelatedRow| {
                !r.3.starts_with("entity:") || allowed.contains(&r.5) || own.contains(&r.0)
            };
            let (mut kept, dropped): (Vec<RelatedRow>, Vec<RelatedRow>) =
                unfenced.into_iter().partition(ok);
            if kept.len() < MAX_RELATED {
                let mut have: HashSet<String> = kept.iter().map(|r| r.0.clone()).collect();
                for r in related_rows(conn, ids, fence, false)? {
                    if kept.len() >= MAX_RELATED {
                        break;
                    }
                    if have.insert(r.0.clone()) {
                        kept.push(r);
                    }
                }
            }
            let shown: HashSet<&str> = kept.iter().map(|r| r.0.as_str()).collect();
            out.dropped = dropped
                .into_iter()
                .filter(|r| !shown.contains(r.0.as_str()))
                .map(|r| (r.0, r.5))
                .collect();
            kept
        }
    };
    for (rid, kind, title, via, origin, project, _) in shown {
        out.refs.push(RelatedRef {
            held: None,
            id: rid,
            kind: Kind::parse(&kind).unwrap_or(Kind::Note),
            title,
            via,
            origin: (origin == Origin::Distill.as_str()).then_some(origin),
            project: None,
        });
        out.projects.push(project);
    }
    Ok(out)
}

/// Whether memory `id` (of `project`) shares an entity with one of the top three of `ids` that
/// is of the same project.
fn shares_entity_with_own_result(
    conn: &Connection,
    ids: &[String],
    id: &str,
    project: &str,
) -> Result<bool> {
    let top: Vec<&str> = ids.iter().take(3).map(String::as_str).collect();
    let pick = |i: usize| top.get(i).copied().unwrap_or("");
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM mentions b JOIN mentions a ON a.entity_id = b.entity_id
           JOIN memories s ON s.id = a.memory_id
         WHERE b.memory_id = ?1 AND s.project_id = ?2 AND a.memory_id IN (?3, ?4, ?5))",
        rusqlite::params![id, project, pick(0), pick(1), pick(2)],
        |r| r.get(0),
    )?)
}

/// The related rows from the top three of `ids`, links then entities for each, without the
/// results themselves or a memory twice. `cap`: at most five, as the list of before the fence
/// (the fence's filling search takes what it needs from all of them).
fn related_rows(
    conn: &Connection,
    ids: &[String],
    fence: &RelatedFence,
    cap: bool,
) -> Result<Vec<RelatedRow>> {
    let exclude: HashSet<&String> = ids.iter().collect();
    let mut out: Vec<RelatedRow> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut add = |out: &mut Vec<RelatedRow>, mut row: RelatedRow, source: usize| {
        row.6 = source;
        if !exclude.contains(&row.0) && seen.insert(row.0.clone()) {
            out.push(row);
        }
    };
    let judged = memories::judged_sql("m.");
    // `?2`, `?3`, ...: the allowed project ids; the source result's own project when asked.
    let (fence_sql, fence_ids): (String, &[String]) = match fence {
        RelatedFence::All => (String::new(), &[]),
        RelatedFence::Projects {
            ids: allowed,
            source_project,
        } => {
            let mut alts: Vec<String> = Vec::new();
            if !allowed.is_empty() {
                let marks: Vec<String> =
                    (0..allowed.len()).map(|i| format!("?{}", i + 2)).collect();
                alts.push(format!("m.project_id IN ({})", marks.join(",")));
            }
            if *source_project {
                alts.push(
                    "m.project_id = (SELECT s.project_id FROM memories s WHERE s.id = ?1)".into(),
                );
            }
            if alts.is_empty() {
                alts.push("0".into());
            }
            (format!(" AND ({})", alts.join(" OR ")), allowed.as_slice())
        }
    };
    for (source, id) in ids.iter().take(3).enumerate() {
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT m.id, m.kind, m.title, l.type, m.origin, m.project_id FROM links l
             JOIN memories m ON m.id = CASE WHEN l.from_id = ?1 THEN l.to_id ELSE l.from_id END
             WHERE (l.from_id = ?1 OR l.to_id = ?1) AND m.status <> 'trashed' AND {judged}
             ORDER BY l.created_at DESC LIMIT 5"
        ))?;
        for r in stmt.query_map([id], related_row)? {
            add(&mut out, r?, source);
        }
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT m.id, m.kind, m.title, 'entity:' || e.name, m.origin, m.project_id FROM mentions a
             JOIN mentions b ON a.entity_id = b.entity_id AND b.memory_id <> a.memory_id
             JOIN memories m ON m.id = b.memory_id JOIN entities e ON e.id = a.entity_id
             WHERE a.memory_id = ?1 AND m.status <> 'trashed' AND {judged}{fence_sql}
             ORDER BY m.importance DESC, m.updated_at DESC LIMIT 5"
        ))?;
        let mut params: Vec<&dyn rusqlite::ToSql> = vec![id];
        for p in fence_ids {
            params.push(p);
        }
        for r in stmt.query_map(params.as_slice(), related_row)? {
            add(&mut out, r?, source);
        }
    }
    if cap {
        out.truncate(MAX_RELATED);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{MatchVia, Tier};
    use crate::embed::{Embedder, FakeEmbedder, memory_embed_text};
    use crate::model::{Kind, Status};
    use crate::project::ProjectRef;
    use crate::store::embeddings::VecKey;
    use crate::store::{memories, open_writer, projects, sources};
    use crate::vector::VectorIndex;

    /// A query with no letter or digit (`?`, `...`) is empty like the blank one.
    #[test]
    fn a_query_without_letters_or_digits_is_empty() {
        for q in ["", "  ", "?", "...", " ?! ", "—", "😀"] {
            let e = recall_query_text(q).unwrap_err().to_string();
            assert!(e.contains("query is empty"), "{q:?}: {e}");
        }
        for q in ["a", "7", "ก", "?x", "C++"] {
            assert!(recall_query_text(q).is_ok(), "{q:?}");
        }
    }

    /// Review M8: a query that uses word matches because the model is reloading after an idle
    /// period is expected (debug); any other embedding failure is a warning.
    #[test]
    fn a_reloading_model_is_logged_at_debug_and_other_failures_warn() {
        use crate::embed::MODEL_LOADING;
        use tracing::Level;
        let loading = AliceError::Other(MODEL_LOADING.into());
        assert_eq!(embed_failure_level(&loading), Level::DEBUG);
        let failed_reload = AliceError::Other(format!(
            "{MODEL_LOADING} (reloading the embedding model failed: no such file)"
        ));
        assert_eq!(embed_failure_level(&failed_reload), Level::DEBUG);
        let broken = AliceError::Other("the embedding model failed: bad input".into());
        assert_eq!(embed_failure_level(&broken), Level::WARN);
    }

    /// Final review C-I2: why a query has no vector is a sentence for the person, never the
    /// provider's error details.
    #[test]
    fn a_query_without_a_vector_says_why() {
        use crate::embed::{MODEL_LOADING, UnavailableEmbedder};
        let e = FakeEmbedder::new(8);
        assert_eq!(
            embed_query_or_why(None, &e, "x").unwrap_err(),
            INDEX_REBUILDING
        );
        let idx = VectorIndex::new(8).unwrap();
        assert!(embed_query_or_why(Some(&idx), &e, "x").is_ok());
        let down = UnavailableEmbedder::new("m", 8, true, "https://secret.example/v1 refused");
        let why = embed_query_or_why(Some(&idx), &down, "x").unwrap_err();
        assert!(
            why.contains("word matches only") && !why.contains("secret.example"),
            "{why}"
        );
        assert!(MODEL_LOADING.contains("word matches only"));
    }

    struct Fx {
        _d: tempfile::TempDir,
        c: rusqlite::Connection,
        idx: VectorIndex,
        e: FakeEmbedder,
        app: projects::ResolvedProject,
        other: projects::ResolvedProject,
    }

    fn fx() -> Fx {
        let d = tempfile::tempdir().unwrap();
        let c = open_writer(&d.path().join("a.db")).unwrap();
        let mk = |k: &str, s: &str| ProjectRef {
            key: k.into(),
            slug: s.into(),
            name: s.into(),
            root: None,
            remote: None,
        };
        let app = projects::upsert_project(&c, &mk("k/app", "app")).unwrap();
        let other = projects::upsert_project(&c, &mk("k/other", "other")).unwrap();
        Fx {
            _d: d,
            c,
            idx: VectorIndex::new(384).unwrap(),
            e: FakeEmbedder::new(384),
            app,
            other,
        }
    }

    impl Fx {
        fn add_input(
            &self,
            p: &projects::ResolvedProject,
            input: memories::NewMemoryInput,
        ) -> (String, i64) {
            let m = memories::prepare(input, p, "h".into()).unwrap();
            let memories::InsertOutcome::New { id, seq } = memories::insert(&self.c, &m).unwrap()
            else {
                panic!()
            };
            let v = self
                .e
                .embed_passages(&[memory_embed_text(&m.title, &m.body)])
                .unwrap()
                .remove(0);
            self.idx.upsert(VecKey::Memory(seq), &v).unwrap();
            (id, seq)
        }

        fn add(&self, p: &projects::ResolvedProject, kind: Kind, content: &str) -> (String, i64) {
            self.add_input(
                p,
                memories::NewMemoryInput {
                    content: content.into(),
                    kind: Some(kind),
                    ..Default::default()
                },
            )
        }

        fn chunk(&self, p: &projects::ResolvedProject, uri: &str, text: &str) {
            let out = sources::ingest(
                &self.c,
                p,
                &sources::SourceInput {
                    uri: uri.into(),
                    ..Default::default()
                },
                &[sources::ChunkInput {
                    ord: 0,
                    text: text.into(),
                    ..Default::default()
                }],
            )
            .unwrap();
            assert_eq!(out.inserted, 1);
        }

        fn params(&self, q: &str) -> SearchParams {
            SearchParams {
                query: q.into(),
                current_project_id: Some(self.app.id.clone()),
                limit: 10,
                relevance_floor: 0.82,
                raw_min_results: 3,
                ..Default::default()
            }
        }

        fn search(&self, p: &SearchParams) -> SearchOutput {
            run(
                &self.c,
                Some(&self.idx),
                &self.e,
                &Weights::default(),
                p,
                chrono::Utc::now(),
            )
            .unwrap()
        }

        fn update(&self, id: &str, action: memories::UpdateAction) {
            memories::apply_update(
                &self.c,
                id,
                &memories::MemoryUpdate {
                    action,
                    ..Default::default()
                },
                "h".into(),
            )
            .unwrap();
        }
    }

    #[test]
    fn lexical_only_and_vector_only_use_only_their_lists() {
        let f = fx();
        f.add(&f.app, Kind::Fact, "the writer lease timeout is 30 seconds");
        f.add(&f.app, Kind::Fact, "writer lease renewed every ten seconds");
        f.add(&f.app, Kind::Fact, "unrelated note about gardening");
        for (lists, banned) in [
            (Lists::LexicalOnly, MatchVia::Vector),
            (Lists::VectorOnly, MatchVia::Words),
        ] {
            let p = SearchParams {
                lists,
                relevance_floor: 0.0,
                ..f.params("writer lease timeout")
            };
            let out = f.search(&p);
            assert!(!out.hits.is_empty(), "{lists:?}");
            assert!(
                out.hits.iter().all(|h| !h.matched.contains(&banned)),
                "{lists:?}: {:?}",
                out.hits
            );
        }
        let hybrid = f.search(&SearchParams {
            relevance_floor: 0.0,
            ..f.params("writer lease timeout")
        });
        assert!(hybrid.hits.len() >= 2);
    }

    #[test]
    fn finds_thai_english_and_code_identifiers() {
        let f = fx();
        f.add(
            &f.app,
            Kind::Decision,
            "ใช้ SQLite แบบ WAL เพื่อให้ระบบความจำไม่ค้าง",
        );
        f.add(
            &f.app,
            Kind::Bugfix,
            "HostLinkReconnect retried forever after sleep; capped at 5 attempts",
        );
        f.add(&f.app, Kind::Note, "Lunch menu ideas");
        assert!(
            f.search(&f.params("ความจำ")).hits[0]
                .title
                .contains("ความจำ")
        );
        let code = f.search(&f.params("reconnect"));
        assert!(code.hits[0].title.contains("HostLinkReconnect"));
        assert!(
            code.hits[0].matched.contains(&MatchVia::Code)
                || code.hits[0].matched.contains(&MatchVia::Words)
        );
        let exact = f.search(&f.params("HostLinkReconnect"));
        assert!(
            exact.hits[0].matched.contains(&MatchVia::Code),
            "{:?}",
            exact.hits[0]
        );
        assert!(exact.hits[0].snippet.contains("HostLinkReconnect"));
    }

    /// Fix round 4 (R1): a rare Thai word (0.2% of chunks) next to a common one (40%) fills the
    /// fused top 10 of the raw lexical lists, whether the rare word has combining marks
    /// (`ตัดสินใจ`) or not (`ทะเลสาบ`): both Thai words are ranked by the trigram list only.
    #[test]
    fn a_rare_thai_word_fills_the_fused_raw_top_10_marked_or_not() {
        let n = 6_000;
        let mut rare_in_top = Vec::new();
        for rare in ["ตัดสินใจ", "ทะเลสาบ"] {
            let d = tempfile::tempdir().unwrap();
            let c = open_writer(&d.path().join("a.db")).unwrap();
            let chunks: Vec<sources::ChunkInput> = (0..n)
                .map(|i| {
                    let mut text = format!("note{i} filler{}", i % 97);
                    if i % 5 < 2 {
                        text.push_str(" ภาษาไทย");
                    }
                    if i % 500 == 250 {
                        text.push(' ');
                        text.push_str(rare);
                    }
                    sources::ChunkInput {
                        ord: i as i64,
                        text,
                        ..Default::default()
                    }
                })
                .collect();
            let p = projects::upsert_project(&c, &ProjectRef::global()).unwrap();
            for (b, batch) in chunks.chunks(1_000).enumerate() {
                sources::ingest(
                    &c,
                    &p,
                    &sources::SourceInput {
                        uri: format!("s{b}"),
                        ..Default::default()
                    },
                    batch,
                )
                .unwrap();
            }
            let has_rare: HashSet<ItemRef> = c
                .prepare("SELECT rowid FROM chunks_tri WHERE chunks_tri MATCH ?1")
                .unwrap()
                .query_map([lexical::quote(rare)], |r| r.get(0))
                .unwrap()
                .map(|s| ItemRef::Chunk(s.unwrap()))
                .collect();
            assert_eq!(has_rare.len(), n / 500);
            let text = format!("ภาษาไทย {rare}");
            let query = Query {
                conn: &c,
                index: None,
                vector: None,
                text: &text,
                k: CANDIDATES,
                rrf_k: Fusion::default().rrf_k,
                reads: ChunkReads::Inline,
                lists: Lists::Hybrid,
            };
            let (scores, _) = query.raw(ChunkVectors::Nothing);
            let mut fused: Vec<(ItemRef, f64)> = scores.into_iter().collect();
            fused.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.0.cmp(&a.0)));
            let top: Vec<ItemRef> = fused.iter().take(10).map(|(i, _)| *i).collect();
            rare_in_top.push((rare, top.iter().filter(|i| has_rare.contains(i)).count()));
        }
        assert_eq!(rare_in_top, vec![("ตัดสินใจ", 10), ("ทะเลสาบ", 10)]);
    }

    #[test]
    fn current_project_and_status_shape_the_ranking() {
        let f = fx();
        let (_o, _) = f.add(&f.other, Kind::Fact, "deploy target is easypanel");
        let (mine, _) = f.add(&f.app, Kind::Fact, "deploy target is easypanel server");
        let hits = f.search(&f.params("deploy target easypanel")).hits;
        assert_eq!(hits[0].id, mine, "current project first");
        f.update(&mine, memories::UpdateAction::Archive);
        let hits = f.search(&f.params("deploy target easypanel")).hits;
        assert_ne!(hits[0].id, mine, "archived drops below active");
        assert_eq!(
            hits.iter().find(|h| h.id == mine).unwrap().status,
            Some(Status::Archived)
        );
    }

    #[test]
    fn trashed_memories_never_appear_and_filters_apply() {
        let f = fx();
        let (gone, _) = f.add(&f.app, Kind::Note, "secret plan alpha");
        f.add(&f.app, Kind::Decision, "alpha decision recorded");
        f.update(&gone, memories::UpdateAction::Forget);
        let all = f.search(&f.params("alpha"));
        assert!(all.hits.iter().all(|h| h.id != gone));
        assert_eq!(all.hits.len(), 1);
        let out = f.search(&SearchParams {
            kinds: vec![Kind::Decision],
            ..f.params("alpha")
        });
        assert!(out.hits.iter().all(|h| h.id != gone));
        assert!(out.hits.iter().all(|h| h.kind == Some(Kind::Decision)));
        let restricted = f.search(&SearchParams {
            project_filter_id: Some(f.other.id.clone()),
            ..f.params("alpha")
        });
        assert!(restricted.hits.is_empty());
        // Raw chunks have no kind or topics: those filters keep them out, fallback included.
        f.chunk(&f.app, "s1", "alpha chatter from a session");
        assert!(f.search(&f.params("alpha")).raw_fallback);
        for p in [
            SearchParams {
                kinds: vec![Kind::Decision],
                ..f.params("alpha")
            },
            SearchParams {
                topics: vec!["x".into()],
                include_raw: true,
                ..f.params("alpha")
            },
        ] {
            let out = f.search(&p);
            assert!(!out.raw_fallback);
            assert!(out.hits.iter().all(|h| h.tier == Tier::Knowledge));
        }
    }

    /// A search bounded to some projects (a session with bounded reads) returns memories and
    /// raw chunks of those projects only, whatever else matches; an empty bound returns nothing;
    /// with a named project a row must pass both.
    #[test]
    fn a_project_bound_keeps_other_projects_memories_and_chunks_out() {
        let f = fx();
        let global = projects::upsert_project(&f.c, &crate::project::ProjectRef::global()).unwrap();
        let (app, _) = f.add(&f.app, Kind::Decision, "zebra rollout decided for the app");
        let (other, _) = f.add(&f.other, Kind::Decision, "zebra rollout decided elsewhere");
        let (general, _) = f.add(
            &global,
            Kind::Preference,
            "zebra rollout notes are kept short",
        );
        f.chunk(&f.app, "s-app", "zebra rollout chatter in the app session");
        f.chunk(
            &f.other,
            "s-other",
            "zebra rollout chatter in the other session",
        );
        let ids = |scope: Option<Vec<String>>, filter: Option<String>| {
            let out = f.search(&SearchParams {
                project_scope_ids: scope,
                project_filter_id: filter,
                include_raw: true,
                ..f.params("zebra rollout")
            });
            let mut projects: Vec<String> = out.hits.iter().map(|h| h.project.clone()).collect();
            projects.sort();
            projects.dedup();
            (
                out.hits.iter().map(|h| h.id.clone()).collect::<Vec<_>>(),
                projects,
            )
        };
        let (all, all_projects) = ids(None, None);
        assert!(all.contains(&app) && all.contains(&other) && all.contains(&general));
        assert_eq!(all_projects, ["app", "global", "other"]);
        let (only_app, p) = ids(Some(vec![f.app.id.clone()]), None);
        assert!(
            only_app.contains(&app) && !only_app.contains(&other) && !only_app.contains(&general)
        );
        assert_eq!(p, ["app"], "memories and raw chunks alike");
        let (with_global, p) = ids(Some(vec![f.app.id.clone(), GLOBAL_ID.to_string()]), None);
        assert!(with_global.contains(&app) && with_global.contains(&general));
        assert_eq!(p, ["app", "global"]);
        assert_eq!(ids(Some(Vec::new()), None).0, Vec::<String>::new());
        // A named project outside the bound: nothing. Inside it: that project only.
        assert!(
            ids(Some(vec![f.app.id.clone()]), Some(f.other.id.clone()))
                .0
                .is_empty()
        );
        let (named, p) = ids(
            Some(vec![f.app.id.clone(), GLOBAL_ID.to_string()]),
            Some(GLOBAL_ID.to_string()),
        );
        assert_eq!((named, p), (vec![general], vec!["global".to_string()]));
    }

    /// SP2 spec §6.6: a distilled memory is found only once its judge stage is over, and then
    /// says what it is: `origin: "distill"` in JSON, ` (auto)` in text. An explicit hit carries
    /// no origin at all.
    #[test]
    fn recall_json_marks_distilled_hits() {
        let f = fx();
        let (agent, _) = f.add(&f.app, Kind::Fact, "the billing worker retries webhooks");
        let (auto, auto_seq) = f.add_input(
            &f.app,
            memories::NewMemoryInput {
                content: "the billing worker retries webhooks five times".into(),
                kind: Some(Kind::Fact),
                origin: Origin::Distill,
                ..Default::default()
            },
        );
        let p = f.params("billing worker webhooks");
        for state in ["pending", "retry"] {
            f.c.execute(
                "UPDATE memories SET judge_state = ?1 WHERE seq = ?2",
                rusqlite::params![state, auto_seq],
            )
            .unwrap();
            let out = f.search(&p);
            let ids: Vec<&str> = out.hits.iter().map(|h| h.id.as_str()).collect();
            assert_eq!(ids, [agent.as_str()], "{state}");
            assert!(out.near.iter().all(|n| n.hit.id != auto), "{state}");
        }
        f.c.execute(
            "UPDATE memories SET judge_state = 'done' WHERE seq = ?1",
            [auto_seq],
        )
        .unwrap();
        let out = f.search(&p);
        let hit = |id: &str| out.hits.iter().find(|h| h.id == id).unwrap();
        assert_eq!(hit(&auto).origin.as_deref(), Some("distill"));
        assert_eq!(hit(&agent).origin, None);
        let json = serde_json::to_value(pack::pack_json(out.clone(), None, 10_000)).unwrap();
        let by_id = |id: &str| {
            json["results"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["id"] == id)
                .unwrap()
                .clone()
        };
        assert_eq!(by_id(&auto)["origin"], "distill");
        assert!(by_id(&agent).get("origin").is_none(), "{json}");
        let (text, _) = pack::pack_text(&out, Some("app"), 1_500);
        let header = |id: &str| {
            text.lines()
                .find(|l| l.contains(id) && l.contains(" · matched: "))
                .unwrap_or_else(|| panic!("no header for {id}:\n{text}"))
        };
        assert!(header(&auto).ends_with(" (auto)"), "{text}");
        assert!(!header(&agent).contains("(auto)"), "{text}");
    }

    #[test]
    fn topic_and_date_filters_apply() {
        let f = fx();
        let (tagged, _) = f.add_input(
            &f.app,
            memories::NewMemoryInput {
                content: "gamma rollout plan".into(),
                topics: vec!["SQLite".into()],
                created_at: Some("2026-01-05T10:00:00.000Z".into()),
                ..Default::default()
            },
        );
        let (plain, _) = f.add_input(
            &f.app,
            memories::NewMemoryInput {
                content: "gamma rollout notes".into(),
                created_at: Some("2026-03-05T10:00:00.000Z".into()),
                ..Default::default()
            },
        );
        let ids = |p: SearchParams| -> Vec<String> {
            f.search(&p).hits.into_iter().map(|h| h.id).collect()
        };
        assert_eq!(
            ids(SearchParams {
                topics: vec![" sqlite ".into()],
                ..f.params("gamma")
            }),
            vec![tagged.clone()],
            "topics are compared as normalised tags"
        );
        assert_eq!(
            ids(SearchParams {
                since: Some("2026-02-01".into()),
                ..f.params("gamma")
            }),
            vec![plain.clone()]
        );
        assert_eq!(
            ids(SearchParams {
                before: Some("2026-02-01".into()),
                ..f.params("gamma")
            }),
            vec![tagged]
        );
        assert!(
            ids(SearchParams {
                since: Some("2026-03-05T10:00:00.001Z".into()),
                ..f.params("gamma")
            })
            .is_empty()
        );
    }

    /// `SearchParams::half_lives` (from `search.half_life`) decides the recency boost.
    #[test]
    fn half_lives_from_the_params_set_the_recency_boost() {
        let f = fx();
        let (id, _) = f.add_input(
            &f.app,
            memories::NewMemoryInput {
                content: "zeta deploy checklist".into(),
                kind: Some(Kind::Status),
                created_at: Some("2025-01-05T10:00:00.000Z".into()),
                ..Default::default()
            },
        );
        let score = |half_lives: fusion::HalfLives| -> f64 {
            let out = f.search(&SearchParams {
                half_lives,
                ..f.params("zeta deploy checklist")
            });
            out.hits.iter().find(|h| h.id == id).expect("found").score
        };
        let decayed = score(fusion::HalfLives::default());
        let kept = score(fusion::HalfLives {
            status: 0.0,
            ..Default::default()
        });
        // A status note well over a year old keeps 0.7 of its boost with a 7-day half-life; the
        // score carries the boosts to the power λ.
        let want = 0.7f64.powf(Fusion::default().boost_exponent);
        assert!((decayed / kept - want).abs() < 1e-6, "{decayed} / {kept}");
    }

    /// Task 19, ruling 3, end to end with the fake embedder (no meaning to fall back on): a Thai
    /// question finds the memory that holds its parts apart, a memory that shares only the
    /// common `การ` is not returned, and a one-word query of two code points still finds by
    /// the LIKE scan. The same holds in the raw tier.
    #[test]
    fn a_thai_question_matches_by_shared_trigrams() {
        let f = fx();
        let (hit, _) = f.add(
            &f.app,
            Kind::Bugfix,
            "รายงานบั๊ก: ปุ่มลบในหน้ารายการกดแล้วเงียบ และฟอร์มไม่ทำงาน",
        );
        let (decoy, _) = f.add(&f.app, Kind::Note, "การเดินทางไปเชียงใหม่ด้วยรถไฟ");
        f.add(&f.app, Kind::Note, "ตั้งค่า SQLite แบบ WAL");
        f.chunk(&f.app, "s-thai", "เมื่อวานคุยกันว่าปุ่มลบในหน้ารายการไม่ทำงาน");
        let out = f.search(&f.params("ทำไมปุ่มลบไม่ทำงาน"));
        let first = out.hits.first().expect("a lexical match");
        assert_eq!(first.id, hit, "{:?}", out.hits);
        assert!(first.matched.contains(&MatchVia::Words), "{first:?}");
        let out = f.search(&f.params("ทำไมการลบไม่ทำงาน"));
        assert!(
            out.hits.iter().all(|h| h.id != decoy),
            "one shared trigram is not a match: {:?}",
            out.hits
        );
        assert!(out.hits.iter().any(|h| h.id == hit));
        // The raw tier: the chunk holds the parts too.
        let raw = f.search(&SearchParams {
            include_raw: true,
            ..f.params("ทำไมปุ่มลบไม่ทำงาน")
        });
        assert!(
            raw.hits.iter().any(|h| h.tier == Tier::Raw),
            "{:?}",
            raw.hits
        );
        f.add(&f.app, Kind::Note, "ระบบความจำสำหรับเอเจนต์");
        assert!(!f.search(&f.params("จำ")).hits.is_empty(), "LIKE scan");
    }

    /// Score of the hit `id` for `p` when the clock reads `now`.
    fn score_at(f: &Fx, p: &SearchParams, id: &str, now: DateTime<Utc>) -> f64 {
        let out = run(&f.c, Some(&f.idx), &f.e, &Weights::default(), p, now).unwrap();
        out.hits.iter().find(|h| h.id == id).expect("found").score
    }

    /// Task 19, ruling 1: durable knowledge does not age out. A note, fact, how-to, bugfix or
    /// summary scores the same at 1 day and at 300 days; a status, handoff, diary entry or raw
    /// chunk still decays; a user half-life brings the decay back.
    #[test]
    fn durable_kinds_keep_their_score_and_short_lived_ones_decay() {
        let f = fx();
        let created = "2026-01-05T10:00:00.000Z";
        let day = |n: i64| {
            DateTime::parse_from_rfc3339(created)
                .unwrap()
                .with_timezone(&Utc)
                + chrono::Duration::days(n)
        };
        let mut ids = Vec::new();
        for (kind, word) in [
            (Kind::Note, "alphanote"),
            (Kind::Fact, "alphafact"),
            (Kind::Howto, "alphahowto"),
            (Kind::Bugfix, "alphabugfix"),
            (Kind::Summary, "alphasummary"),
            (Kind::Status, "alphastatus"),
            (Kind::Handoff, "alphahandoff"),
            (Kind::Diary, "alphadiary"),
        ] {
            let (id, _) = f.add_input(
                &f.app,
                memories::NewMemoryInput {
                    content: format!("{word} deploy checklist"),
                    kind: Some(kind),
                    created_at: Some(created.into()),
                    ..Default::default()
                },
            );
            ids.push((kind, word, id));
        }
        for (kind, word, id) in &ids {
            let p = f.params(&format!("{word} deploy checklist"));
            let (young, old) = (score_at(&f, &p, id, day(1)), score_at(&f, &p, id, day(300)));
            match kind {
                Kind::Status | Kind::Handoff | Kind::Diary => {
                    assert!(old < young * 0.99, "{kind:?} decays: {young} -> {old}")
                }
                _ => assert!(
                    (young - old).abs() < 1e-12,
                    "{kind:?} does not decay: {young} -> {old}"
                ),
            }
        }
        // A user half-life of 180 days on `fact` restores the decay (0.7 + 0.3 e^(-299/180) at
        // 300 days against 0.7 + 0.3 e^(-1/180) at 1 day).
        let (id, word) = (&ids[1].2, ids[1].1);
        let p = SearchParams {
            half_lives: fusion::HalfLives {
                fact: 180.0,
                ..Default::default()
            },
            ..f.params(&format!("{word} deploy checklist"))
        };
        let ratio = score_at(&f, &p, id, day(300)) / score_at(&f, &p, id, day(1));
        let expect = ((0.7 + 0.3 * (-300.0f64 / 180.0).exp())
            / (0.7 + 0.3 * (-1.0f64 / 180.0).exp()))
        .powf(Fusion::default().boost_exponent);
        assert!((ratio - expect).abs() < 1e-9, "{ratio} vs {expect}");
        // A raw chunk decays with its 90-day half-life.
        f.chunk(&f.app, "s-decay", "betaraw deploy checklist");
        let p = SearchParams {
            include_raw: true,
            ..f.params("betaraw deploy checklist")
        };
        let now = Utc::now();
        let raw_id = |at| {
            let out = run(&f.c, Some(&f.idx), &f.e, &Weights::default(), &p, at).unwrap();
            out.hits
                .iter()
                .find(|h| h.tier == Tier::Raw)
                .expect("raw hit")
                .score
        };
        assert!(raw_id(now + chrono::Duration::days(300)) < raw_id(now) * 0.99);
    }

    #[test]
    fn raw_fallback_when_knowledge_is_thin() {
        let f = fx();
        f.chunk(&f.app, "s1", "we discussed the frobnicator calibration");
        let res = f.search(&f.params("frobnicator"));
        assert!(res.raw_fallback);
        assert_eq!(res.hits[0].tier, Tier::Raw);
        assert_eq!(res.hits[0].project, "app");
        assert!(res.memory_seqs.is_empty());
        let no_fallback = f.search(&SearchParams {
            raw_min_results: 0,
            ..f.params("frobnicator")
        });
        assert!(no_fallback.hits.is_empty());
        assert!(!no_fallback.raw_fallback);
    }

    #[test]
    fn raw_results_follow_knowledge_results_in_the_fallback() {
        let f = fx();
        let (m, _) = f.add(&f.app, Kind::Fact, "the frobnicator lives in rack 4");
        f.chunk(
            &f.app,
            "s1",
            "frobnicator frobnicator frobnicator calibration log",
        );
        let res = f.search(&f.params("frobnicator"));
        assert!(res.raw_fallback);
        assert_eq!(res.hits[0].id, m);
        assert_eq!(res.hits[1].tier, Tier::Raw);
        // Enough knowledge results: no fallback.
        let res = f.search(&SearchParams {
            raw_min_results: 1,
            ..f.params("frobnicator")
        });
        assert!(!res.raw_fallback);
        assert_eq!(res.hits.len(), 1);
    }

    #[test]
    fn include_raw_ranks_both_tiers_together() {
        let f = fx();
        let (m, seq) = f.add(&f.app, Kind::Fact, "frobnicator calibration value is 7");
        f.chunk(&f.app, "s1", "frobnicator calibration chat");
        let res = f.search(&SearchParams {
            include_raw: true,
            ..f.params("frobnicator calibration")
        });
        assert!(!res.raw_fallback, "raw was asked for, not a fallback");
        assert_eq!(res.hits.len(), 2);
        assert_eq!(res.hits[0].id, m, "raw is weighted 0.6");
        assert_eq!(res.hits[1].tier, Tier::Raw);
        assert_eq!(res.memory_seqs, vec![seq]);
        // A project filter applies to raw chunks too.
        let res = f.search(&SearchParams {
            include_raw: true,
            project_filter_id: Some(f.other.id.clone()),
            ..f.params("frobnicator")
        });
        assert!(res.hits.is_empty());
    }

    #[test]
    fn sharing_only_stopwords_is_not_relevant() {
        let f = fx();
        f.add(&f.app, Kind::Note, "what is the plan for the move");
        let out = f.search(&f.params("what is the frobnicator"));
        assert!(out.hits.is_empty(), "{:?}", out.hits);
        let (text, _) = pack::pack_text(&out, Some("app"), 1500);
        assert!(text.contains("No memories matched"), "{text}");
        f.chunk(&f.app, "s1", "frobnicator calibration notes");
        let out = f.search(&f.params("what is the frobnicator"));
        assert!(out.raw_fallback, "the raw fallback fires");
        assert!(!out.hits.is_empty() && out.hits.iter().all(|h| h.tier == Tier::Raw));
        // A query made only of stopwords still finds a memory that contains them.
        let out = f.search(&f.params("what is the"));
        assert_eq!(out.hits.len(), 1);
        assert_eq!(out.hits[0].tier, Tier::Knowledge);
    }

    /// Review finding I-2: an apostrophe splits a contraction (`what's` -> `what`, `s`), and the
    /// fragment it leaves is no content word: "It's raining" shares only `s` with "what's the
    /// deploy target". With straight and curly apostrophes alike, such memories are not
    /// relevant and the raw fallback fires.
    #[test]
    fn contraction_fragments_are_not_a_content_match() {
        let f = fx();
        f.add(&f.app, Kind::Note, "It's raining in the garden today");
        f.add(&f.app, Kind::Note, "The user’s cat sleeps on the sofa");
        f.add(
            &f.app,
            Kind::Note,
            "We'll ship it; don't wait, they've said they'd call. I'm sure it isn't late",
        );
        f.chunk(
            &f.app,
            "s1",
            "notes: the deploy target is the staging cluster",
        );
        for q in [
            "what's the deploy target",
            "what’s the deploy target",
            "who'll own the deploy target",
            "where’d the deploy target go",
            "they've moved the deploy target, haven't they",
            "I'm told the deploy target isn't ready",
            "don't touch the deploy target",
        ] {
            let out = f.search(&f.params(q));
            assert!(
                out.hits.iter().all(|h| h.tier == Tier::Raw),
                "{q}: {:?}",
                out.hits
            );
            assert!(out.raw_fallback, "{q}: the raw fallback fires");
            assert!(!out.hits.is_empty(), "{q}");
        }
    }

    #[test]
    fn huge_queries_use_their_first_2000_characters() {
        let f = fx();
        let (id, _) = f.add(&f.app, Kind::Fact, "frobnicator calibration");
        let filler = "zz ".repeat(1_000);
        assert!(
            f.search(&f.params(&format!("{filler}frobnicator")))
                .hits
                .is_empty(),
            "words after 2,000 characters are not searched"
        );
        assert_eq!(
            f.search(&f.params(&format!("frobnicator {filler}"))).hits[0].id,
            id
        );
        let wall: String = (0..20_000).map(|i| format!("w{i}x ")).collect();
        let t = std::time::Instant::now();
        f.search(&f.params(&wall));
        assert!(
            t.elapsed() < std::time::Duration::from_secs(2),
            "{:?}",
            t.elapsed()
        );
    }

    #[test]
    fn hostile_and_empty_queries() {
        let f = fx();
        f.add(&f.app, Kind::Note, "anything");
        for q in [
            "\"", "NEAR(", "AI", "😀", "a:b*", "*", "-", ":", "(", "NEAR", "AND", "x\"y\"", "\u{0}",
        ] {
            assert!(
                run(
                    &f.c,
                    Some(&f.idx),
                    &f.e,
                    &Weights::default(),
                    &f.params(q),
                    chrono::Utc::now()
                )
                .is_ok(),
                "{q}"
            );
        }
        for q in ["   ", "", "\n\t"] {
            match run(
                &f.c,
                Some(&f.idx),
                &f.e,
                &Weights::default(),
                &f.params(q),
                chrono::Utc::now(),
            ) {
                Err(AliceError::Invalid(msg)) => assert!(msg.contains("query"), "{msg}"),
                other => panic!("{q:?}: expected Invalid, got {other:?}"),
            }
        }
    }

    #[test]
    fn fts_operators_in_queries_are_literal_words() {
        let f = fx();
        let (near, _) = f.add(&f.app, Kind::Note, "NEAR the AND gate");
        for q in [
            "NEAR",
            "AND",
            "-gate",
            "NEAR(gate",
            "\"gate",
            "gate*",
            "col:gate",
        ] {
            let out = f.search(&f.params(q));
            assert_eq!(
                out.hits.first().map(|h| h.id.as_str()),
                Some(near.as_str()),
                "{q}"
            );
        }
    }

    #[test]
    fn short_and_thai_queries_return_results_or_nothing_and_vector_still_runs() {
        let f = fx();
        let (thai, _) = f.add(&f.app, Kind::Fact, "ระบบความจำสำหรับเอเจนต์ภาษาไทย");
        f.add(&f.app, Kind::Fact, "AI agents share one memory");
        for q in ["AI", "ไทย", "ความจำ", "😀", "จำ", "ก"] {
            let out = f.search(&f.params(q));
            assert!(out.hits.len() <= 10, "{q}");
        }
        assert_eq!(f.search(&f.params("ไทย")).hits[0].id, thai);
        assert_eq!(f.search(&f.params("ความจำ")).hits[0].id, thai);
        assert_eq!(
            f.search(&f.params("จำ")).hits[0].id,
            thai,
            "LIKE fallback below trigram size"
        );
        assert!(f.search(&f.params("AI")).hits[0].title.contains("AI"));
        // Nothing lexical matches an emoji, but the vector search still runs: with the floor
        // lowered, its neighbours are returned and labelled as vector matches.
        let out = f.search(&SearchParams {
            relevance_floor: -1.0,
            ..f.params("😀")
        });
        assert_eq!(out.hits.len(), 2);
        assert!(out.hits.iter().all(|h| h.matched == vec![MatchVia::Vector]));
        assert!(f.search(&f.params("😀")).hits.is_empty());
    }

    /// M2 Task 1: the raw tier's vector list is the sign-bit chunk index rescored with the
    /// vectors stored for the index's model, so a chunk without a stored vector is no vector
    /// match even though the chunk index still holds it.
    #[test]
    fn raw_vector_matches_are_rescored_from_the_stored_vectors() {
        let mut f = fx();
        f.idx = VectorIndex::for_model("fake", 384).unwrap();
        let texts = [
            "the frobnicator calibration happens every tuesday",
            "the frobnicator calibration happened last tuesday",
        ];
        let mut seqs = Vec::new();
        for (i, text) in texts.iter().enumerate() {
            f.chunk(&f.app, &format!("s{i}"), text);
            let seq: i64 =
                f.c.query_row("SELECT seq FROM chunks WHERE text = ?1", [text], |r| {
                    r.get(0)
                })
                .unwrap();
            let v = f.e.embed_passages(&[text.to_string()]).unwrap().remove(0);
            f.idx.upsert(VecKey::Chunk(seq), &v).unwrap();
            seqs.push((seq, v));
        }
        // Only the first chunk's vector is stored (the second row was deleted meanwhile).
        crate::store::embeddings::put(&f.c, VecKey::Chunk(seqs[0].0), "fake", &seqs[0].1).unwrap();
        let out = f.search(&SearchParams {
            include_raw: true,
            ..f.params("frobnicator calibration tuesday")
        });
        let raw: Vec<&Hit> = out.hits.iter().filter(|h| h.tier == Tier::Raw).collect();
        assert_eq!(raw.len(), 2, "{:?}", out.hits);
        let stored = raw.iter().find(|h| h.snippet.contains("every")).unwrap();
        assert!(stored.matched.contains(&MatchVia::Vector), "{stored:?}");
        let unstored = raw.iter().find(|h| h.snippet.contains("last")).unwrap();
        assert!(
            !unstored.matched.contains(&MatchVia::Vector),
            "{unstored:?}"
        );
    }

    /// Fix round 2: chunks with stored vectors, a memory, and the parameters of an
    /// `include_raw` recall and of one that takes the raw fallback.
    fn chunk_fixture() -> (Fx, Vec<SearchParams>) {
        let mut f = fx();
        f.idx = VectorIndex::for_model("fake", 384).unwrap();
        let texts = [
            "the frobnicator calibration happens every tuesday",
            "frobnicator calibration notes from the lab",
            "weekly lab sync about the tuesday frobnicator",
            "an unrelated tom yum soup recipe",
        ];
        for (i, text) in texts.iter().enumerate() {
            f.chunk(&f.app, &format!("s{i}"), text);
            let seq: i64 =
                f.c.query_row("SELECT seq FROM chunks WHERE text = ?1", [text], |r| {
                    r.get(0)
                })
                .unwrap();
            let v = f.e.embed_passages(&[text.to_string()]).unwrap().remove(0);
            crate::store::embeddings::put(&f.c, VecKey::Chunk(seq), "fake", &v).unwrap();
            f.idx.upsert(VecKey::Chunk(seq), &v).unwrap();
        }
        f.add(&f.app, Kind::Fact, "frobnicator calibration value is 7");
        let params = vec![
            SearchParams {
                include_raw: true,
                ..f.params("frobnicator calibration tuesday")
            },
            f.params("weekly lab sync tuesday"),
        ];
        (f, params)
    }

    fn summary(out: &SearchOutput) -> Vec<(String, Vec<MatchVia>, u64)> {
        out.hits
            .iter()
            .map(|h| (h.id.clone(), h.matched.clone(), h.score.to_bits()))
            .collect()
    }

    /// The raw tier honours `lists` too (word/code/trigram lists vs the chunk vector list), for
    /// both the `include_raw` recall and the raw fallback, and agents get `Hybrid` by default.
    #[test]
    fn lists_switch_applies_to_the_raw_tier_and_defaults_to_hybrid() {
        assert_eq!(SearchParams::default().lists, Lists::Hybrid);
        let (f, params) = chunk_fixture();
        for p in &params {
            for (lists, banned) in [
                (Lists::LexicalOnly, &[MatchVia::Vector][..]),
                (Lists::VectorOnly, &[MatchVia::Words, MatchVia::Code][..]),
            ] {
                let out = f.search(&SearchParams {
                    lists,
                    relevance_floor: 0.0,
                    raw_min_results: 5,
                    include_raw: true,
                    ..p.clone()
                });
                let raw: Vec<&Hit> = out.hits.iter().filter(|h| h.tier == Tier::Raw).collect();
                assert!(!raw.is_empty(), "{lists:?}: {:?}", out.hits);
                assert!(
                    raw.iter()
                        .all(|h| banned.iter().all(|b| !h.matched.contains(b))),
                    "{lists:?}: {raw:?}"
                );
            }
        }
        // The fallback path (no include_raw): thin knowledge results take the raw tier.
        let out = f.search(&SearchParams {
            lists: Lists::LexicalOnly,
            raw_min_results: 5,
            ..f.params("weekly lab sync tuesday")
        });
        assert!(out.raw_fallback, "{:?}", out.hits);
    }

    /// The chunk vector list can read on a pool of its own, at the same time as the lexical
    /// lists: the results are exactly those of the search on one connection.
    #[test]
    fn a_separate_chunk_read_pool_gives_the_same_results() {
        let (f, params) = chunk_fixture();
        let pool = crate::store::ReaderPool::new(f._d.path().join("a.db"), 1);
        let now = chrono::Utc::now();
        for p in &params {
            let v = embed_query(Some(&f.idx), &f.e, &query_text(&p.query).unwrap());
            let inline =
                run_with_vector(&f.c, Some(&f.idx), v.clone(), &Weights::default(), p, now)
                    .unwrap();
            let pooled = run_with_chunk_reads(
                &f.c,
                Some(&f.idx),
                v,
                ChunkReads::Pool(&pool),
                &Weights::default(),
                p,
                now,
            )
            .unwrap();
            assert_eq!(summary(&pooled), summary(&inline), "{}", p.query);
            assert_eq!(
                pooled.raw_fallback, !p.include_raw,
                "{}: include_raw, or the raw fallback",
                p.query
            );
            assert!(
                pooled
                    .hits
                    .iter()
                    .any(|h| h.tier == Tier::Raw && h.matched.contains(&MatchVia::Vector)),
                "{}: {:?}",
                p.query,
                pooled.hits
            );
        }
    }

    /// A chunk vector list that fails (here its pool cannot open the database) leaves the
    /// lexical lists: the raw tier is found by words, as without an index.
    #[test]
    fn a_failing_chunk_read_pool_leaves_the_word_matches() {
        let (f, params) = chunk_fixture();
        let broken = crate::store::ReaderPool::new(f._d.path().join("gone").join("a.db"), 1);
        for p in &params {
            let v = embed_query(Some(&f.idx), &f.e, &query_text(&p.query).unwrap());
            let out = run_with_chunk_reads(
                &f.c,
                Some(&f.idx),
                v,
                ChunkReads::Pool(&broken),
                &Weights::default(),
                p,
                chrono::Utc::now(),
            )
            .unwrap();
            let raw: Vec<&Hit> = out.hits.iter().filter(|h| h.tier == Tier::Raw).collect();
            assert!(!raw.is_empty(), "{}: {:?}", p.query, out.hits);
            assert!(
                raw.iter().all(|h| h.matched == vec![MatchVia::Words]),
                "{}: {raw:?}",
                p.query
            );
        }
    }

    #[test]
    fn works_without_a_vector_index_or_a_working_embedder() {
        struct Broken;
        impl Embedder for Broken {
            fn model_id(&self) -> &str {
                "broken"
            }
            fn dim(&self) -> usize {
                384
            }
            fn embed_passages(&self, _: &[String]) -> Result<Vec<Vec<f32>>> {
                Err(AliceError::Other("model missing".into()))
            }
            fn embed_query(&self, _: &str) -> Result<Vec<f32>> {
                Err(AliceError::Other("model missing".into()))
            }
        }
        let f = fx();
        let (id, _) = f.add(&f.app, Kind::Fact, "writer lease timeout");
        let lexical_only = run(
            &f.c,
            None,
            &f.e,
            &Weights::default(),
            &f.params("lease"),
            chrono::Utc::now(),
        )
        .unwrap();
        assert_eq!(lexical_only.hits[0].id, id);
        assert_eq!(lexical_only.hits[0].matched, vec![MatchVia::Words]);
        let broken = run(
            &f.c,
            Some(&f.idx),
            &Broken,
            &Weights::default(),
            &f.params("lease"),
            chrono::Utc::now(),
        )
        .unwrap();
        assert_eq!(broken.hits[0].id, id);
        let wrong_dim = FakeEmbedder::new(8);
        let mismatched = run(
            &f.c,
            Some(&f.idx),
            &wrong_dim,
            &Weights::default(),
            &f.params("lease"),
            chrono::Utc::now(),
        )
        .unwrap();
        assert_eq!(mismatched.hits[0].id, id);
    }

    #[test]
    fn limit_and_access_bookkeeping() {
        let f = fx();
        let mut seqs = Vec::new();
        for i in 0..8 {
            seqs.push(
                f.add(&f.app, Kind::Note, &format!("delta item number {i}"))
                    .1,
            );
        }
        let out = f.search(&SearchParams {
            limit: 3,
            ..f.params("delta")
        });
        assert_eq!(out.hits.len(), 3);
        assert_eq!(out.memory_seqs.len(), 3);
        for (h, s) in out.hits.iter().zip(&out.memory_seqs) {
            assert_eq!(memories::seq_of(&f.c, &h.id).unwrap(), Some(*s));
        }
        let capped = f.search(&SearchParams {
            limit: 500,
            ..f.params("delta")
        });
        assert_eq!(capped.hits.len(), 8);
        // Scores are positive and sorted best first.
        assert!(capped.hits.windows(2).all(|w| w[0].score >= w[1].score));
        assert!(capped.hits.iter().all(|h| h.score > 0.0));
    }

    #[test]
    fn related_follows_links() {
        let f = fx();
        let (old, _) = f.add(&f.app, Kind::Fact, "service listens on 8080");
        let m = memories::prepare(
            memories::NewMemoryInput {
                content: "api port is 9090".into(),
                kind: Some(Kind::Fact),
                supersedes: vec![old.clone()],
                ..Default::default()
            },
            &f.app,
            "h".into(),
        )
        .unwrap();
        memories::insert(&f.c, &m).unwrap();
        let out = f.search(&f.params("9090"));
        assert_eq!(out.hits.len(), 1);
        let rel = out
            .related
            .iter()
            .find(|r| r.id == old)
            .expect("old memory is related");
        assert_eq!(rel.via, "supersedes");
        assert_eq!(rel.kind, Kind::Fact);
        // A trashed neighbour is not offered.
        f.update(&old, memories::UpdateAction::Forget);
        assert!(f.search(&f.params("9090")).related.is_empty());
    }

    #[test]
    fn related_follows_shared_entities() {
        let f = fx();
        let (a, _) = f.add(&f.app, Kind::Fact, "deploys go to easypanel");
        let (b, _) = f.add(&f.app, Kind::Warning, "rotate the panel token monthly");
        f.c.execute(
            "INSERT INTO entities (id, name, created_at) VALUES ('E1', 'Easypanel', '2026-10-13T00:00:00.000Z')",
            [],
        )
        .unwrap();
        for id in [&a, &b] {
            f.c.execute(
                "INSERT INTO mentions (memory_id, entity_id) VALUES (?1, 'E1')",
                [id],
            )
            .unwrap();
        }
        let out = f.search(&f.params("deploys"));
        assert_eq!(out.hits[0].id, a);
        let rel = out
            .related
            .iter()
            .find(|r| r.id == b)
            .expect("shared entity");
        assert_eq!(rel.via, "entity:Easypanel");
        assert_eq!(rel.kind, Kind::Warning);
    }

    /// Read guard A1 (design §2.9): the fixture of the related fence. `hit` (in `app`) shares
    /// the entity `config` with one memory in each of `app`, `other` and `global`, and is
    /// linked to one more in `other`.
    struct FenceFx {
        f: Fx,
        global: projects::ResolvedProject,
        hit: String,
        same: String,
        cross: String,
        glob: String,
        linked: String,
    }

    fn fence_fx() -> FenceFx {
        let f = fx();
        let global = projects::get_by_id(&f.c, GLOBAL_ID).unwrap();
        let (hit, _) = f.add(&f.app, Kind::Fact, "the app reads its config at start");
        let (same, _) = f.add(&f.app, Kind::Warning, "app config changes need a restart");
        let (cross, _) = f.add(&f.other, Kind::Note, "other's config lives in etcd");
        let (glob, _) = f.add(&global, Kind::Preference, "keep config files in toml");
        let (linked, _) = f.add(&f.other, Kind::Decision, "other copies the app's loader");
        memories::link(&f.c, &hit, &linked, "relates_to", "t").unwrap();
        f.c.execute(
            "INSERT INTO entities (id, name, created_at) VALUES ('E1', 'config', '2026-10-13T00:00:00.000Z')",
            [],
        )
        .unwrap();
        for id in [&hit, &same, &cross, &glob] {
            f.c.execute(
                "INSERT INTO mentions (memory_id, entity_id) VALUES (?1, 'E1')",
                [id],
            )
            .unwrap();
        }
        FenceFx {
            f,
            global,
            hit,
            same,
            cross,
            glob,
            linked,
        }
    }

    fn related_ids(r: &Related) -> Vec<&str> {
        r.refs.iter().map(|x| x.id.as_str()).collect()
    }

    fn sorted(mut v: Vec<&str>) -> Vec<&str> {
        v.sort_unstable();
        v
    }

    /// Unfenced, related memories come from every project, as before A1.
    #[test]
    fn related_fence_all_is_the_unfenced_list() {
        let x = fence_fx();
        let r = related_for(&x.f.c, std::slice::from_ref(&x.hit), &RelatedFence::All).unwrap();
        assert_eq!(
            sorted(related_ids(&r)),
            sorted(vec![&x.same, &x.cross, &x.glob, &x.linked])
        );
        assert!(r.dropped.is_empty());
        // Each one's project id is known.
        for (rr, p) in r.refs.iter().zip(&r.projects) {
            let want = if rr.id == x.same {
                &x.f.app.id
            } else if rr.id == x.glob {
                &x.global.id
            } else {
                &x.f.other.id
            };
            assert_eq!(p, want, "{}", rr.id);
        }
    }

    /// From `app`: the shared entity brings `app` and `global` memories only; the one in
    /// `other` is dropped (and said to be), the one linked on purpose stays.
    #[test]
    fn related_fence_keeps_the_current_project_global_and_links() {
        let x = fence_fx();
        let fence = RelatedFence::for_recall(None, Some(&x.f.app.id));
        let r = related_for(&x.f.c, std::slice::from_ref(&x.hit), &fence).unwrap();
        assert_eq!(
            sorted(related_ids(&r)),
            sorted(vec![&x.same, &x.glob, &x.linked])
        );
        assert_eq!(r.dropped, vec![(x.cross.clone(), x.f.other.id.clone())]);
        // A project never written to (no id): only `global` through an entity.
        let r = related_for(
            &x.f.c,
            std::slice::from_ref(&x.hit),
            &RelatedFence::for_recall(None, None),
        )
        .unwrap();
        assert_eq!(sorted(related_ids(&r)), sorted(vec![&x.glob, &x.linked]));
    }

    /// A recall from `global` allows `global` and the result's own project.
    #[test]
    fn related_fence_from_global_allows_the_results_project() {
        let x = fence_fx();
        let fence = RelatedFence::for_recall(None, Some(GLOBAL_ID));
        let r = related_for(&x.f.c, std::slice::from_ref(&x.hit), &fence).unwrap();
        assert_eq!(
            sorted(related_ids(&r)),
            sorted(vec![&x.same, &x.glob, &x.linked])
        );
        assert_eq!(r.dropped.len(), 1);
        // A result in `other`: its own project's memories are near, `app`'s are not.
        let r = related_for(&x.f.c, std::slice::from_ref(&x.cross), &fence).unwrap();
        assert_eq!(sorted(related_ids(&r)), sorted(vec![&x.glob]));
        assert_eq!(
            sorted(r.dropped.iter().map(|d| d.0.as_str()).collect()),
            sorted(vec![&x.hit, &x.same])
        );
    }

    /// A project the caller names is the only one an entity brings memories from, `global`
    /// included; links stay.
    #[test]
    fn related_fence_with_an_explicit_project_allows_only_it() {
        let x = fence_fx();
        let fence = RelatedFence::for_recall(Some(&x.f.other.id), Some(&x.f.app.id));
        let r = related_for(&x.f.c, std::slice::from_ref(&x.hit), &fence).unwrap();
        assert_eq!(sorted(related_ids(&r)), sorted(vec![&x.cross, &x.linked]));
        assert_eq!(
            sorted(r.dropped.iter().map(|d| d.0.as_str()).collect()),
            sorted(vec![&x.same, &x.glob])
        );
    }

    /// The fence is in the query, before its limit of five: when other projects' memories
    /// fill the unfenced five, the fenced list still finds the current project's, so what it
    /// shows of the allowed projects is a superset of what the unfenced list showed.
    #[test]
    fn related_fence_filters_before_the_limit() {
        let x = fence_fx();
        for i in 0..6 {
            let (id, _) = x.f.add(
                &x.f.other,
                Kind::Note,
                &format!("other service {i} reads its config"),
            );
            x.f.c
                .execute(
                    "INSERT INTO mentions (memory_id, entity_id) VALUES (?1, 'E1')",
                    [&id],
                )
                .unwrap();
            x.f.c
                .execute("UPDATE memories SET importance = 5 WHERE id = ?1", [&id])
                .unwrap();
        }
        let all = related_for(&x.f.c, std::slice::from_ref(&x.hit), &RelatedFence::All).unwrap();
        let fence = RelatedFence::for_recall(None, Some(&x.f.app.id));
        let fenced = related_for(&x.f.c, std::slice::from_ref(&x.hit), &fence).unwrap();
        let allowed = [x.f.app.id.as_str(), GLOBAL_ID];
        let in_allowed = |r: &Related| -> Vec<String> {
            r.refs
                .iter()
                .zip(&r.projects)
                .filter(|(_, p)| allowed.contains(&p.as_str()))
                .map(|(x, _)| x.id.clone())
                .collect()
        };
        let before = in_allowed(&all);
        let after = in_allowed(&fenced);
        assert!(
            !all.refs.iter().any(|r| r.id == x.same),
            "the five are others'"
        );
        assert!(
            before.iter().all(|id| after.contains(id)),
            "{before:?} ⊄ {after:?}"
        );
        assert!(after.contains(&x.same) && after.contains(&x.glob));
        // Nothing of another project came in through an entity.
        for (r, p) in fenced.refs.iter().zip(&fenced.projects) {
            assert!(
                allowed.contains(&p.as_str()) || r.via != "entity:config",
                "{}",
                r.id
            );
        }
    }

    /// The related list of fe7ca19, verbatim (before the fence): `(id, via)` in order.
    fn fe7ca19_related(conn: &Connection, ids: &[String]) -> Vec<(String, String)> {
        let exclude: HashSet<&String> = ids.iter().collect();
        let mut out: Vec<(String, String)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let judged = memories::judged_sql("m.");
        for id in ids.iter().take(3) {
            for sql in [
                format!(
                    "SELECT m.id, l.type FROM links l
             JOIN memories m ON m.id = CASE WHEN l.from_id = ?1 THEN l.to_id ELSE l.from_id END
             WHERE (l.from_id = ?1 OR l.to_id = ?1) AND m.status <> 'trashed' AND {judged}
             ORDER BY l.created_at DESC LIMIT 5"
                ),
                format!(
                    "SELECT m.id, 'entity:' || e.name FROM mentions a
             JOIN mentions b ON a.entity_id = b.entity_id AND b.memory_id <> a.memory_id
             JOIN memories m ON m.id = b.memory_id JOIN entities e ON e.id = a.entity_id
             WHERE a.memory_id = ?1 AND m.status <> 'trashed' AND {judged}
             ORDER BY m.importance DESC, m.updated_at DESC LIMIT 5"
                ),
            ] {
                let mut stmt = conn.prepare(&sql).unwrap();
                let rows: Vec<(String, String)> = stmt
                    .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))
                    .unwrap()
                    .map(|r| r.unwrap())
                    .collect();
                for (rid, via) in rows {
                    if !exclude.contains(&rid) && seen.insert(rid.clone()) {
                        out.push((rid, via));
                    }
                }
            }
        }
        out.truncate(MAX_RELATED);
        out
    }

    fn pairs(r: &Related) -> Vec<(String, String)> {
        r.refs
            .iter()
            .map(|x| (x.id.clone(), x.via.clone()))
            .collect()
    }

    fn mention(c: &Connection, id: &str, entity: &str) {
        c.execute(
            "INSERT OR IGNORE INTO mentions (memory_id, entity_id) VALUES (?1, ?2)",
            [id, entity],
        )
        .unwrap();
    }

    /// T-4 a4 (q019): from `global`, the first result (in `app`) shares `api` with three
    /// memories of `other`, and so does the second result, which is in `other`. They are related
    /// to a result of their own project, so they stay, although the first result found them.
    #[test]
    fn related_fence_from_global_keeps_rows_related_to_a_later_result_of_their_project() {
        let f = fx();
        f.c.execute(
            "INSERT INTO entities (id, name, created_at) VALUES ('EA', 'api', '2026-10-13T00:00:00.000Z')",
            [],
        )
        .unwrap();
        let (r1, _) = f.add(&f.app, Kind::Fact, "first result about the api");
        let (r2, _) = f.add(&f.other, Kind::Fact, "second result about the api");
        let mut others = Vec::new();
        for i in 0..3 {
            let (id, _) = f.add(&f.other, Kind::Note, &format!("other api note {i}"));
            f.c.execute("UPDATE memories SET importance = 5 WHERE id = ?1", [&id])
                .unwrap();
            others.push(id);
        }
        let mut apps = Vec::new();
        for i in 0..4 {
            let (id, _) = f.add(&f.app, Kind::Note, &format!("app api note {i}"));
            apps.push(id);
        }
        // A third project's row reached only through the first result: never shown.
        let third = projects::upsert_project(
            &f.c,
            &ProjectRef {
                key: "k/third".into(),
                slug: "third".into(),
                name: "third".into(),
                root: None,
                remote: None,
            },
        )
        .unwrap();
        let (stray, _) = f.add(&third, Kind::Note, "third api note");
        f.c.execute("UPDATE memories SET importance = 5 WHERE id = ?1", [&stray])
            .unwrap();
        for id in [&r1, &r2, &stray].into_iter().chain(&others).chain(&apps) {
            mention(&f.c, id, "EA");
        }
        let ids = vec![r1.clone(), r2.clone()];
        let before = fe7ca19_related(&f.c, &ids);
        let fence = RelatedFence::for_recall(None, Some(GLOBAL_ID));
        let r = related_for(&f.c, &ids, &fence).unwrap();
        let shown = related_ids(&r);
        for o in &others {
            if before.iter().any(|(id, _)| id == o) {
                assert!(shown.contains(&o.as_str()), "{o}: {before:?} → {shown:?}");
            }
        }
        assert!(!shown.contains(&stray.as_str()));
        assert!(before.iter().any(|(id, _)| id == &stray), "{before:?}");
        assert!(r.dropped.iter().any(|d| d.0 == stray));
    }

    /// Review T-5: with several results sharing an entity, the fenced search of the first one
    /// must not fill the five places before the second one's link is reached. The unfenced list's
    /// link stays, with the allowed memories after it; the other project's are dropped.
    #[test]
    fn related_fence_keeps_a_later_results_link() {
        let f = fx();
        f.c.execute(
            "INSERT INTO entities (id, name, created_at) VALUES ('ES', 'svc', '2026-10-13T00:00:00.000Z')",
            [],
        )
        .unwrap();
        let (hit, _) = f.add(&f.app, Kind::Fact, "hit memory about the service");
        let (r2, _) = f.add(&f.other, Kind::Fact, "second result about the service");
        let (r3, _) = f.add(&f.other, Kind::Fact, "third result about the service");
        let (linked, _) = f.add(&f.app, Kind::Decision, "linked from the second result");
        memories::link(&f.c, &r2, &linked, "relates_to", "t").unwrap();
        let mut others = Vec::new();
        for i in 0..3 {
            let (id, _) = f.add(&f.other, Kind::Note, &format!("other service note {i}"));
            others.push(id);
        }
        let mut apps = Vec::new();
        for i in 0..5 {
            let (id, _) = f.add(&f.app, Kind::Note, &format!("app service note {i}"));
            apps.push(id);
        }
        for id in [&r2, &r3].into_iter().chain(&others) {
            f.c.execute("UPDATE memories SET importance = 5 WHERE id = ?1", [id])
                .unwrap();
        }
        for id in [&hit, &r2, &r3].into_iter().chain(&others).chain(&apps) {
            mention(&f.c, id, "ES");
        }
        let ids = vec![hit.clone(), r2.clone(), r3.clone()];
        let before = fe7ca19_related(&f.c, &ids);
        assert!(before.iter().any(|(id, _)| *id == linked), "{before:?}");
        assert_eq!(
            pairs(&related_for(&f.c, &ids, &RelatedFence::All).unwrap()),
            before
        );
        let fence = RelatedFence::for_recall(None, Some(&f.app.id));
        let r = related_for(&f.c, &ids, &fence).unwrap();
        let shown = related_ids(&r);
        assert!(
            shown.contains(&linked.as_str()),
            "the link stays: {shown:?}"
        );
        assert_eq!(r.refs.len(), MAX_RELATED);
        for o in &others {
            assert!(!shown.contains(&o.as_str()));
        }
        let dropped: Vec<&str> = r.dropped.iter().map(|d| d.0.as_str()).collect();
        for (id, via) in &before {
            if via.starts_with("entity:") && others.contains(id) {
                assert!(dropped.contains(&id.as_str()), "{id} dropped: {dropped:?}");
            } else {
                assert!(shown.contains(&id.as_str()), "{id} kept: {shown:?}");
            }
        }
    }

    /// Random small graphs (read guard A1, design §2.9): unfenced = fe7ca19 exactly; fenced
    /// keeps every link and every allowed memory the unfenced list showed, brings no other
    /// project's memory through an entity, and drops exactly the unfenced list's rows it left
    /// out.
    #[test]
    fn related_fence_properties_on_random_graphs() {
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut rnd = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let mut checked = 0;
        for _graph in 0..10 {
            let f = fx();
            let global = projects::get_by_id(&f.c, GLOBAL_ID).unwrap();
            let projects = [&f.app, &f.other, &global];
            for e in 0..4 {
                f.c.execute(
                    "INSERT INTO entities (id, name, created_at) VALUES (?1, ?2, '2026-10-13T00:00:00.000Z')",
                    [format!("E{e}"), format!("word{e}")],
                )
                .unwrap();
            }
            let mut mems: Vec<(String, String)> = Vec::new();
            for i in 0..12 {
                let p = projects[rnd(3) as usize];
                let (id, _) = f.add(p, Kind::Note, &format!("memory number {i} of the graph"));
                f.c.execute(
                    "UPDATE memories SET importance = ?2 WHERE id = ?1",
                    rusqlite::params![id, 1 + rnd(5) as i64],
                )
                .unwrap();
                for e in 0..4 {
                    if rnd(10) < 4 {
                        mention(&f.c, &id, &format!("E{e}"));
                    }
                }
                mems.push((id, p.id.clone()));
            }
            for a in 0..12 {
                for b in 0..12 {
                    if a != b && rnd(100) < 7 {
                        let kind = ["relates_to", "supersedes"][rnd(2) as usize];
                        let _ = memories::link(&f.c, &mems[a].0, &mems[b].0, kind, "t");
                    }
                }
            }
            let project_of: HashMap<String, String> = mems.iter().cloned().collect();
            for _query in 0..32 {
                let n = 1 + rnd(3) as usize;
                let mut ids: Vec<String> = Vec::new();
                while ids.len() < n {
                    let id = mems[rnd(12) as usize].0.clone();
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
                let before = fe7ca19_related(&f.c, &ids);
                assert_eq!(
                    pairs(&related_for(&f.c, &ids, &RelatedFence::All).unwrap()),
                    before,
                    "all = fe7ca19"
                );
                let current = [Some(f.app.id.as_str()), Some(GLOBAL_ID), None][rnd(3) as usize];
                let explicit = (rnd(4) == 0).then_some(f.other.id.as_str());
                let fence = RelatedFence::for_recall(explicit, current);
                let RelatedFence::Projects {
                    ids: allowed,
                    source_project,
                } = &fence
                else {
                    unreachable!()
                };
                // From `global`, an entity row may also come from the project of a result it
                // shares an entity with.
                let may = |id: &str| {
                    allowed.contains(&project_of[id])
                        || (*source_project
                            && shares_entity_with_own_result(&f.c, &ids, id, &project_of[id])
                                .unwrap())
                };
                let r = related_for(&f.c, &ids, &fence).unwrap();
                assert!(r.refs.len() <= MAX_RELATED);
                let shown: HashSet<&str> = related_ids(&r).into_iter().collect();
                let dropped: HashSet<&str> = r.dropped.iter().map(|d| d.0.as_str()).collect();
                for (rr, p) in r.refs.iter().zip(&r.projects) {
                    assert!(!ids.contains(&rr.id), "a result is not related to itself");
                    if rr.via.starts_with("entity:") {
                        assert_eq!(&project_of[&rr.id], p);
                        assert!(may(&rr.id), "cross-project entity row {rr:?}");
                    }
                }
                for (id, via) in &before {
                    let ok = !via.starts_with("entity:") || may(id);
                    if ok {
                        assert!(
                            shown.contains(id.as_str()),
                            "{id} ({via}) kept: {before:?} → {r:?}"
                        );
                    } else if !shown.contains(id.as_str()) {
                        assert!(dropped.contains(id.as_str()), "{id} dropped");
                    }
                }
                for d in &dropped {
                    assert!(
                        before.iter().any(|(id, _)| id == d),
                        "a dropped row was shown before"
                    );
                    assert!(!shown.contains(d));
                }
                checked += 1;
            }
        }
        assert_eq!(checked, 320);
    }

    /// SP2 spec §6.6: a distilled memory the judge has not finished is not offered as related
    /// either, through a link or through a shared entity; once judged it is, marked: `origin:
    /// "distill"` in JSON, ` (auto)` in text. An explicit related memory carries neither.
    #[test]
    fn related_lists_a_distilled_memory_only_once_judged() {
        let f = fx();
        let (hit, _) = f.add(&f.app, Kind::Fact, "deploys go to easypanel");
        let (explicit, _) = f.add(&f.app, Kind::Note, "the panel login sits in the vault");
        memories::link(&f.c, &explicit, &hit, "relates_to", "t").unwrap();
        let distilled = |text: &str| {
            f.add_input(
                &f.app,
                memories::NewMemoryInput {
                    content: text.into(),
                    kind: Some(Kind::Warning),
                    origin: Origin::Distill,
                    ..Default::default()
                },
            )
        };
        // Linked to the hit, and sharing an entity with it.
        let (linked, linked_seq) = distilled("rotate the panel token monthly");
        memories::link(&f.c, &linked, &hit, "relates_to", "t").unwrap();
        let (mentioned, mentioned_seq) = distilled("the staging host restarts nightly");
        f.c.execute(
            "INSERT INTO entities (id, name, created_at) VALUES ('E1', 'Easypanel', '2026-10-13T00:00:00.000Z')",
            [],
        )
        .unwrap();
        for id in [&hit, &mentioned] {
            f.c.execute(
                "INSERT INTO mentions (memory_id, entity_id) VALUES (?1, 'E1')",
                [id],
            )
            .unwrap();
        }
        let search = || {
            let out = f.search(&f.params("deploys"));
            assert_eq!(out.hits.len(), 1, "{:?}", out.hits);
            out
        };
        // (id, via, origin), sorted: two links may share a creation time.
        let related = || -> Vec<(String, String, Option<String>)> {
            let mut r: Vec<_> = search()
                .related
                .into_iter()
                .map(|r| (r.id, r.via, r.origin))
                .collect();
            r.sort();
            r
        };
        let judged = |seq: i64| {
            f.c.execute(
                "UPDATE memories SET judge_state = 'done' WHERE seq = ?1",
                [seq],
            )
            .unwrap();
        };
        let auto = Some("distill".to_string());
        let mut want = vec![(explicit.clone(), "relates_to".to_string(), None)];
        assert_eq!(related(), want);
        judged(linked_seq);
        want.push((linked.clone(), "relates_to".to_string(), auto.clone()));
        want.sort();
        assert_eq!(related(), want);
        judged(mentioned_seq);
        want.push((mentioned.clone(), "entity:Easypanel".to_string(), auto));
        want.sort();
        assert_eq!(related(), want);
        // The marks: `origin` in JSON and ` (auto)` in text, for the distilled ones only.
        let out = search();
        let json = serde_json::to_value(pack::pack_json(out.clone(), None, 10_000)).unwrap();
        let listed = json["related"].as_array().unwrap();
        assert_eq!(listed.len(), 3, "{json}");
        for r in listed {
            let distilled = r["id"] != explicit.as_str();
            assert_eq!(
                r.get("origin").and_then(|o| o.as_str()),
                distilled.then_some("distill"),
                "{r}"
            );
        }
        let (text, _) = pack::pack_text(&out, Some("app"), 1_500);
        for (id, marked) in [(&linked, true), (&mentioned, true), (&explicit, false)] {
            let line = text
                .lines()
                .find(|l| l.starts_with(&format!("- {id} ")))
                .unwrap_or_else(|| panic!("no related line for {id}:\n{text}"));
            assert_eq!(line.ends_with(" (auto)"), marked, "{text}");
        }
    }

    /// SP2 final M1: an explicit write of the exact text of a distilled memory the judge has
    /// not finished makes that memory explicit, so recall shows it at once, unmarked.
    #[test]
    fn an_explicit_copy_of_an_unjudged_distilled_memory_is_found_unmarked() {
        let f = fx();
        let text = "the billing worker retries webhooks five times";
        let (auto, _) = f.add_input(
            &f.app,
            memories::NewMemoryInput {
                content: text.into(),
                kind: Some(Kind::Fact),
                origin: Origin::Distill,
                ..Default::default()
            },
        );
        let p = f.params("billing worker webhooks");
        assert!(f.search(&p).hits.is_empty(), "unjudged: hidden");
        let mine = memories::prepare(
            memories::NewMemoryInput {
                content: text.into(),
                kind: Some(Kind::Fact),
                ..Default::default()
            },
            &f.app,
            "h".into(),
        )
        .unwrap();
        assert_eq!(
            memories::insert(&f.c, &mine).unwrap(),
            memories::InsertOutcome::Duplicate { id: auto.clone() }
        );
        let out = f.search(&p);
        let ids: Vec<&str> = out.hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, [auto.as_str()]);
        assert_eq!(out.hits[0].origin, None);
        let (text, _) = pack::pack_text(&out, Some("app"), 1_500);
        assert!(!text.contains("(auto)"), "{text}");
        let m = memories::get_many(&f.c, std::slice::from_ref(&auto)).unwrap();
        assert_eq!(m[0].origin, Origin::Agent);
    }

    // ------------------------------------------------------------------ relevance policy

    /// A unit vector of 8 dimensions whose cosine with `[1, 0, ...]` is `c`.
    fn at(c: f32) -> Vec<f32> {
        let mut v = vec![0.0; 8];
        v[0] = c;
        v[1] = (1.0 - c * c).sqrt();
        v
    }

    /// A store of memories with chosen vectors: `(text, vector in the index, vector stored)`.
    /// The query `[1, 0, ...]` shares no word with any text, so only the vector list finds them.
    struct Cos {
        _d: tempfile::TempDir,
        c: rusqlite::Connection,
        idx: VectorIndex,
        app: projects::ResolvedProject,
        other: projects::ResolvedProject,
    }

    impl Cos {
        fn new() -> Self {
            let f = fx();
            Cos {
                _d: f._d,
                c: f.c,
                idx: VectorIndex::for_model("test-model", 8).unwrap(),
                app: f.app,
                other: f.other,
            }
        }

        fn add(
            &self,
            p: &projects::ResolvedProject,
            text: &str,
            indexed: f32,
            stored: f32,
        ) -> String {
            let m = memories::prepare(
                memories::NewMemoryInput {
                    content: text.into(),
                    kind: Some(Kind::Fact),
                    ..Default::default()
                },
                p,
                "h".into(),
            )
            .unwrap();
            let memories::InsertOutcome::New { id, seq } = memories::insert(&self.c, &m).unwrap()
            else {
                panic!()
            };
            self.idx.upsert(VecKey::Memory(seq), &at(indexed)).unwrap();
            embeddings::put(&self.c, VecKey::Memory(seq), "test-model", &at(stored)).unwrap();
            id
        }

        fn ids(&self, query: &str, floor: f32, margin: f32, project: Option<&str>) -> Vec<String> {
            self.ids_sure(query, floor, None, margin, project)
        }

        fn ids_sure(
            &self,
            query: &str,
            floor: f32,
            sure: Option<f32>,
            margin: f32,
            project: Option<&str>,
        ) -> Vec<String> {
            let p = SearchParams {
                query: query.into(),
                project_filter_id: project.map(String::from),
                limit: 20,
                relevance_floor: floor,
                relevance_margin: margin,
                relevance_sure: sure,
                raw_min_results: 0,
                ..Default::default()
            };
            run_with_vector(
                &self.c,
                Some(&self.idx),
                Some(at(1.0)),
                &Weights::default(),
                &p,
                chrono::Utc::now(),
            )
            .unwrap()
            .hits
            .into_iter()
            .map(|h| h.id)
            .collect()
        }
    }

    /// F1 step 1: the floor compares the exact cosine of the stored f16 vector, not what the
    /// int8 index reports.
    #[test]
    fn the_floor_compares_the_exact_stored_cosine_not_the_index_estimate() {
        let t = Cos::new();
        let low_in_index = t.add(&t.app, "alpha one", 0.70, 0.85);
        let high_in_index = t.add(&t.app, "beta two", 0.95, 0.60);
        let found = t.ids("qzxv", 0.80, 0.0, None);
        assert_eq!(found, [low_in_index], "{found:?} (not {high_in_index})");
    }

    /// F1 step 2: a vector-only match far below the best one is dropped, a word match is not,
    /// and `0` turns the relative cut off.
    #[test]
    fn a_vector_match_far_below_the_best_is_not_relevant_but_a_word_match_stays() {
        let t = Cos::new();
        let best = t.add(&t.app, "alpha one", 0.90, 0.90);
        let near = t.add(&t.app, "beta two", 0.88, 0.88);
        let far = t.add(&t.app, "gamma three", 0.82, 0.82);
        let below_floor = t.add(&t.app, "delta four", 0.70, 0.70);
        assert_eq!(
            t.ids("qzxv", 0.79, 0.03, None),
            [best.clone(), near.clone()]
        );
        assert_eq!(
            t.ids("qzxv", 0.79, 0.0, None),
            [best.clone(), near.clone(), far.clone()],
            "no relative cut: only the floor decides"
        );
        assert!(!t.ids("qzxv", 0.79, 0.0, None).contains(&below_floor));
        // The same memories found by a word pass at any similarity, and still count towards the
        // best similarity of the query.
        let t = Cos::new();
        let best = t.add(&t.app, "needle alpha", 0.90, 0.90);
        let far_word = t.add(&t.app, "needle beta", 0.60, 0.60);
        let far = t.add(&t.app, "gamma three", 0.82, 0.82);
        let found = t.ids("needle", 0.79, 0.03, None);
        assert!(
            found.contains(&best) && found.contains(&far_word),
            "{found:?}"
        );
        assert!(!found.contains(&far), "{found:?}");
    }

    /// The best similarity is taken among the candidates that pass the filters: the best
    /// match of another project does not cut this project's matches.
    #[test]
    fn the_relative_cut_looks_at_the_best_match_that_passes_the_filters() {
        let t = Cos::new();
        let elsewhere = t.add(&t.other, "alpha elsewhere", 0.95, 0.95);
        let here = t.add(&t.app, "beta here", 0.84, 0.84);
        assert_eq!(
            t.ids("qzxv", 0.79, 0.03, None),
            [elsewhere],
            "everywhere, 0.84 is more than 0.03 below 0.95"
        );
        assert_eq!(t.ids("qzxv", 0.79, 0.03, Some(&t.app.id)), [here]);
    }

    /// F2: with the vector list out of the way, a date, a version, an IP address and a phone
    /// number written whole find the text that has them in both tiers, ahead of texts that
    /// hold the same numbers apart.
    #[test]
    fn exact_numbers_are_found_by_the_lexical_lists_alone() {
        let f = fx();
        let cases = [
            (
                "2026-10-14",
                "Rotate the signing key on 2026-10-14 after the incident review",
                "The 2026 plan lists 10 milestones owned by 14 people",
            ),
            (
                "081-234-5678",
                "The on-call phone for outages is 081-234-5678 and rings the duty engineer",
                "Ticket 081 has 234 comments and 5678 views",
            ),
            (
                "1.13.0",
                "The broker must be upgraded to 1.13.0 before the release freeze",
                "Broker 1 has 13 queues and 0 consumers",
            ),
            (
                "10.20.30.40",
                "The staging admin box answers only on 10.20.30.40 over the VPN",
                "Subnet 10 uses 20 hosts, 30 racks and 40 disks",
            ),
        ];
        let mut want = Vec::new();
        for (i, (query, exact, split)) in cases.iter().enumerate() {
            let (id, _) = f.add(&f.app, Kind::Fact, exact);
            f.add(&f.app, Kind::Note, split);
            f.chunk(&f.app, &format!("raw-exact-{i}"), exact);
            f.chunk(&f.app, &format!("raw-split-{i}"), split);
            want.push((query, id, exact));
        }
        for (query, id, exact) in want {
            for include_raw in [false, true] {
                let out = f.search(&SearchParams {
                    lists: Lists::LexicalOnly,
                    include_raw,
                    ..f.params(query)
                });
                assert_eq!(out.hits[0].id, id, "{query} (raw {include_raw})");
                if include_raw {
                    assert!(
                        out.hits
                            .iter()
                            .take(2)
                            .any(|h| h.tier == Tier::Raw && h.body.as_deref() == Some(exact)),
                        "{query}: the raw chunk with the whole number is in the top two: {:?}",
                        out.hits.iter().map(|h| &h.title).collect::<Vec<_>>()
                    );
                }
            }
        }
    }

    /// The sure floor admits whatever the margin says; below it the rescue floor and the margin
    /// both apply.
    #[test]
    fn a_sure_match_needs_no_margin_and_a_rescued_one_needs_both() {
        let t = Cos::new();
        let best = t.add(&t.app, "alpha one", 0.95, 0.95);
        let sure = t.add(&t.app, "beta two", 0.86, 0.86);
        let rescued = t.add(&t.app, "gamma three", 0.82, 0.82);
        let too_far = t.add(&t.app, "delta four", 0.81, 0.81);
        let below_rescue = t.add(&t.app, "epsilon five", 0.79, 0.79);
        // Margin 0.15 from the best 0.95 reaches 0.80; the rescue floor is 0.805.
        let found = t.ids_sure("qzxv", 0.805, Some(0.85), 0.15, None);
        assert_eq!(
            found,
            [best.clone(), sure.clone(), rescued.clone(), too_far.clone()]
        );
        assert!(!found.contains(&below_rescue));
        // A margin of 0.12 drops the 0.81 (0.95 - 0.12 = 0.83) but the 0.86 is sure.
        let found = t.ids_sure("qzxv", 0.805, Some(0.85), 0.12, None);
        assert_eq!(found, [best.clone(), sure.clone()]);
        // Without a sure floor the margin cuts the 0.86 too.
        let found = t.ids_sure("qzxv", 0.805, None, 0.05, None);
        assert_eq!(found, [best]);
    }

    /// I2: the raw tier keeps its own floor; the knowledge policy does not reach chunks.
    #[test]
    fn a_chunk_is_judged_by_the_chunk_floor_only() {
        let t = Cos::new();
        for (i, c) in [0.90f32, 0.84, 0.80].into_iter().enumerate() {
            sources::ingest(
                &t.c,
                &t.app,
                &sources::SourceInput {
                    uri: format!("s{i}"),
                    ..Default::default()
                },
                &[sources::ChunkInput {
                    ord: 0,
                    text: format!("zzz{i} filler"),
                    ..Default::default()
                }],
            )
            .unwrap();
            let seq: i64 =
                t.c.query_row(
                    "SELECT seq FROM chunks WHERE text = ?1",
                    [format!("zzz{i} filler")],
                    |r| r.get(0),
                )
                .unwrap();
            t.idx.upsert(VecKey::Chunk(seq), &at(c)).unwrap();
            embeddings::put(&t.c, VecKey::Chunk(seq), "test-model", &at(c)).unwrap();
        }
        let run_raw = |chunk_floor: Option<f32>| {
            let p = SearchParams {
                query: "qzxv".into(),
                limit: 20,
                include_raw: true,
                relevance_floor: 0.805,
                relevance_sure: Some(0.825),
                relevance_margin: 0.05,
                chunk_floor,
                raw_min_results: 0,
                ..Default::default()
            };
            run_with_vector(
                &t.c,
                Some(&t.idx),
                Some(at(1.0)),
                &Weights::default(),
                &p,
                chrono::Utc::now(),
            )
            .unwrap()
            .hits
            .len()
        };
        // 0.84 is 0.06 below the best chunk, beyond the margin of 0.05 that memories get:
        // chunks have no margin, so it is admitted; 0.80 is below the chunk floor.
        assert_eq!(
            run_raw(Some(CHUNK_RELEVANCE_FLOOR)),
            2,
            "0.90 and 0.84 are admitted, 0.80 is not"
        );
        assert_eq!(run_raw(Some(0.79)), 3);
    }

    /// Task 21: `(hits, near)` ids for a vector-only query with the default floors.
    fn hits_and_near(t: &Cos, band: f32, include_raw: bool) -> (Vec<String>, Vec<String>) {
        let p = SearchParams {
            query: "qzxv".into(),
            limit: 20,
            include_raw,
            relevance_floor: 0.805,
            relevance_sure: Some(0.825),
            relevance_margin: 0.015,
            chunk_floor: Some(CHUNK_RELEVANCE_FLOOR),
            raw_min_results: 0,
            near_band: band,
            near_limit: 20,
            ..Default::default()
        };
        let out = run_with_vector(
            &t.c,
            Some(&t.idx),
            Some(at(1.0)),
            &Weights::default(),
            &p,
            chrono::Utc::now(),
        )
        .unwrap();
        (
            out.hits.into_iter().map(|h| h.id).collect(),
            out.near.into_iter().map(|n| n.hit.id).collect(),
        )
    }

    /// Task 21: a memory that misses the rescue floor by at most the band is a near-floor
    /// candidate (apart from the hits), one that misses it by more is not, and with no band
    /// (fast mode) there are none.
    #[test]
    fn a_memory_just_below_the_rescue_floor_is_a_near_candidate_only_inside_the_band() {
        let t = Cos::new();
        let best = t.add(&t.app, "alpha one", 0.90, 0.90);
        // 0.01 below the rescue floor of 0.805, then 0.031 below it.
        let close = t.add(&t.app, "beta two", 0.795, 0.795);
        let far = t.add(&t.app, "gamma three", 0.774, 0.774);
        let (hits, near) = hits_and_near(&t, 0.03, false);
        assert_eq!(hits, std::slice::from_ref(&best));
        assert_eq!(near, [close], "0.031 below is not a candidate: {far}");
        let (hits, near) = hits_and_near(&t, 0.0, false);
        assert_eq!(hits, [best]);
        assert!(near.is_empty(), "no band, no candidates");
    }

    /// Task 21: the floor a candidate misses is the one that applies: the margin below the
    /// best match raises the rescue floor above 0.805, and a match between the rescue floor
    /// and the sure floor but outside the margin is near by its shortfall to that margin line.
    #[test]
    fn the_margin_line_is_the_floor_that_applies_to_a_memory_near_the_best_match() {
        let t = Cos::new();
        let best = t.add(&t.app, "alpha one", 0.83, 0.83);
        // The margin line is 0.83 - 0.015 = 0.815: 0.81 misses it by 0.005 (near), 0.78 by
        // 0.035 (not), though 0.78 is only 0.025 below the rescue floor of 0.805.
        let outside_margin = t.add(&t.app, "beta two", 0.81, 0.81);
        let _too_far = t.add(&t.app, "gamma three", 0.78, 0.78);
        let (hits, near) = hits_and_near(&t, 0.03, false);
        assert_eq!(hits, [best]);
        assert_eq!(near, [outside_margin]);
    }

    fn add_chunk(t: &Cos, name: &str, c: f32) -> String {
        sources::ingest(
            &t.c,
            &t.app,
            &sources::SourceInput {
                uri: name.into(),
                ..Default::default()
            },
            &[sources::ChunkInput {
                ord: 0,
                text: format!("{name} filler"),
                ..Default::default()
            }],
        )
        .unwrap();
        let (seq, id): (i64, String) =
            t.c.query_row(
                "SELECT seq, id FROM chunks WHERE text = ?1",
                [format!("{name} filler")],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        t.idx.upsert(VecKey::Chunk(seq), &at(c)).unwrap();
        embeddings::put(&t.c, VecKey::Chunk(seq), "test-model", &at(c)).unwrap();
        id
    }

    /// Task 21: the same for a raw chunk against its fixed floor of 0.82.
    #[test]
    fn a_chunk_just_below_the_chunk_floor_is_a_near_candidate_only_inside_the_band() {
        let t = Cos::new();
        let pass = add_chunk(&t, "zzza", 0.90);
        let close = add_chunk(&t, "zzzb", 0.81);
        let _far = add_chunk(&t, "zzzc", 0.788);
        let (hits, near) = hits_and_near(&t, 0.03, true);
        assert_eq!(hits, std::slice::from_ref(&pass));
        assert_eq!(near, [close], "0.032 below 0.82 is not a candidate");
        let (hits, near) = hits_and_near(&t, 0.0, true);
        assert_eq!(hits, [pass]);
        assert!(near.is_empty());
    }
}
