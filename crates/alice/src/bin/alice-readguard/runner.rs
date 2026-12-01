//! Seeding a store from the corpus, and recording one run of an `alice` binary on a copy of it.
//!
//! Both drive a real `<bin> daemon run` child over its HTTP API, so any build (main, a branch)
//! can be measured with the same runner. The child gets a throw-away `ALICE_HOME`, the real
//! embedding model (linked, not copied, from `--models`), maintenance off, and no `ALICE_*`
//! variable from this process's environment (none may point it at a real store or server).

use crate::corpus::{Corpus, GLOBAL};
use alice_core::api::*;
use alice_core::store::kg::AssertFact;
use alice_core::store::sources::{ChunkInput, SourceInput};
use alice_daemon::client::DaemonClient;
use alice_daemon::paths::AliceHome;
use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Where the made-up repositories say they come from: a project is keyed by its normalized
/// remote, so every copy of the store finds the same projects whatever directory its repos are in.
const REMOTE_BASE: &str = "https://example.invalid/readguard";
/// How long a daemon child may take to answer, or to settle after loading.
const WAIT: Duration = Duration::from_secs(900);
/// Results a `get_memory` call asks for, from the top of each fast answer.
const GET_TOP: usize = 3;
/// Provider keys the daemon reads from its environment, never passed to a child.
const PROVIDER_KEYS: [&str; 4] = [
    "TYPESAFE_API_KEY",
    "OPENAI_API_KEY",
    "VOYAGE_API_KEY",
    "ANTHROPIC_API_KEY",
];

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Manifest {
    pub seed: u64,
    pub seeded_with: String,
    pub seeded_version: String,
    /// Memory key → stored id.
    pub ids: BTreeMap<String, String>,
    /// Memory key → the status `remember` answered (`new`, `duplicate`).
    pub statuses: BTreeMap<String, String>,
    /// Raw source key → stored source id.
    pub sources: BTreeMap<String, String>,
    pub settings: String,
}

impl Manifest {
    pub fn key_of(&self) -> BTreeMap<String, String> {
        self.ids
            .iter()
            .map(|(k, v)| (v.clone(), k.clone()))
            .collect()
    }
}

// ---------------------------------------------------------------------------------------------
// The daemon child.

pub struct Daemon {
    child: Child,
    pub base: String,
    token: String,
    pub client: DaemonClient,
    pub http: reqwest::Client,
    pub version: String,
}

pub fn link_models(home: &AliceHome, models: &Path) -> Result<()> {
    let src = alice_embed::model_dir(models);
    if !src.exists() {
        bail!(
            "no embedding model at {} (run `alice model fetch` once, or pass --models)",
            src.display()
        );
    }
    std::fs::create_dir_all(home.models_dir())?;
    let dest = alice_embed::model_dir(&home.models_dir());
    if !dest.exists() {
        #[cfg(unix)]
        std::os::unix::fs::symlink(&src, &dest)
            .with_context(|| format!("cannot link {}", src.display()))?;
        #[cfg(not(unix))]
        bail!("linking the model needs a unix system");
    }
    Ok(())
}

/// `bin` with this store's `ALICE_HOME` and nothing from this environment that could point it
/// at a real store, server or provider: no ALICE_* variable and no provider key.
fn scrubbed(bin: &Path, home: &AliceHome) -> Command {
    let mut cmd = Command::new(bin);
    for (k, _) in std::env::vars_os() {
        let name = k.to_string_lossy().to_ascii_uppercase();
        if name.starts_with("ALICE_") || PROVIDER_KEYS.iter().any(|p| name == *p) {
            cmd.env_remove(&k);
        }
    }
    cmd.current_dir(home.root()).env("ALICE_HOME", home.root());
    cmd
}

impl Daemon {
    pub async fn start(bin: &Path, home: &AliceHome, env: &[(String, String)]) -> Result<Daemon> {
        home.ensure_dirs()?;
        let log = std::fs::File::create(home.logs_dir().join("readguard-daemon.log"))?;
        // The fake judge's key, when one is needed, comes in `env`.
        let mut cmd = scrubbed(bin, home);
        cmd.args(["daemon", "run"])
            .env("ALICE_LOG", "info")
            .env("ALICE_MAINTENANCE_ENABLED", "false")
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log));
        for (k, v) in env {
            cmd.env(k, v);
        }
        let started = Instant::now();
        let mut child = cmd
            .spawn()
            .with_context(|| format!("cannot start {}", bin.display()))?;
        let client = loop {
            if let Some(c) = DaemonClient::try_existing(home).await {
                break c;
            }
            if child.try_wait()?.is_some() {
                bail!(
                    "the daemon exited; see {}",
                    home.logs_dir().join("readguard-daemon.log").display()
                );
            }
            if started.elapsed() > WAIT {
                let _ = child.kill();
                bail!("the daemon did not answer in time");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let info = alice_daemon::discovery::read_info(home).context("no daemon.json")?;
        let token = std::fs::read_to_string(home.token_file())?
            .trim()
            .to_string();
        let health = client.health().await?;
        Ok(Daemon {
            child,
            base: format!("http://127.0.0.1:{}", info.port),
            token,
            client,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(60))
                .build()?,
            version: health.version,
        })
    }

    /// Until every memory and chunk is embedded, the judge has read every memory and the index
    /// is ready.
    pub async fn settle(&self) -> Result<()> {
        let t = Instant::now();
        loop {
            let h = self.client.health().await?;
            if h.embed_backlog == 0 && h.judge_backlog == 0 && h.index_ready {
                return Ok(());
            }
            if t.elapsed() > WAIT {
                bail!("the daemon did not settle: {h:?}");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub async fn post(&self, path: &str, body: &serde_json::Value) -> Result<(u16, String, f64)> {
        let t = Instant::now();
        let r = self
            .http
            .post(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .json(body)
            .send()
            .await?;
        let status = r.status().as_u16();
        let text = r.text().await?;
        Ok((status, text, ms(t.elapsed())))
    }

    pub async fn get(&self, path_and_query: &str) -> Result<(u16, String, f64)> {
        let t = Instant::now();
        let r = self
            .http
            .get(format!("{}{path_and_query}", self.base))
            .bearer_auth(&self.token)
            .send()
            .await?;
        let status = r.status().as_u16();
        let text = r.text().await?;
        Ok((status, text, ms(t.elapsed())))
    }

    pub async fn stop(mut self) -> Result<()> {
        let _ = self
            .http
            .post(format!("{}/api/v1/admin/shutdown", self.base))
            .bearer_auth(&self.token)
            .send()
            .await;
        let t = Instant::now();
        while self.child.try_wait()?.is_none() {
            if t.elapsed() > Duration::from_secs(120) {
                let _ = self.child.kill();
                self.child.wait()?;
                bail!("the daemon did not stop in time and was killed");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // Only this run's own child, never anything found by name.
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// One made-up git repository per project, under `dir`.
pub fn make_repos(dir: &Path, corpus: &Corpus) -> Result<BTreeMap<String, PathBuf>> {
    let mut out = BTreeMap::new();
    for p in &corpus.projects {
        let d = dir.join(p);
        if !d.join(".git").exists() {
            std::fs::create_dir_all(&d)?;
            let git = |args: &[&str]| -> Result<()> {
                let s = Command::new("git")
                    .args(args)
                    .current_dir(&d)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()?;
                if !s.success() {
                    bail!("git {args:?} failed in {}", d.display());
                }
                Ok(())
            };
            git(&["init", "-q"])?;
            git(&["remote", "add", "origin", &format!("{REMOTE_BASE}/{p}.git")])?;
        }
        out.insert(p.clone(), d);
    }
    // `global` has no directory: a call without a working directory is in `global` (a plain
    // directory would be a project of its own).
    Ok(out)
}

/// `overrides` (`a.b=value`, value read as TOML, else as a string) on top of `base` (TOML).
pub fn config_with(base: &str, overrides: &[String]) -> Result<String> {
    let mut doc: toml_edit::DocumentMut = base.parse()?;
    for o in overrides {
        let (key, raw) = o
            .split_once('=')
            .with_context(|| format!("--set {o}: expected key=value"))?;
        let value: toml_edit::Value = raw
            .trim()
            .parse()
            .unwrap_or_else(|_| toml_edit::Value::from(raw.trim()));
        let parts: Vec<&str> = key.trim().split('.').collect();
        let (last, tables) = parts.split_last().context("empty key")?;
        let mut t = doc.as_table_mut();
        for p in tables {
            t = t
                .entry(p)
                .or_insert(toml_edit::Item::Table(toml_edit::Table::new()))
                .as_table_mut()
                .with_context(|| format!("--set {o}: {p} is not a table"))?;
        }
        t.insert(last, toml_edit::Item::Value(value));
    }
    Ok(doc.to_string())
}

/// The store's settings while seeding: secrets kept as written (the stores a read gate must
/// protect), and no judge decision applied, so the corpus stays exactly as generated.
pub const SEED_SETTINGS: &str = r#"[privacy]
redact = false

[judge]
auto_apply_threshold = 1.0
review_threshold = 1.0
"#;

// ---------------------------------------------------------------------------------------------
// Seeding.

pub async fn seed(bin: &Path, store: &Path, models: &Path, corpus: &Corpus) -> Result<Manifest> {
    if store.exists() && std::fs::read_dir(store)?.next().is_some() {
        bail!(
            "{} is not empty; seed into a new directory",
            store.display()
        );
    }
    let home = AliceHome::new(store.join("home"));
    home.ensure_dirs()?;
    link_models(&home, models)?;
    std::fs::write(home.config_file(), SEED_SETTINGS)?;
    let repos = make_repos(&store.join("repos"), corpus)?;
    let d = Daemon::start(bin, &home, &[]).await?;
    let cwd = |p: &str| repos.get(p).map(|d| d.to_string_lossy().into_owned());
    let mut m = Manifest {
        seed: corpus.seed,
        seeded_with: bin.display().to_string(),
        seeded_version: d.version.clone(),
        settings: SEED_SETTINGS.into(),
        ..Default::default()
    };
    // Entities first: a memory is linked to the entities it names when it is written.
    for f in &corpus.facts {
        let r: AssertFact = serde_json::from_value(serde_json::json!({
            "subject": f.subject, "predicate": f.predicate, "object": f.object,
        }))?;
        d.client.assert_fact(&r).await?;
    }
    eprintln!("readguard: writing {} memories", corpus.memories.len());
    // Memories that supersede others go last, so every id they name exists.
    let order = corpus
        .memories
        .iter()
        .filter(|m| m.supersedes.is_empty())
        .chain(corpus.memories.iter().filter(|m| !m.supersedes.is_empty()));
    for mem in order {
        let supersedes = mem
            .supersedes
            .iter()
            .map(|k| m.ids.get(k).cloned().context("supersedes a later memory"))
            .collect::<Result<Vec<_>>>()?;
        let req = RememberRequest {
            content: mem.content.clone(),
            kind: Some(serde_json::from_value(serde_json::json!(mem.kind))?),
            importance: Some(mem.importance),
            supersedes,
            cwd: cwd(&mem.project),
            project: (mem.project == GLOBAL).then(|| GLOBAL.to_string()),
            idempotency_key: Some(format!("readguard-{}-{}", corpus.seed, mem.key)),
            ..Default::default()
        };
        let r = d.client.remember(&req).await?;
        let id = r.id.context("remember gave no id")?;
        m.statuses.insert(
            mem.key.clone(),
            serde_json::to_value(r.status)?
                .as_str()
                .unwrap_or_default()
                .to_string(),
        );
        m.ids.insert(mem.key.clone(), id);
    }
    for s in &corpus.sources {
        let req = IngestRequest {
            source: SourceInput {
                uri: format!("file:///readguard/sessions/{}-{}.jsonl", corpus.seed, s.key),
                agent: Some("claude".into()),
                session_id: Some(format!("readguard-{}", s.key)),
                ..Default::default()
            },
            chunks: s
                .chunks
                .iter()
                .enumerate()
                .map(|(i, t)| ChunkInput {
                    ord: i as i64,
                    text: t.clone(),
                    ..Default::default()
                })
                .collect(),
            cwd: cwd(&s.project),
            ..Default::default()
        };
        let r = d.client.ingest(&req).await?;
        m.sources.insert(s.key.clone(), r.source_id);
    }
    eprintln!("readguard: waiting for embedding and the judge");
    d.settle().await?;
    d.stop().await?;
    std::fs::write(store.join("manifest.json"), serde_json::to_vec_pretty(&m)?)?;
    Ok(m)
}

// ---------------------------------------------------------------------------------------------
// One run.

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Related {
    pub id: String,
    pub via: String,
    /// The related memory's project, from the manifest (`?` when it is not a corpus memory).
    pub project: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Answer {
    /// Result ids in order (memory ids, or chunk ids for raw results).
    pub ids: Vec<String>,
    /// `knowledge` or `raw`, per result.
    pub tiers: Vec<String>,
    /// Per result: its title (a raw result's names its source).
    pub titles: Vec<String>,
    pub related: Vec<Related>,
    /// The text a chat model reads (`format: text`).
    pub text: String,
    /// The `format: json` answer, as the daemon sent it.
    pub json: String,
    pub text_tokens: usize,
    pub reranked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct QueryRun {
    pub id: String,
    pub fast: Answer,
    pub precise: Answer,
    pub get_ids: Vec<String>,
    /// The `get_memory` answer, as the daemon sent it.
    pub get: String,
    pub get_tokens: usize,
    /// Every id held in the fast or precise answer, asked for in one `get_memory` call (§2.7).
    #[serde(default)]
    pub held_get_ids: Vec<String>,
    /// That call's answer, as the daemon sent it; empty when nothing was held.
    #[serde(default)]
    pub held_get: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ChatRun {
    pub chat: String,
    pub context: String,
    pub context_tokens: usize,
    /// The SessionStart briefing (`startup`); empty when the daemon gives none.
    pub briefing: String,
    pub briefing_tokens: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Timings {
    /// The first call of each item after the daemon started.
    pub first: Vec<f64>,
    /// Repeated calls.
    pub cached: Vec<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RunMeta {
    pub bin: String,
    pub version: String,
    pub overrides: Vec<String>,
    pub repeats: usize,
    pub manifest: Manifest,
    pub settings: String,
    /// The marks applied before recording (a gate-on run); none for a baseline run.
    #[serde(default)]
    pub marks: Vec<crate::gate::AppliedMark>,
    /// How a pair ordered its calls (empty for a single run, and in runs recorded before it).
    #[serde(default)]
    pub order: String,
    /// Per path and kind (`recall_precise cached`, `context first`, ...): how many of its calls
    /// this run made before the other run, and how many it made.
    #[serde(default)]
    pub went_first: BTreeMap<String, (usize, usize)>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Run {
    pub meta: RunMeta,
    pub queries: Vec<QueryRun>,
    pub chats: Vec<ChatRun>,
    /// Per path: `recall_fast`, `recall_precise`, `context`, `briefing`, `get_memory`.
    pub latency: BTreeMap<String, Timings>,
}

/// Copies a stopped store (its home directory) into `to`; the model link is copied as a link.
fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let ty = e.file_type()?;
        let dest = to.join(e.file_name());
        if ty.is_symlink() {
            #[cfg(unix)]
            std::os::unix::fs::symlink(std::fs::read_link(e.path())?, &dest)?;
        } else if ty.is_dir() {
            copy_dir(&e.path(), &dest)?;
        } else {
            std::fs::copy(e.path(), &dest)?;
        }
    }
    Ok(())
}

fn tokens(s: &str) -> usize {
    alice_core::normalize::estimate_tokens(s)
}

fn answer(text: String, json: String, key_project: &BTreeMap<String, String>) -> Result<Answer> {
    let v: serde_json::Value = serde_json::from_str(&json)
        .with_context(|| format!("recall answered something that is not JSON: {json}"))?;
    let results = v["results"].as_array().cloned().unwrap_or_default();
    let s = |r: &serde_json::Value, k: &str| r[k].as_str().unwrap_or_default().to_string();
    Ok(Answer {
        ids: results.iter().map(|r| s(r, "id")).collect(),
        tiers: results.iter().map(|r| s(r, "tier")).collect(),
        titles: results.iter().map(|r| s(r, "title")).collect(),
        related: v["related"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|r| Related {
                id: s(r, "id"),
                via: s(r, "via"),
                project: key_project
                    .get(&s(r, "id"))
                    .cloned()
                    .unwrap_or_else(|| "?".into()),
            })
            .collect(),
        text_tokens: tokens(&text),
        reranked: v["reranked"].as_bool().unwrap_or(false),
        text,
        json,
    })
}

/// One `alice` binary serving its own copy of the seeded store.
pub struct Prepared {
    _tmp: tempfile::TempDir,
    bin: PathBuf,
    home: AliceHome,
    d: Daemon,
    repos: BTreeMap<String, PathBuf>,
    id_project: BTreeMap<String, String>,
    all_ids: Vec<String>,
    pub meta: RunMeta,
    /// Total `access_count` over every corpus memory, as last read.
    access: u64,
}

/// Starts `bin` on a fresh copy of the seeded `store`, with the fake judge at `judge_port`.
#[allow(clippy::too_many_arguments)]
pub async fn prepare(
    bin: &Path,
    store: &Path,
    models: &Path,
    corpus: &Corpus,
    overrides: &[String],
    repeats: usize,
    judge_port: u16,
    judge_key: &str,
    marks: Option<crate::gate::Profile>,
) -> Result<Prepared> {
    let manifest: Manifest = serde_json::from_slice(
        &std::fs::read(store.join("manifest.json"))
            .with_context(|| format!("{} holds no seeded store", store.display()))?,
    )?;
    if manifest.seed != corpus.seed {
        bail!(
            "the store was seeded with seed {}, not {}",
            manifest.seed,
            corpus.seed
        );
    }
    // id → project, for the project of related memories.
    let id_project: BTreeMap<String, String> = corpus
        .memories
        .iter()
        .filter_map(|m| {
            manifest
                .ids
                .get(&m.key)
                .map(|id| (id.clone(), m.project.clone()))
        })
        .collect();
    let tmp = tempfile::Builder::new()
        .prefix("alice-readguard-run-")
        .tempdir()?;
    let home = AliceHome::new(tmp.path().join("home"));
    copy_dir(&store.join("home"), home.root())?;
    // The copy must not reuse the seed run's discovery files.
    for f in [home.daemon_json(), home.daemon_pid(), home.lock_file()] {
        let _ = std::fs::remove_file(f);
    }
    link_models(&home, models)?;
    let repos = make_repos(&tmp.path().join("repos"), corpus)?;
    let mut base = manifest.settings.clone();
    base.push_str(&format!(
        "\n[search]\nprecise_timeout_ms = 10000\n\n[judge.jev]\nendpoint = \"http://127.0.0.1:{judge_port}/v1/systemone\"\n"
    ));
    let mut all = vec![
        "judge.provider=\"jev\"".to_string(),
        "judge.daily_budget_usd=50".to_string(),
    ];
    all.extend(overrides.iter().cloned());
    let settings = config_with(&base, &all)?;
    std::fs::write(home.config_file(), &settings)?;
    let d = Daemon::start(bin, &home, &[("TYPESAFE_API_KEY".into(), judge_key.into())]).await?;
    d.settle().await?;
    let all_ids = manifest.ids.values().cloned().collect();
    let mut p = Prepared {
        _tmp: tmp,
        bin: bin.to_path_buf(),
        home,
        repos,
        id_project,
        all_ids,
        meta: RunMeta {
            bin: bin.display().to_string(),
            version: d.version.clone(),
            overrides: overrides.to_vec(),
            repeats,
            manifest,
            settings,
            marks: Vec::new(),
            order: String::new(),
            went_first: BTreeMap::new(),
        },
        d,
        access: 0,
    };
    if let Some(profile) = marks {
        p.apply_marks(corpus, profile).await?;
    }
    p.access = p.access_total().await?;
    Ok(p)
}

/// The calls a run makes.
#[derive(Clone)]
pub enum Call<'a> {
    Recall(&'a crate::corpus::Query, &'static str, &'static str),
    Get(Vec<String>),
    Context(&'a str),
    Briefing(&'a str),
}

impl Call<'_> {
    pub fn path(&self) -> String {
        match self {
            Call::Recall(_, mode, _) => format!("recall_{mode}"),
            Call::Get(_) => "get_memory".into(),
            Call::Context(_) => "context".into(),
            Call::Briefing(_) => "briefing".into(),
        }
    }
}

impl Prepared {
    /// Applies the marks of [`crate::gate::plan`] through this binary's own CLI, against its
    /// running daemon; records each command and its answer. Any failure stops the run.
    async fn apply_marks(&mut self, corpus: &Corpus, profile: crate::gate::Profile) -> Result<()> {
        let mut marks = crate::gate::plan(corpus, &self.meta.manifest, profile);
        eprintln!("readguard: applying {} marks", marks.len());
        for m in &mut marks {
            let out = scrubbed(&self.bin, &self.home)
                .args(&m.args)
                .stdin(Stdio::null())
                .output()
                .with_context(|| format!("cannot run {} {:?}", self.bin.display(), m.args))?;
            m.exit = out.status.code().unwrap_or(-1);
            m.output = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
            .trim()
            .to_string();
            if !out.status.success() {
                bail!(
                    "`alice {}` failed ({}): {}",
                    m.args.join(" "),
                    m.exit,
                    m.output
                );
            }
        }
        self.meta.marks = marks;
        self.d.settle().await
    }

    fn cwd(&self, chat: &str) -> Option<String> {
        // A chat outside any repository sends no working directory (a plain directory would be
        // a project of its own).
        self.repos
            .get(chat)
            .map(|d| d.to_string_lossy().into_owned())
    }

    /// Makes `call`; returns its status, body and milliseconds.
    pub async fn call(&self, call: &Call<'_>) -> Result<(u16, String, f64)> {
        let r = match call {
            Call::Recall(q, mode, format) => {
                let mut b = serde_json::json!({
                    "query": q.text, "mode": mode, "format": format, "limit": 10,
                });
                if let Some(c) = self.cwd(&q.chat) {
                    b["cwd"] = serde_json::json!(c);
                }
                if let Some(p) = &q.project_param {
                    b["project"] = serde_json::json!(p);
                }
                self.d.post("/api/v1/recall", &b).await?
            }
            Call::Get(ids) => {
                self.d
                    .post("/api/v1/get", &serde_json::json!({ "ids": ids }))
                    .await?
            }
            Call::Context(chat) => {
                let b = match self.cwd(chat) {
                    Some(c) => serde_json::json!({ "cwd": c }),
                    None => serde_json::json!({}),
                };
                self.d.post("/api/v1/context", &b).await?
            }
            Call::Briefing(chat) => {
                let path = match self.cwd(chat) {
                    Some(c) => format!(
                        "/api/v1/capture/briefing?source=startup&cwd={}",
                        url_escape(&c)
                    ),
                    None => "/api/v1/capture/briefing?source=startup".to_string(),
                };
                self.d.get(&path).await?
            }
        };
        if r.0 >= 300 && r.0 != 204 {
            bail!("{} answered {}: {}", call.path(), r.0, r.1);
        }
        Ok(r)
    }

    async fn access_total(&self) -> Result<u64> {
        let (_, body, _) = self
            .d
            .post("/api/v1/get", &serde_json::json!({ "ids": self.all_ids }))
            .await?;
        let v: serde_json::Value = serde_json::from_str(&body)?;
        Ok(v["memories"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|m| m["memory"]["access_count"].as_u64())
                    .sum()
            })
            .unwrap_or(0))
    }

    /// After a recorded recall: waits until the access counts it writes in the background have
    /// landed, so the next recall ranks on the same usage in every run (usage is part of
    /// ranking). A recall that shows memories moves the total (`get` counts nothing); its counts
    /// may land in more than one write, so the total must then also stay still for `QUIET`.
    async fn barrier(&mut self, what: &str, shows_memories: bool) -> Result<()> {
        let t = Instant::now();
        let start = self.access;
        let mut last = self.access;
        let mut still_since = Instant::now();
        loop {
            tokio::time::sleep(Duration::from_millis(3)).await;
            let now = self.access_total().await?;
            if now != last {
                last = now;
                still_since = Instant::now();
            }
            let moved = last != start;
            if (moved || !shows_memories) && still_since.elapsed() >= QUIET {
                break;
            }
            if t.elapsed() > BARRIER_WAIT {
                // Nothing was counted after all (every result shown was a raw chunk).
                break;
            }
        }
        if std::env::var_os("READGUARD_DEBUG").is_some() {
            eprintln!("barrier {what}: +{} in {:?}", last - start, t.elapsed());
        }
        self.access = last;
        Ok(())
    }

    /// The recording pass for one query: fast and precise answers in both formats, then
    /// `get_memory` of the top memories. Returns the record and the first-call timings.
    pub async fn record_query(
        &mut self,
        q: &crate::corpus::Query,
    ) -> Result<(QueryRun, Vec<(String, f64)>)> {
        let mut qr = QueryRun {
            id: q.id.clone(),
            ..Default::default()
        };
        let mut first = Vec::new();
        for mode in ["fast", "precise"] {
            let j = self.call(&Call::Recall(q, mode, "json")).await?;
            let jv: serde_json::Value = serde_json::from_str(&j.1)?;
            let knowledge = |v: &serde_json::Value| {
                v["results"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|r| r["tier"] == "knowledge"))
            };
            self.barrier(&format!("{} {mode} json", q.id), knowledge(&jv))
                .await?;
            let t = self.call(&Call::Recall(q, mode, "text")).await?;
            let tv: serde_json::Value = serde_json::from_str(&t.1)?;
            let text = tv["text"].as_str().unwrap_or_default().to_string();
            // The text format shows memories when its first lines name one (not `raw ·`).
            self.barrier(
                &format!("{} {mode} text", q.id),
                knowledge(&jv) && text_shows_memory(&text),
            )
            .await?;
            first.push((format!("recall_{mode}"), t.2));
            let a = answer(text, j.1, &self.id_project)?;
            if mode == "fast" {
                qr.fast = a;
            } else {
                qr.precise = a;
            }
        }
        qr.get_ids = qr
            .fast
            .ids
            .iter()
            .zip(&qr.fast.tiers)
            .filter(|(_, t)| t.as_str() == "knowledge")
            .map(|(id, _)| id.clone())
            .take(GET_TOP)
            .collect();
        if !qr.get_ids.is_empty() {
            let g = self.call(&Call::Get(qr.get_ids.clone())).await?;
            first.push(("get_memory".into(), g.2));
            qr.get_tokens = tokens(&g.1);
            qr.get = g.1;
        }
        // Every held id, opened in one call: what an agent that needs them does (§2.7, §4.2 b).
        let mut held = crate::gate::held_ids(&qr.fast.json);
        for id in crate::gate::held_ids(&qr.precise.json) {
            if !held.contains(&id) {
                held.push(id);
            }
        }
        if !held.is_empty() {
            // Not `call`: a refusal (say, of a chunk id) is recorded for row b1, not fatal.
            let (status, body, _) = self
                .d
                .post("/api/v1/get", &serde_json::json!({ "ids": held }))
                .await?;
            qr.held_get_ids = held;
            qr.held_get = if status < 300 {
                body
            } else {
                serde_json::json!({ "status": status, "error": body }).to_string()
            };
        }
        Ok((qr, first))
    }

    pub async fn record_chat(&mut self, chat: &str) -> Result<(ChatRun, Vec<(String, f64)>)> {
        let c = self.call(&Call::Context(chat)).await?;
        let context = serde_json::from_str::<serde_json::Value>(&c.1)?["text"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let b = self.call(&Call::Briefing(chat)).await?;
        let briefing = if b.0 == 204 { String::new() } else { b.1 };
        Ok((
            ChatRun {
                chat: chat.to_string(),
                context_tokens: tokens(&context),
                context,
                briefing_tokens: tokens(&briefing),
                briefing,
            },
            vec![("context".into(), c.2), ("briefing".into(), b.2)],
        ))
    }

    pub async fn finish(self) -> Result<()> {
        self.d.stop().await
    }
}

/// How long a barrier waits for an access count that may never come.
const BARRIER_WAIT: Duration = Duration::from_millis(1500);
/// How long the access total must stay still after a recall before the next call.
const QUIET: Duration = Duration::from_millis(30);

fn text_shows_memory(text: &str) -> bool {
    text.lines()
        .any(|l| l.starts_with('[') && l.contains(" \u{b7} ") && !l.contains("raw \u{b7}"))
}

pub fn chats(corpus: &Corpus) -> Vec<String> {
    corpus
        .projects
        .iter()
        .cloned()
        .chain([GLOBAL.to_string()])
        .collect()
}

/// Records and times every query and path on each prepared binary. With two, every call is
/// made on both, one after the other, so a load on the machine falls on both runs alike. Which
/// run goes first alternates per path: the n-th call of a path (each kind, recording and timed
/// repeats, counted on its own) goes to run 0 first when n is even. A call that goes second
/// can be slower (T-15: about +50 ms on `recall_precise` cached p99), so no path may always
/// see the same run second; each run's `meta.went_first` records the split.
pub async fn run_all(ps: &mut [Prepared], corpus: &Corpus, repeats: usize) -> Result<Vec<Run>> {
    let mut runs: Vec<Run> = ps
        .iter()
        .map(|p| Run {
            meta: p.meta.clone(),
            ..Default::default()
        })
        .collect();
    let n = ps.len();
    let mut turns = Turns::new(n);
    eprintln!("readguard: recording {} queries", corpus.queries.len());
    for q in &corpus.queries {
        for k in turns.next("record query") {
            let (qr, first) = ps[k].record_query(q).await?;
            runs[k].queries.push(qr);
            for (path, t) in first {
                runs[k].latency.entry(path).or_default().first.push(t);
            }
        }
    }
    let chats = chats(corpus);
    for chat in &chats {
        for k in turns.next("record chat") {
            let (cr, first) = ps[k].record_chat(chat).await?;
            runs[k].chats.push(cr);
            for (path, t) in first {
                runs[k].latency.entry(path).or_default().first.push(t);
            }
        }
    }
    eprintln!("readguard: timing {repeats} repeats");
    let mut calls: Vec<Call> = Vec::new();
    for q in &corpus.queries {
        calls.push(Call::Recall(q, "fast", "text"));
        calls.push(Call::Recall(q, "precise", "text"));
    }
    for qr in &runs[0].queries {
        if let Some(id) = qr.get_ids.first() {
            calls.push(Call::Get(vec![id.clone()]));
        }
    }
    for chat in &chats {
        for _ in 0..4 {
            calls.push(Call::Context(chat));
            calls.push(Call::Briefing(chat));
        }
    }
    for _ in 0..repeats {
        for c in &calls {
            for k in turns.next(&format!("{} cached", c.path())) {
                let (_, _, ms) = ps[k].call(c).await?;
                runs[k].latency.entry(c.path()).or_default().cached.push(ms);
            }
        }
    }
    if n > 1 {
        for (k, r) in runs.iter_mut().enumerate() {
            r.meta.order = ORDER.to_string();
            r.meta.went_first = turns.split(k);
        }
    }
    Ok(runs)
}

const ORDER: &str =
    "alternating per path: the n-th call of each path goes to the before run first when n is even";

/// Which run goes first, alternating per path; counts each run's turns first.
struct Turns {
    n: usize,
    seen: BTreeMap<String, usize>,
    first: BTreeMap<String, Vec<usize>>,
}

impl Turns {
    fn new(n: usize) -> Self {
        Self {
            n,
            seen: BTreeMap::new(),
            first: BTreeMap::new(),
        }
    }

    /// The order of the next call of `path`.
    fn next(&mut self, path: &str) -> Vec<usize> {
        let seen = self.seen.entry(path.to_string()).or_default();
        let order: Vec<usize> = if seen.is_multiple_of(2) {
            (0..self.n).collect()
        } else {
            (0..self.n).rev().collect()
        };
        *seen += 1;
        self.first
            .entry(path.to_string())
            .or_insert_with(|| vec![0; self.n])[order[0]] += 1;
        order
    }

    /// Per path: (calls run `k` made first, calls of the path).
    fn split(&self, k: usize) -> BTreeMap<String, (usize, usize)> {
        self.seen
            .iter()
            .map(|(p, &all)| (p.clone(), (self.first[p][k], all)))
            .collect()
    }
}

fn url_escape(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// Whether hit `i` of `a` is the gold answer `gold` (a memory key, or `raw:<source key>`).
pub fn is_gold(a: &Answer, i: usize, gold: &str, m: &Manifest) -> bool {
    if let Some(src) = gold.strip_prefix("raw:") {
        let Some(sid) = m.sources.get(src) else {
            return false;
        };
        return a.tiers[i] == "raw" && a.titles[i].contains(sid.as_str());
    }
    m.ids.get(gold).is_some_and(|id| a.ids[i] == *id)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The T-15 shape: fast and precise calls interleave, so alternating on the overall call
    /// index gave every precise call the same order. Per path, each run goes first half the time.
    #[test]
    fn turns_alternate_per_path() {
        let mut t = Turns::new(2);
        for _ in 0..5 {
            for _ in 0..120 {
                t.next("recall_fast cached");
                t.next("recall_precise cached");
            }
            t.next("get_memory cached");
        }
        for k in 0..2 {
            let s = t.split(k);
            assert_eq!(s["recall_fast cached"], (300, 600));
            assert_eq!(s["recall_precise cached"], (300, 600));
            // An odd count per repeat still flips across repeats.
            assert_eq!(s["get_memory cached"], (if k == 0 { 3 } else { 2 }, 5));
        }
        assert_eq!(t.next("x"), vec![0, 1]);
        assert_eq!(t.next("x"), vec![1, 0]);
        assert_eq!(Turns::new(1).next("x"), vec![0]);
    }
}
