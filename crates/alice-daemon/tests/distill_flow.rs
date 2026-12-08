//! The distill worker (SP2 Task 12; spec §6.2, §6.4–§6.7, §8.4): captured sessions become
//! judged memories in the background, behind the Jev judge, the cloud gate, a breaker and the
//! distillation share of the budget.
//!
//! Every test runs a local daemon (`Service`, no HTTP unless the route is the subject) with its
//! own scripted Jev transport, [`DistillScript`]: it answers each distillation question (`c<n>`)
//! from a phrase → option map (all the probability on that option) and every other question
//! (the judge's own) with a neutral answer, unless a test scripts a relation between memories
//! that hold the same phrase ([`DistillScript::relate`]); it counts its calls, and can be
//! switched to answer 500 or to be unreachable. Nothing touches the network. Transcripts are written inline, line by
//! line, and uploaded through `Service::capture_transcript` with a `cwd` naming the project.

use alice_core::api::*;
use alice_core::embed::{Embedder, FakeEmbedder};
use alice_core::judge::jev::{HttpReply, JevTransport, TransportError};
use alice_core::model::Author;
use alice_core::store::memories::{MemoryUpdate, UpdateAction};
use alice_daemon::doctor::{Check, CheckStatus, daemon_checks};
use alice_daemon::paths::AliceHome;
use alice_daemon::service::{Service, ServiceOptions};
use axum::body::Bytes;
use parking_lot::Mutex;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// A test key, split inside its prefix so no scanner takes it for a real one.
const KEY: &str = concat!("ts_", "live_distill_flow_key_0001");
/// Jev judges and distils.
const JEV: &str = "[judge]\nprovider = \"jev\"\n\n[distill]\nprovider = \"jev\"\n";

// ---- The scripted transport ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outage {
    None,
    /// Distillation requests are answered with 500 (and retried by the client).
    Status500,
    /// Distillation requests cannot reach Jev.
    Unreachable,
}

struct DistillScript {
    /// `(phrase, option)`: a distillation question whose text holds `phrase` is answered with
    /// `option`; any other with `ephemeral`.
    answers: Vec<(&'static str, &'static str)>,
    outage: Mutex<Outage>,
    /// How long a distillation request takes to answer.
    delay: Mutex<Duration>,
    /// Distillation requests answered (with a 200).
    answered: AtomicUsize,
    calls: AtomicUsize,
    distill_calls: AtomicUsize,
    /// The question texts of every distillation request, one list per request.
    questions: Mutex<Vec<Vec<String>>>,
    /// Every request body received (the judge's and distillation's).
    bodies: Mutex<Vec<String>>,
    /// The probability of a distillation answer's option (1.0); the rest goes to `ephemeral`.
    top: Mutex<f64>,
    /// `(phrase, relation, p)`: the judge's comparison of a new memory with an existing one
    /// that both hold `phrase` is answered with `relation` at `p`, the rest on `unrelated`.
    relations: Mutex<Vec<(&'static str, &'static str, f64)>>,
    /// The judge's requests are answered with 503 (distillation's are not).
    judge_down: std::sync::atomic::AtomicBool,
    /// `(phrase, p)`: the probability of the option for a passage that holds `phrase`, in place
    /// of `top`.
    p_of: Mutex<Vec<(&'static str, f64)>>,
}

fn is_distill_question(id: &str) -> bool {
    id.len() > 1 && id.starts_with('c') && id[1..].chars().all(|c| c.is_ascii_digit())
}

impl DistillScript {
    fn new(answers: &[(&'static str, &'static str)]) -> Arc<Self> {
        Arc::new(Self {
            answers: answers.to_vec(),
            outage: Mutex::new(Outage::None),
            delay: Mutex::new(Duration::ZERO),
            answered: AtomicUsize::new(0),
            calls: AtomicUsize::new(0),
            distill_calls: AtomicUsize::new(0),
            questions: Mutex::new(Vec::new()),
            bodies: Mutex::new(Vec::new()),
            top: Mutex::new(1.0),
            relations: Mutex::new(Vec::new()),
            judge_down: std::sync::atomic::AtomicBool::new(false),
            p_of: Mutex::new(Vec::new()),
        })
    }

    /// The judge compares a new memory with an existing one that both hold `phrase`: they are
    /// `relation` (`duplicate`, `updates`, `contradicts`).
    fn relate(&self, phrase: &'static str, relation: &'static str) {
        self.relate_p(phrase, relation, 1.0);
    }

    /// [`DistillScript::relate`] at probability `p`, the rest on `unrelated` (a judge in the
    /// band between `judge.review_threshold` and `judge.auto_apply_threshold`).
    fn relate_p(&self, phrase: &'static str, relation: &'static str, p: f64) {
        self.relations.lock().push((phrase, relation, p));
    }

    /// The scripted relation and its probability for the judge's question `qid` (`fwd_<k>` or
    /// `rev_<k>`) of a comparison whose state is `state`: the one whose phrase both the new
    /// memory and existing memory `k` hold, as the reversed question words it.
    fn relation(&self, qid: &str, state: &str) -> Option<(&'static str, f64)> {
        let (k, reversed) = match (qid.strip_prefix("fwd_"), qid.strip_prefix("rev_")) {
            (Some(k), _) => (k, false),
            (_, Some(k)) => (k, true),
            _ => return None,
        };
        let mut blocks = state.split("Existing memory ");
        let new = blocks.next()?;
        let existing =
            blocks.find(|b| b.strip_prefix(k).is_some_and(|rest| rest.starts_with(" (")))?;
        let (relation, p) = self
            .relations
            .lock()
            .iter()
            .find(|(phrase, _, _)| new.contains(phrase) && existing.contains(phrase))
            .map(|(_, r, p)| (*r, *p))?;
        Some((
            if reversed && relation == "updates" {
                "outdated_by"
            } else {
                relation
            },
            p,
        ))
    }

    fn set_outage(&self, o: Outage) {
        *self.outage.lock() = o;
    }

    /// The judge's requests fail (503) while `down`.
    fn set_judge_down(&self, down: bool) {
        self.judge_down.store(down, Ordering::SeqCst);
    }

    /// Every request posted (the judge's and distillation's, retries included).
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// Distillation requests answered with a 200.
    fn answered(&self) -> usize {
        self.answered.load(Ordering::SeqCst)
    }

    /// Distillation requests posted, retries included.
    fn distill_calls(&self) -> usize {
        self.distill_calls.load(Ordering::SeqCst)
    }

    /// Whether any request received so far holds `needle`.
    fn received(&self, needle: &str) -> bool {
        self.bodies.lock().iter().any(|b| b.contains(needle))
    }

    /// Every distillation question asked so far.
    fn questions(&self) -> Vec<String> {
        self.questions.lock().iter().flatten().cloned().collect()
    }
}

impl JevTransport for DistillScript {
    fn post(
        &self,
        _endpoint: &str,
        key: &str,
        body: &[u8],
        _timeout: Duration,
    ) -> Result<HttpReply, TransportError> {
        assert_eq!(key, KEY, "the configured key is the one sent");
        self.calls.fetch_add(1, Ordering::SeqCst);
        let req: serde_json::Value = serde_json::from_slice(body).unwrap();
        self.bodies
            .lock()
            .push(String::from_utf8_lossy(body).into_owned());
        let questions = req["questions"].as_object().unwrap().clone();
        if questions.keys().any(|k| is_distill_question(k)) {
            self.distill_calls.fetch_add(1, Ordering::SeqCst);
            let delay = *self.delay.lock();
            std::thread::sleep(delay);
            self.questions.lock().push(
                questions
                    .values()
                    .map(|q| q["instructions"].as_str().unwrap_or_default().to_string())
                    .collect(),
            );
            match *self.outage.lock() {
                Outage::Status500 => {
                    return Ok(HttpReply {
                        status: 500,
                        body: b"{}".to_vec(),
                        retry_after: Some(Duration::ZERO),
                    });
                }
                Outage::Unreachable => {
                    return Err(TransportError::Connect("the scripted outage".into()));
                }
                Outage::None => {}
            }
        } else if self.judge_down.load(Ordering::SeqCst) {
            return Ok(HttpReply {
                status: 503,
                body: b"{}".to_vec(),
                retry_after: None,
            });
        }
        let mut answers = serde_json::Map::new();
        for (qid, q) in &questions {
            let options: Vec<String> = q["criteria"].as_object().unwrap().keys().cloned().collect();
            let offered = |o: &str| options.iter().any(|x| x == o);
            let text = q["instructions"].as_str().unwrap_or_default();
            // The probability of a scripted relation (all of it unless the test says).
            let mut related = None;
            let choice: String = if is_distill_question(qid) {
                let want = self
                    .answers
                    .iter()
                    .find(|(phrase, _)| text.contains(phrase))
                    .map_or("ephemeral", |(_, o)| *o);
                if offered(want) { want } else { "ephemeral" }.to_string()
            } else if let Some((r, p)) = self
                .relation(qid, req["state"].as_str().unwrap_or_default())
                .filter(|(r, _)| offered(r))
            {
                related = Some(p);
                r.to_string()
            } else {
                // The judge's own questions: nothing to act on.
                ["unrelated", "none", "note", "global"]
                    .into_iter()
                    .find(|o| offered(o))
                    .map_or_else(|| options[0].clone(), str::to_string)
            };
            let top = if is_distill_question(qid) && choice != "ephemeral" {
                self.p_of
                    .lock()
                    .iter()
                    .find(|(phrase, _)| text.contains(phrase))
                    .map_or(*self.top.lock(), |(_, p)| *p)
            } else {
                related.unwrap_or(1.0)
            };
            // Where the rest of the probability goes.
            let rest = if is_distill_question(qid) {
                "ephemeral"
            } else {
                "unrelated"
            };
            let probs: serde_json::Map<String, serde_json::Value> = options
                .iter()
                .map(|o| {
                    let p = if *o == choice {
                        top
                    } else if o == rest {
                        1.0 - top
                    } else {
                        0.0
                    };
                    (o.clone(), json!(p))
                })
                .collect();
            answers.insert(
                qid.clone(),
                json!({"type": "choice", "choice": choice, "confidence": top, "probabilities": probs}),
            );
        }
        let resp = json!({"model": "jev-1.13.0", "answers": answers,
            "usage": {"input_tokens": 500, "output_tokens": 2}});
        if questions.keys().any(|k| is_distill_question(k)) {
            self.answered.fetch_add(1, Ordering::SeqCst);
        }
        Ok(HttpReply {
            status: 200,
            body: serde_json::to_vec(&resp).unwrap(),
            retry_after: None,
        })
    }
}

// ---- The daemon ----

#[derive(Clone)]
struct Opts {
    config: &'static str,
    key: bool,
    idle: Option<Duration>,
    /// A server tenant: sessions name their project by a hint, not a working directory.
    tenant: bool,
    /// How long a memory the judge failed on first waits (the daemon's default otherwise).
    judge_retry_base: Option<Duration>,
}

impl Opts {
    fn jev() -> Self {
        Opts {
            config: JEV,
            key: true,
            idle: None,
            tenant: false,
            judge_retry_base: None,
        }
    }
}

/// A local daemon in `<dir>/home`; projects are folders `<dir>/<slug>`.
struct Daemon {
    dir: tempfile::TempDir,
    svc: Arc<Service>,
    script: Arc<DistillScript>,
    opts: Opts,
}

fn start_service(home: &Path, script: &Arc<DistillScript>, o: &Opts) -> Arc<Service> {
    let key = o.key;
    Service::start(
        AliceHome::new(home.to_path_buf()),
        &|| Ok(Arc::new(FakeEmbedder::new(384)) as Arc<dyn Embedder>),
        ServiceOptions {
            secret_env: Some(Arc::new(move |v: &str| {
                (key && v == "TYPESAFE_API_KEY").then(|| KEY.to_string())
            })),
            settings_env: Some(Vec::new()),
            settings_poll: Duration::from_millis(50),
            jev_transport: Some(script.clone()),
            distill_tick: Duration::from_millis(100),
            distill_idle_override: o.idle,
            tenant: o.tenant,
            judge_retry_every: Duration::from_millis(200),
            // The local capture worker (Task 6b) runs beside the distill worker on a local
            // daemon; uploaded sources have no transcript path, so its sweep leaves them alone.
            capture_settle: Duration::from_millis(50),
            capture_sweep_every: Duration::from_millis(100),
            judge_retry_base: o
                .judge_retry_base
                .unwrap_or(alice_core::store::judge::RETRY_BASE),
            ..Default::default()
        },
    )
    .unwrap()
}

impl Daemon {
    fn start(o: Opts, script: Arc<DistillScript>) -> Daemon {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(AliceHome::new(home.clone()).config_file(), o.config).unwrap();
        let svc = start_service(&home, &script, &o);
        Daemon {
            dir,
            svc,
            script,
            opts: o,
        }
    }

    /// Replaces `config.toml` and waits until the daemon holds `check` (a loosening takes three
    /// polls of 50 ms).
    async fn write_config(
        &self,
        text: &str,
        check: impl Fn(&alice_core::settings::Settings) -> bool,
    ) {
        std::fs::write(self.svc.home().config_file(), text).unwrap();
        until("the daemon reads the new settings", || {
            check(&self.svc.settings())
        })
        .await;
    }

    /// The working tree of project `slug` (created on first use).
    fn repo(&self, slug: &str) -> PathBuf {
        let p = self.dir.path().join(slug);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn db(&self) -> rusqlite::Connection {
        alice_core::store::open_reader(&self.svc.home().db()).unwrap()
    }

    /// Stops the daemon (as a crash between two writes would leave it), runs `sql` on its
    /// database, and starts it again with the same transport.
    async fn restart_with(&mut self, sql: &str) {
        let svc = self.svc.clone();
        tokio::task::spawn_blocking(move || svc.shutdown())
            .await
            .unwrap();
        {
            let c = rusqlite::Connection::open(self.svc.home().db()).unwrap();
            c.execute_batch(sql).unwrap();
        }
        let home = self.dir.path().join("home");
        self.svc = start_service(&home, &self.script, &self.opts);
    }

    /// Uploads `t` from `offset` for session `session` of project `slug`.
    async fn send(
        &self,
        slug: &str,
        session: &str,
        t: &Transcript,
        offset: u64,
        event: &str,
    ) -> TranscriptAnswer {
        self.send_q(
            TranscriptQuery {
                agent: "claude-code".into(),
                session: session.into(),
                offset,
                event: event.into(),
                cwd: (!self.opts.tenant).then(|| self.repo(slug).to_string_lossy().into_owned()),
                project_header: self.opts.tenant.then(|| slug.to_string()),
                ..Default::default()
            },
            &t.bytes[offset as usize..],
        )
        .await
    }

    async fn send_q(&self, q: TranscriptQuery, bytes: &[u8]) -> TranscriptAnswer {
        match self
            .svc
            .capture_transcript(q, Bytes::copy_from_slice(bytes))
            .await
            .unwrap()
        {
            Ok(a) => a,
            Err(cursor) => panic!("the upload was refused as behind the cursor {cursor}"),
        }
    }

    fn state(&self, uri: &str) -> SourceState {
        self.db()
            .query_row(
                "SELECT c.source_id, c.distill_state, c.distill_ord, c.next_ord, c.distill_attempts,
                        c.distill_next_try_at, c.ended, c.byte_offset
                 FROM capture_state c JOIN sources s ON s.id = c.source_id WHERE s.uri = ?1",
                [uri],
                |r| {
                    Ok(SourceState {
                        source_id: r.get(0)?,
                        state: r.get(1)?,
                        distill_ord: r.get(2)?,
                        next_ord: r.get(3)?,
                        attempts: r.get(4)?,
                        next_try_at: r.get(5)?,
                        ended: r.get(6)?,
                        byte_offset: r.get(7)?,
                    })
                },
            )
            .unwrap_or_else(|e| panic!("no capture state for {uri}: {e}"))
    }

    /// Whether `uri` has a capture state yet.
    fn has_state(&self, uri: &str) -> bool {
        self.db()
            .query_row(
                "SELECT count(*) FROM capture_state c JOIN sources s ON s.id = c.source_id
                 WHERE s.uri = ?1",
                [uri],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
            > 0
    }

    /// Writes `t` as session `session`'s transcript file, beside the home, for the local
    /// capture worker to read.
    fn write_transcript(&self, session: &str, t: &Transcript) -> PathBuf {
        let path = self.dir.path().join(format!("{session}.jsonl"));
        std::fs::write(&path, &t.bytes).unwrap();
        path
    }

    /// What `alice hook <event>` sends for a Claude Code session of project `slug` whose
    /// transcript is `path`: the local worker reads the file later.
    async fn notify(&self, slug: &str, session: &str, path: &Path, event: &str) {
        self.svc
            .capture_notify(CaptureNotify {
                agent: "claude-code".into(),
                event: event.into(),
                session_id: session.into(),
                transcript_path: path.to_string_lossy().into_owned(),
                cwd: Some(self.repo(slug).to_string_lossy().into_owned()),
                ..Default::default()
            })
            .await
            .unwrap();
    }

    fn distilled(&self) -> Vec<Distilled> {
        let c = self.db();
        let mut st = c
            .prepare(
                "SELECT m.id, m.kind, m.importance, m.title, m.body, m.author_agent,
                        m.author_session, m.judge_state, m.status, p.slug
                 FROM memories m JOIN projects p ON p.id = m.project_id
                 WHERE m.origin = 'distill' ORDER BY m.seq",
            )
            .unwrap();
        st.query_map([], |r| {
            Ok(Distilled {
                id: r.get(0)?,
                kind: r.get(1)?,
                importance: r.get(2)?,
                title: r.get(3)?,
                body: r.get(4)?,
                agent: r.get(5)?,
                session: r.get(6)?,
                judge_state: r.get(7)?,
                status: r.get(8)?,
                project: r.get(9)?,
            })
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    /// The chunk ids recorded as `memory`'s provenance, sorted.
    fn provenance(&self, memory: &str) -> Vec<String> {
        let c = self.db();
        let mut st = c
            .prepare("SELECT chunk_id FROM provenance WHERE memory_id = ?1 ORDER BY chunk_id")
            .unwrap();
        st.query_map([memory], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    /// The ids of the chunks of `uri` whose text holds `needle`, sorted.
    fn chunks_with(&self, uri: &str, needle: &str) -> Vec<String> {
        let c = self.db();
        let mut st = c
            .prepare(
                "SELECT ch.id, ch.text FROM chunks ch JOIN sources s ON s.id = ch.source_id
                 WHERE s.uri = ?1 ORDER BY ch.id",
            )
            .unwrap();
        st.query_map([uri], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .filter(|(_, text)| text.contains(needle))
        .map(|(id, _)| id)
        .collect()
    }

    async fn distill_check(&self) -> Check {
        let checks = daemon_checks(&self.svc).await.unwrap();
        checks
            .into_iter()
            .find(|c| c.name == "distill")
            .expect("the doctor has a distill line")
    }

    async fn capture_health(&self) -> CaptureHealth {
        *self
            .svc
            .health()
            .await
            .unwrap()
            .capture
            .expect("capture ran, so health has its line")
    }

    fn shutdown(&self) {
        self.svc.shutdown();
    }
}

#[derive(Debug)]
#[allow(dead_code)] // every field is read by some test
struct SourceState {
    source_id: String,
    state: String,
    distill_ord: i64,
    next_ord: i64,
    attempts: i64,
    next_try_at: Option<String>,
    ended: bool,
    byte_offset: i64,
}

#[derive(Debug)]
#[allow(dead_code)]
struct Distilled {
    id: String,
    kind: String,
    importance: i64,
    title: String,
    body: String,
    agent: Option<String>,
    session: Option<String>,
    judge_state: String,
    status: String,
    project: String,
}

fn uri(session: &str) -> String {
    format!("claude-code:session:{session}")
}

/// Waits until `cond` holds.
async fn until(what: &str, mut cond: impl FnMut() -> bool) {
    let t = Instant::now();
    while !cond() {
        assert!(t.elapsed() < Duration::from_secs(30), "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Lets the worker run a few of its 100 ms rounds.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(600)).await;
}

// ---- Transcripts ----

/// A Claude Code transcript, written line by line. Timestamps advance one second per line.
#[derive(Default, Clone)]
struct Transcript {
    bytes: Vec<u8>,
    clock: u64,
    /// A subagent's own file: every line is a sidechain carrying this `agentId`.
    agent_id: Option<String>,
}

impl Transcript {
    fn subagent(agent_id: &str) -> Self {
        Transcript {
            agent_id: Some(agent_id.into()),
            ..Default::default()
        }
    }

    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn line(&mut self, mut v: serde_json::Value) -> &mut Self {
        self.clock += 1;
        let c = self.clock;
        v["timestamp"] = json!(format!(
            "2026-10-16T{:02}:{:02}:{:02}.000Z",
            (c / 3600) % 24,
            (c / 60) % 60,
            c % 60
        ));
        v["isSidechain"] = json!(self.agent_id.is_some());
        if let Some(a) = &self.agent_id {
            v["agentId"] = json!(a);
        }
        self.bytes.extend(serde_json::to_vec(&v).unwrap());
        self.bytes.push(b'\n');
        self
    }

    fn prompt(&mut self, uuid: &str, text: &str) -> &mut Self {
        self.line(json!({"type": "user", "uuid": uuid,
            "message": {"role": "user", "content": text}}))
    }

    fn reply(&mut self, uuid: &str, text: &str) -> &mut Self {
        self.line(json!({"type": "assistant", "uuid": uuid,
            "message": {"id": format!("msg-{uuid}"), "type": "message", "role": "assistant",
                        "content": [{"type": "text", "text": text}], "stop_reason": "end_turn"}}))
    }

    fn tool(
        &mut self,
        uuid: &str,
        tool_id: &str,
        name: &str,
        input: serde_json::Value,
    ) -> &mut Self {
        self.line(json!({"type": "assistant", "uuid": uuid,
            "message": {"id": format!("msg-{uuid}"), "role": "assistant", "content": [
                {"type": "tool_use", "id": tool_id, "name": name, "input": input}],
                "stop_reason": "tool_use"}}))
    }

    fn tool_result(&mut self, uuid: &str, tool_id: &str, output: &str) -> &mut Self {
        self.line(json!({"type": "user", "uuid": uuid,
            "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": tool_id, "content": output}]}}))
    }
}

const DECISION_PROMPT: &str = "Which package manager should the workspace use for its builds?";
const DECISION: &str = "We decided to use pnpm workspaces for every package, because npm hoisting broke the lockfile twice last week and pnpm keeps the dependency tree strict.";
const BUGFIX_PROMPT: &str =
    "The lease renewal test fails on CI again, can you find out why it breaks?";
const BUGFIX: &str = "Found the bug: the lease renewal test failed because the clock mock was never reset between cases, so the expiry check read a stale time. I fixed it by resetting the mock in the shared setup hook.";

/// What the scripted Jev says about the passages above.
const ANSWERS: &[(&str, &str)] = &[
    ("decided to use pnpm workspaces", "decision"),
    ("clock mock was never reset", "bugfix"),
    ("Never run the schema migration", "warning"),
    ("The cache service listens on port", "fact"),
    ("Where things stand:", "handoff"),
    ("always answer in British English", "preference_user"),
];

const HANDOFF: &str = "Where things stand: the cache settings are written down in deploy/cache.toml, and next we move the nightly restart to 04:00 UTC.";

/// A session (ids prefixed `s`) with a decision and a bugfix, one turn each.
fn decision_and_bugfix(s: &str) -> Transcript {
    let mut t = Transcript::default();
    t.prompt(&format!("{s}-p1"), DECISION_PROMPT)
        .reply(&format!("{s}-a1"), DECISION)
        .prompt(&format!("{s}-p2"), BUGFIX_PROMPT)
        .reply(&format!("{s}-a2"), BUGFIX);
    t
}

/// A one-turn session holding a single passage Jev keeps (the decision).
fn one_decision(s: &str) -> Transcript {
    let mut t = Transcript::default();
    t.prompt(&format!("{s}-p1"), DECISION_PROMPT)
        .reply(&format!("{s}-a1"), DECISION);
    t
}

// ---- The tests the plan names ----

/// Spec §6.2–§6.5: a session that ends is distilled once: one Jev call, a memory per kept
/// passage with its kind, `origin = distill`, the source's agent and session as the author,
/// `distill.importance`, and the exact chunks as provenance; the cursor moves to the end and
/// the memories are found once the judge has seen them.
#[tokio::test(flavor = "multi_thread")]
async fn an_ended_session_is_distilled_into_judged_memories() {
    let d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    let t = decision_and_bugfix("s1");
    let a = d.send("shop", "s1", &t, 0, "session-end").await;
    assert_eq!(a.turns_stored, 2);

    until("the session is distilled", || {
        d.state(&uri("s1")).state == "done"
    })
    .await;
    let st = d.state(&uri("s1"));
    assert_eq!(st.distill_ord, st.next_ord, "the cursor is at the end");
    assert_eq!(st.attempts, 0);
    assert_eq!(d.script.distill_calls(), 1, "one request for the run");

    let mems = d.distilled();
    assert_eq!(mems.len(), 2, "{mems:?}");
    let decision = mems
        .iter()
        .find(|m| m.kind == "decision")
        .expect("a decision");
    let bugfix = mems.iter().find(|m| m.kind == "bugfix").expect("a bugfix");
    for m in [decision, bugfix] {
        assert_eq!(m.importance, 2, "distill.importance");
        assert_eq!(m.agent.as_deref(), Some("claude-code"));
        assert_eq!(m.session.as_deref(), Some("s1"));
        assert_eq!(m.project, "shop");
    }
    assert!(
        decision.body.contains("pnpm workspaces"),
        "{}",
        decision.body
    );
    assert!(
        decision
            .body
            .ends_with(&format!("\n\nContext: {DECISION_PROMPT}")),
        "a conclusion carries its prompt: {}",
        decision.body
    );
    assert!(bugfix.body.contains("clock mock was never reset"));
    assert_eq!(
        d.provenance(&decision.id),
        d.chunks_with(&uri("s1"), "decided to use pnpm workspaces")
    );
    assert_eq!(
        d.provenance(&bugfix.id),
        d.chunks_with(&uri("s1"), "clock mock was never reset")
    );
    assert_ne!(d.provenance(&decision.id), d.provenance(&bugfix.id));

    // The judge sees them (spec §6.6); then recall finds them.
    until("the judge has seen both", || {
        d.distilled().iter().all(|m| m.judge_state == "done")
    })
    .await;
    assert!(d.distilled().iter().all(|m| m.status == "active"));
    let r = d
        .svc
        .recall(RecallRequest {
            query: "pnpm workspaces lockfile hoisting".into(),
            project: Some("shop".into()),
            mode: Some(RecallMode::Fast),
            format: OutputFormat::Json,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        r.results.iter().any(|h| h.id == decision.id),
        "recall finds the distilled decision: {:?}",
        r.results
    );

    let h = d.capture_health().await;
    assert_eq!(h.distill_state, "ready");
    assert_eq!(h.distilled_24h, 2);
    assert_eq!(h.distill_due, 0);
    let stats = d.svc.stats().await.unwrap();
    assert_eq!(stats.distilled_today, 2);
    assert!(stats.distill_cost_today_usd > 0.0);
    let line = d.distill_check().await;
    assert_eq!(line.status, CheckStatus::Ok, "{line:?}");
    assert!(line.detail.contains("jev, 2 distilled today"), "{line:?}");
    let status = d.svc.capture_status().await.unwrap();
    assert_eq!(status.distill_state, "ready");
    assert_eq!(
        status
            .sessions
            .iter()
            .find(|s| s.uri == uri("s1"))
            .unwrap()
            .distill_state,
        "done"
    );
    d.shutdown();
}

/// Spec §6.2, R14: without the Jev judge nothing is distilled (the judge is what removes
/// doubles): the source waits, nothing is sent, and the doctor names the fix.
#[tokio::test(flavor = "multi_thread")]
async fn distillation_waits_for_the_jev_judge() {
    let d = Daemon::start(
        Opts {
            config: "[judge]\nprovider = \"heuristic\"\n\n[distill]\nprovider = \"jev\"\n",
            ..Opts::jev()
        },
        DistillScript::new(ANSWERS),
    );
    let t = decision_and_bugfix("w1");
    d.send("shop", "w1", &t, 0, "session-end").await;
    until("the source waits for the judge", || {
        d.state(&uri("w1")).state == "waiting_judge"
    })
    .await;
    settle().await;
    assert_eq!(d.state(&uri("w1")).state, "waiting_judge");
    assert_eq!(d.script.calls(), 0, "nothing is sent");
    assert!(d.distilled().is_empty());
    let h = d.capture_health().await;
    assert_eq!(h.distill_state, "waiting_judge");
    let line = d.distill_check().await;
    assert_eq!(line.status, CheckStatus::Warn, "{line:?}");
    assert!(
        line.line().contains("alice config set judge.provider jev"),
        "{}",
        line.line()
    );

    // Jev becomes the judge: the waiting source goes on by itself.
    d.write_config(JEV, |s| {
        s.judge.provider == alice_core::settings::JudgeProvider::Jev
    })
    .await;
    until("the waiting session is distilled", || {
        d.state(&uri("w1")).state == "done"
    })
    .await;
    assert_eq!(d.distilled().len(), 2);
    assert_eq!(d.capture_health().await.distill_state, "ready");
    d.shutdown();
}

/// Spec §6.7: a project the cloud policy keeps at home is never sent; its source says why.
#[tokio::test(flavor = "multi_thread")]
async fn a_cloud_denied_project_is_never_sent() {
    let config = "[judge]\nprovider = \"jev\"\n\n[distill]\nprovider = \"jev\"\n\n[privacy]\ncloud_denied_projects = [\"work\"]\n";
    let d = Daemon::start(
        Opts {
            config,
            ..Opts::jev()
        },
        DistillScript::new(ANSWERS),
    );
    let t = decision_and_bugfix("cd1");
    let a = d.send("work", "cd1", &t, 0, "session-end").await;
    assert_eq!(a.turns_stored, 2, "raw capture goes on");
    until("the source is skipped for the cloud", || {
        d.state(&uri("cd1")).state == "skipped_cloud"
    })
    .await;
    settle().await;
    assert_eq!(d.script.distill_calls(), 0, "no distillation request");
    assert_eq!(
        d.script.calls(),
        0,
        "nothing at all is sent for the project"
    );
    assert!(d.distilled().is_empty());
    let st = d.state(&uri("cd1"));
    assert!(
        st.next_try_at.is_some(),
        "the policy is asked again later: {st:?}"
    );

    // The policy allows the project again: the source is distilled at the next check.
    d.write_config(JEV, |s| s.privacy.cloud_denied_projects.is_empty())
        .await;
    until("the allowed session is distilled", || {
        d.state(&uri("cd1")).state == "done"
    })
    .await;
    assert_eq!(d.script.distill_calls(), 1);
    assert_eq!(d.distilled().len(), 2);
    d.shutdown();
}

/// Spec §6.7: three failed runs in a row open the breaker; a fourth source is not sent while
/// it is open, and raw capture never waits on it.
#[tokio::test(flavor = "multi_thread")]
async fn three_failures_open_the_breaker() {
    let d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    d.script.set_outage(Outage::Status500);
    for s in ["b1", "b2", "b3"] {
        let t = one_decision(s);
        d.send("shop", s, &t, 0, "session-end").await;
    }
    until("three runs failed", || {
        ["b1", "b2", "b3"]
            .iter()
            .all(|s| d.state(&uri(s)).attempts == 1)
    })
    .await;
    // One try and three retries each.
    assert_eq!(d.script.distill_calls(), 12);
    for s in ["b1", "b2", "b3"] {
        let st = d.state(&uri(s));
        assert_eq!(st.state, "due", "a failure waits and tries again: {st:?}");
        assert!(st.next_try_at.is_some(), "with a back-off: {st:?}");
    }
    let h = d.capture_health().await;
    assert_eq!(h.distill_state, "breaker_open");
    let line = d.distill_check().await;
    assert_eq!(line.status, CheckStatus::Warn);
    assert!(
        line.line()
            .contains("Jev failed 3 times; it is tried again at"),
        "{}",
        line.line()
    );

    // A fourth source: due, not sent until the breaker's time.
    let mut t = one_decision("b4");
    let first = d.send("shop", "b4", &t, 0, "stop").await;
    assert_eq!(first.turns_stored, 1, "raw capture goes on");
    let off = t.len();
    t.prompt(
        "b4-p2",
        "And one more question about the build cache settings?",
    )
    .reply(
        "b4-a2",
        "The cache directory is cleared on every release build.",
    );
    let a = d.send("shop", "b4", &t, off, "session-end").await;
    assert_eq!(
        a.turns_stored, 1,
        "raw capture goes on while the breaker is open"
    );
    until("the fourth source is put off", || {
        d.state(&uri("b4")).next_try_at.is_some()
    })
    .await;
    settle().await;
    let st = d.state(&uri("b4"));
    assert_eq!(st.state, "due");
    assert_eq!(
        st.attempts, 0,
        "a source the breaker holds back has not failed"
    );
    let at = chrono::DateTime::parse_from_rfc3339(st.next_try_at.as_deref().unwrap()).unwrap();
    assert!(
        at > chrono::Utc::now() + chrono::Duration::minutes(10),
        "it waits for the breaker (15 minutes): {st:?}"
    );
    assert_eq!(
        d.script.distill_calls(),
        12,
        "the fourth source is not sent"
    );
    d.shutdown();
}

/// Spec §6.7: an unreachable Jev is a failure like a 500 (sent once: nothing reached Jev, so
/// the client does not retry). Three of them open the breaker.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_jev_counts_toward_the_breaker() {
    let d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    d.script.set_outage(Outage::Unreachable);
    for s in ["u1", "u2", "u3"] {
        let t = one_decision(s);
        d.send("shop", s, &t, 0, "session-end").await;
    }
    until("three runs failed", || {
        ["u1", "u2", "u3"]
            .iter()
            .all(|s| d.state(&uri(s)).attempts == 1)
    })
    .await;
    assert_eq!(d.script.distill_calls(), 3, "one request each, no retry");
    assert_eq!(d.capture_health().await.distill_state, "breaker_open");
    // Jev is back, but the breaker holds until its time.
    d.script.set_outage(Outage::None);
    let t = one_decision("u4");
    d.send("shop", "u4", &t, 0, "session-end").await;
    until("the fourth source is put off", || {
        d.state(&uri("u4")).next_try_at.is_some()
    })
    .await;
    assert_eq!(d.script.distill_calls(), 3);
    assert!(d.distilled().is_empty());
    d.shutdown();
}

/// Spec §6.7: when distillation's share of the day's budget is used up, the source waits for
/// the next UTC day; that is not a failure, and nothing is sent.
#[tokio::test(flavor = "multi_thread")]
async fn the_share_used_up_waits_for_tomorrow() {
    let config = "[judge]\nprovider = \"jev\"\ndaily_budget_usd = 0.001\n\n[distill]\nprovider = \"jev\"\nbudget_share = 0.05\n";
    let d = Daemon::start(
        Opts {
            config,
            ..Opts::jev()
        },
        DistillScript::new(ANSWERS),
    );
    let t = decision_and_bugfix("bu1");
    d.send("shop", "bu1", &t, 0, "session-end").await;
    until("the source waits for its budget", || {
        d.state(&uri("bu1")).state == "waiting_budget"
    })
    .await;
    let st = d.state(&uri("bu1"));
    let tomorrow = (chrono::Utc::now().date_naive() + chrono::Duration::days(1))
        .format("%Y-%m-%dT00:00:00.000Z")
        .to_string();
    assert_eq!(st.next_try_at.as_deref(), Some(tomorrow.as_str()));
    assert_eq!(st.attempts, 0, "not a failure");
    assert_eq!(d.script.distill_calls(), 0, "nothing is sent");
    let h = d.capture_health().await;
    assert_eq!(h.distill_state, "waiting_budget");
    let line = d.distill_check().await;
    assert_eq!(line.status, CheckStatus::Warn);
    let text = line.line();
    assert!(
        text.contains("today's distillation share is used up")
            && text.contains("raise distill.budget_share or judge.daily_budget_usd"),
        "{text}"
    );
    assert!(
        !text.contains("judge's daily budget is used up"),
        "our own words, not the judge error's: {text}"
    );

    // A raised share lets it go on the same day.
    d.write_config(
        "[judge]\nprovider = \"jev\"\ndaily_budget_usd = 0.001\n\n[distill]\nprovider = \"jev\"\nbudget_share = 1.0\n",
        |s| s.distill.budget_share == 1.0,
    )
    .await;
    until("the session is distilled after the raise", || {
        d.state(&uri("bu1")).state == "done"
    })
    .await;
    assert_eq!(d.script.distill_calls(), 1);
    assert_eq!(d.distilled().len(), 2);
    d.shutdown();
}

/// Spec §6.5: a crash between the memories and the cursor repeats the run, and the repeat
/// stores nothing twice: the request is answered from the cache and every memory comes back
/// as a duplicate through its idempotency key.
#[tokio::test(flavor = "multi_thread")]
async fn a_rerun_after_a_crash_stores_nothing_twice() {
    let mut d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    let t = decision_and_bugfix("cr1");
    d.send("shop", "cr1", &t, 0, "session-end").await;
    until("the first run", || d.state(&uri("cr1")).state == "done").await;
    let before: Vec<String> = d.distilled().into_iter().map(|m| m.id).collect();
    assert_eq!(before.len(), 2);
    assert_eq!(d.script.distill_calls(), 1);

    // The cursor never moved (as after a crash right after the memories were written). One of
    // the memories was trashed meanwhile: its text alone would no longer stop a second copy.
    d.restart_with(
        "UPDATE capture_state SET distill_ord = 0, distill_state = 'due', distill_next_try_at = NULL;
         UPDATE memories SET status = 'trashed' WHERE origin = 'distill' AND kind = 'decision';",
    )
    .await;
    until("the run is repeated", || {
        d.svc.distill_runs().iter().any(|r| r.uri == uri("cr1"))
    })
    .await;
    let run = d
        .svc
        .distill_runs()
        .into_iter()
        .find(|r| r.uri == uri("cr1"))
        .unwrap();
    assert_eq!(run.state, "done", "{run:?}");
    assert_eq!((run.stored, run.duplicates), (0, 2), "{run:?}");
    assert_eq!(
        d.script.distill_calls(),
        1,
        "the answer came from the cache"
    );
    let after: Vec<String> = d.distilled().into_iter().map(|m| m.id).collect();
    assert_eq!(after, before, "nothing is stored twice");
    assert!(
        d.distilled()
            .iter()
            .any(|m| m.kind == "decision" && m.status == "trashed"),
        "a trashed memory is not brought back"
    );
    let st = d.state(&uri("cr1"));
    assert_eq!((st.state.as_str(), st.distill_ord), ("done", st.next_ord));
    d.shutdown();
}

/// Spec §6.3: a passage that says what the agent already saved in the session is filtered
/// before Jev is asked: no question about it, and no second memory.
#[tokio::test(flavor = "multi_thread")]
async fn a_memory_the_agent_saved_is_not_stored_again() {
    let d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    // The agent saved it during the session.
    let saved = d
        .svc
        .remember(RememberRequest {
            content: "The owner prefers pnpm to npm in this repository.".into(),
            title: Some("Use pnpm, not npm".into()),
            kind: Some(alice_core::model::Kind::Preference),
            cwd: Some(d.repo("shop").to_string_lossy().into_owned()),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut t = Transcript::default();
    t.prompt("sv-p1", "Use pnpm, not npm please")
        .tool(
            "sv-a1",
            "tu_mem",
            "mcp__alice__remember",
            json!({"title": "Use pnpm, not npm", "content": "The owner prefers pnpm to npm in this repository.", "kind": "preference"}),
        )
        .tool_result("sv-r1", "tu_mem", "saved")
        .reply("sv-a1b", "Saved.")
        .prompt("sv-p2", "Is it safe to run the migration on a Friday afternoon?")
        .reply(
            "sv-a2",
            "Never run the schema migration on a Friday afternoon: the backup job locks the tables until midnight and the deploy then times out.",
        );
    d.send("shop", "sv1", &t, 0, "session-end").await;
    until("the session is distilled", || {
        d.state(&uri("sv1")).state == "done"
    })
    .await;

    let asked = d.script.questions();
    assert!(!asked.is_empty(), "the other passage was asked about");
    assert!(
        asked.iter().all(|q| !q.contains("pnpm")),
        "no question about what was saved: {asked:?}"
    );
    let mems = d.distilled();
    assert_eq!(mems.len(), 1, "{mems:?}");
    assert_eq!(mems[0].kind, "warning");
    let c = d.db();
    let pnpm: i64 = c
        .query_row(
            "SELECT count(*) FROM memories WHERE title LIKE '%pnpm%' OR body LIKE '%pnpm%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(pnpm, 1, "only the agent's own memory ({:?})", saved.id);
    d.shutdown();
}

/// Spec §4.4, §8.3: a backfilled session is not distilled by any trigger, and `alice capture
/// distill <session>` (the route it calls) makes it due.
#[tokio::test(flavor = "multi_thread")]
async fn a_backfilled_session_is_not_distilled_unless_asked() {
    let mut d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    let mut t = one_decision("bf1");
    d.send("shop", "bf1", &t, 0, "stop").await;
    // As a backfill registers it (Task 18b).
    d.restart_with("UPDATE capture_state SET distill_state = 'skipped_backfill'")
        .await;
    // More of the file caught up by a sweep, then a session end with nothing new: neither is the
    // session going on live (review I1), so it stays backfilled.
    let off = t.len();
    t.prompt("bf1-p2", BUGFIX_PROMPT).reply("bf1-a2", BUGFIX);
    d.send("shop", "bf1", &t, off, "sweep").await;
    d.send("shop", "bf1", &t, t.len(), "session-end").await;
    settle().await;
    assert_eq!(d.state(&uri("bf1")).state, "skipped_backfill");
    assert!(d.state(&uri("bf1")).ended);
    assert_eq!(d.script.distill_calls(), 0);

    // Unknown ids are refused by name.
    let err = d
        .svc
        .capture_distill_now("no-such-session")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no-such-session"), "{err}");

    // The route `alice capture distill bf1` calls.
    alice_daemon::install_tls();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let token = "t".repeat(64);
    let cancel = tokio_util::sync::CancellationToken::new();
    let app = alice_daemon::http::router(d.svc.clone(), token.clone(), port, cancel.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let url = format!("http://127.0.0.1:{port}/api/v1/capture/distill");
    let http = reqwest::Client::new();
    let unauthorised = http
        .post(&url)
        .json(&json!({"session_id": "bf1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorised.status(), 401, "behind the token");
    let r = http
        .post(&url)
        .bearer_auth(&token)
        .json(&json!({"session_id": "bf1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: serde_json::Value = r.json().await.unwrap();
    assert_eq!(body["due"], json!([uri("bf1")]), "{body}");
    let missing = http
        .post(&url)
        .bearer_auth(&token)
        .json(&json!({"source_id": "nope"}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);

    until("the asked-for session is distilled", || {
        d.state(&uri("bf1")).state == "done"
    })
    .await;
    let kinds: Vec<String> = d.distilled().into_iter().map(|m| m.kind).collect();
    assert_eq!(kinds, ["decision", "bugfix"]);
    cancel.cancel();
    d.shutdown();
}

/// Task 18b review, I1 and M8: a session `alice capture backfill` registered, with its subagent,
/// is left alone by the quiet trigger. When it goes on live (`claude --resume` appends to the
/// same file, and its hooks fire), only what is captured from then on is distilled: one run,
/// with neither the backfilled turns nor the backfilled subagent's report.
#[tokio::test(flavor = "multi_thread")]
async fn a_backfilled_session_that_goes_on_live_distills_only_the_live_turns() {
    let d = Daemon::start(
        Opts {
            idle: Some(Duration::from_millis(400)),
            ..Opts::jev()
        },
        DistillScript::new(ANSWERS),
    );
    let mut t = one_decision("rl1");
    let path = d.write_transcript("rl1", &t);
    let mut sub = Transcript::subagent("w1");
    sub.prompt("rl1-w1-p1", "Find how the cache service is configured.")
        .reply(
            "rl1-w1-a1",
            "The cache service listens on port 6380 and keeps its data in /var/lib/cache; the config file is deploy/cache.toml and the service restarts nightly at 03:00 UTC.",
        );
    let sub_path = d.dir.path().join("rl1/subagents/agent-w1.jsonl");
    std::fs::create_dir_all(sub_path.parent().unwrap()).unwrap();
    std::fs::write(&sub_path, &sub.bytes).unwrap();
    // Old files, as `alice capture backfill` finds them.
    age(&path, Duration::from_secs(3 * 24 * 3600));
    age(&sub_path, Duration::from_secs(3 * 24 * 3600));
    let backfill = |agent: Option<(&str, &Path)>| CaptureNotify {
        agent: "claude-code".into(),
        event: "backfill".into(),
        session_id: "rl1".into(),
        transcript_path: path.to_string_lossy().into_owned(),
        cwd: Some(d.repo("shop").to_string_lossy().into_owned()),
        agent_id: agent.map(|(id, _)| id.to_string()),
        agent_transcript_path: agent.map(|(_, p)| p.to_string_lossy().into_owned()),
        ..Default::default()
    };
    d.svc.capture_notify(backfill(None)).await.unwrap();
    until("the session is backfilled", || {
        d.has_state(&uri("rl1")) && d.state(&uri("rl1")).byte_offset == t.len() as i64
    })
    .await;
    d.svc
        .capture_notify(backfill(Some(("w1", &sub_path))))
        .await
        .unwrap();
    let sub_uri = format!("{}:agent:w1", uri("rl1"));
    until("its subagent is backfilled", || {
        d.has_state(&sub_uri) && d.state(&sub_uri).byte_offset == sub.len() as i64
    })
    .await;
    // Quiet for longer than `idle_minutes` (400 ms here), and captured just now.
    settle().await;
    settle().await;
    assert_eq!(d.state(&uri("rl1")).state, "skipped_backfill");
    assert_eq!(d.state(&sub_uri).state, "skipped_backfill");
    assert_eq!(d.script.distill_calls(), 0, "the quiet trigger leaves it");

    // The session is resumed: a new turn, then its hooks' session end.
    t.prompt("rl1-p2", BUGFIX_PROMPT).reply("rl1-a2", BUGFIX);
    std::fs::write(&path, &t.bytes).unwrap();
    d.notify("shop", "rl1", &path, "session-end").await;
    until("the live part is distilled", || {
        d.state(&uri("rl1")).state == "done"
    })
    .await;
    let kinds: Vec<String> = d.distilled().into_iter().map(|m| m.kind).collect();
    assert_eq!(kinds, ["bugfix"], "the live turn only");
    assert_eq!(d.script.distill_calls(), 1, "one run");
    assert!(
        !d.script.received("pnpm workspaces") && !d.script.received("port 6380"),
        "neither the backfilled turn nor the backfilled subagent was sent"
    );
    let st = d.state(&uri("rl1"));
    assert_eq!(st.distill_ord, st.next_ord);
    let sub_st = d.state(&sub_uri);
    assert_eq!(sub_st.distill_ord, sub_st.next_ord);
    d.shutdown();
}

/// Spec §6.2: a session quiet for `distill.idle_minutes` that holds undistilled turns is
/// distilled while it is still open.
#[tokio::test(flavor = "multi_thread")]
async fn the_quiet_trigger_distills_an_open_session() {
    let d = Daemon::start(
        Opts {
            idle: Some(Duration::from_millis(400)),
            ..Opts::jev()
        },
        DistillScript::new(ANSWERS),
    );
    let mut t = decision_and_bugfix("q1");
    t.prompt("q1-p3", "Where do we stand with the cache work right now?")
        .reply("q1-a3", HANDOFF);
    d.send("shop", "q1", &t, 0, "stop").await;
    until("the quiet session is distilled", || {
        d.state(&uri("q1")).state == "done"
    })
    .await;
    let st = d.state(&uri("q1"));
    assert!(!st.ended, "still open");
    assert_eq!(st.distill_ord, st.next_ord);
    let kinds: Vec<String> = d.distilled().into_iter().map(|m| m.kind).collect();
    assert_eq!(
        kinds,
        ["decision", "bugfix"],
        "no handoff while the session is open (it is not offered)"
    );
    // Done stays done: nothing new, nothing asked again.
    settle().await;
    assert_eq!(d.script.distill_calls(), 1);
    assert_eq!(d.state(&uri("q1")).state, "done");
    d.shutdown();
}

/// Final review B-I2: a session resumed after its end (`claude --resume` writes on in the same
/// file) is open again, so its quiet pauses are not closing runs: no handoff is offered while it
/// works, however its last reply reads. Its next end offers one again, and the session keeps
/// that newest handoff only: the first one is superseded by it. Neither handoff takes the slot
/// of a durable memory: the room of 2 holds both facts, and nothing is evicted.
#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_session_keeps_one_handoff_and_every_fact() {
    let config =
        "[judge]\nprovider = \"jev\"\n\n[distill]\nprovider = \"jev\"\nmax_per_session = 2\n";
    let d = Daemon::start(
        Opts {
            config,
            idle: Some(Duration::from_millis(400)),
            ..Opts::jev()
        },
        DistillScript::new(&[
            ("Alpha note", "fact"),
            ("Beta note", "fact"),
            ("Where things stand:", "handoff"),
        ]),
    );
    let handoffs = |d: &Daemon| -> Vec<(String, String)> {
        d.distilled()
            .into_iter()
            .filter(|m| m.kind == "handoff")
            .map(|m| (m.body, m.status))
            .collect()
    };
    let mut t = Transcript::default();
    t.prompt("rs-p1", "Where does the crane schedule live?")
        .reply(
            "rs-a1",
            "Alpha note: the harbour crane schedule lives in the ops folder and changes every week.",
        )
        .prompt("rs-p2", "Where do we stand?")
        .reply(
            "rs-a2",
            "Where things stand: the crane schedule is written down, and next we wire up the berth planner.",
        );
    d.send("shop", "rs1", &t, 0, "session-end").await;
    until("the ended session is distilled and judged", || {
        d.state(&uri("rs1")).state == "done" && d.distilled().len() == 2 && settled(&d)
    })
    .await;
    assert!(d.state(&uri("rs1")).ended);
    assert_eq!(handoffs(&d).len(), 1, "{:?}", d.distilled());

    // Resumed: two quiet pauses whose last reply reads as a handoff.
    for (step, fact) in [(3, true), (5, false)] {
        let off = t.len();
        let calls = d.script.distill_calls();
        if fact {
            t.prompt("rs-p3", "How does the berth planner work?").reply(
                "rs-a3",
                "Beta note: the berth planner reads the tide table from the shared drive before each shift.",
            );
        }
        t.prompt(&format!("rs-p{}", step + 1), "Where do we stand now?")
            .reply(
                &format!("rs-a{}", step + 1),
                &format!(
                    "Where things stand: step {step} is done, and next we try the planner on the north quay."
                ),
            );
        d.send("shop", "rs1", &t, off, "stop").await;
        assert!(
            !d.state(&uri("rs1")).ended,
            "new turns after the end reopen the session"
        );
        until("the quiet pause is distilled and judged", || {
            let st = d.state(&uri("rs1"));
            d.script.distill_calls() > calls
                && st.state == "done"
                && st.distill_ord == st.next_ord
                && settled(&d)
        })
        .await;
        assert!(
            last_distill_options(&d.script)
                .iter()
                .all(|o| !o.iter().any(|x| x == "handoff")),
            "a quiet pause offers no handoff (step {step})"
        );
        assert_eq!(handoffs(&d).len(), 1, "step {step}: {:?}", d.distilled());
    }

    // Its next end offers one again: the newest replaces the first, and no fact leaves.
    let off = t.len();
    t.prompt("rs-p7", "Wrap up for today?").reply(
        "rs-a7",
        "Where things stand: the planner runs on the north quay, and next we add the south quay.",
    );
    d.send("shop", "rs1", &t, off, "session-end").await;
    until("the second end is distilled and judged", || {
        handoffs(&d).len() == 2 && settled(&d)
    })
    .await;
    let h = handoffs(&d);
    assert_eq!(h[0].1, "superseded", "{h:?}");
    assert!(h[0].0.contains("crane schedule is written down"), "{h:?}");
    assert_eq!(h[1].1, "active", "{h:?}");
    assert!(h[1].0.contains("north quay, and next we add"), "{h:?}");
    assert_eq!(status_of(&d, "Alpha note"), "active");
    assert_eq!(status_of(&d, "Beta note"), "active");
    assert_eq!(cap_trashes(&d), 0, "a handoff evicts no fact");
    d.shutdown();
}

// ---- More of the behaviour ----

/// Spec §6.2, §8.4: with `judge.provider = jev` and no key, the source waits for the judge and
/// health and the doctor say a key is missing.
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_key_waits_and_says_so() {
    let d = Daemon::start(
        Opts {
            key: false,
            ..Opts::jev()
        },
        DistillScript::new(ANSWERS),
    );
    let t = one_decision("nk1");
    d.send("shop", "nk1", &t, 0, "session-end").await;
    until("the source waits for the judge", || {
        d.state(&uri("nk1")).state == "waiting_judge"
    })
    .await;
    let h = d.capture_health().await;
    assert_eq!(h.distill_state, "no_key");
    assert!(
        h.distill_warning
            .as_deref()
            .unwrap_or_default()
            .contains("no Jev key"),
        "{h:?}"
    );
    let line = d.distill_check().await;
    assert_eq!(line.status, CheckStatus::Warn);
    assert!(
        line.line().contains("alice config set-secret jev_api_key"),
        "{}",
        line.line()
    );
    assert_eq!(d.script.calls(), 0);
    d.shutdown();
}

/// Spec §7: distillation is off by default; nothing is sent and the doctor says it is off.
#[tokio::test(flavor = "multi_thread")]
async fn with_distillation_off_nothing_is_sent() {
    let d = Daemon::start(
        Opts {
            config: "[judge]\nprovider = \"jev\"\n",
            ..Opts::jev()
        },
        DistillScript::new(ANSWERS),
    );
    let t = one_decision("off1");
    d.send("shop", "off1", &t, 0, "session-end").await;
    settle().await;
    let st = d.state(&uri("off1"));
    assert!(
        st.state == "idle" || st.state == "due",
        "never distilled: {st:?}"
    );
    assert_eq!(d.script.distill_calls(), 0);
    assert!(d.distilled().is_empty());
    let h = d.capture_health().await;
    assert_eq!(h.distill_state, "off");
    let line = d.distill_check().await;
    assert_eq!(line.status, CheckStatus::Ok);
    assert!(line.detail.contains("off"), "{line:?}");
    d.shutdown();
}

/// Spec §6.2: a run covers the session and the new chunks of its subagents. A subagent's final
/// report becomes a memory with provenance in the subagent's own chunks, and the subagent
/// source's cursor moves with the run.
#[tokio::test(flavor = "multi_thread")]
async fn a_subagents_report_is_distilled_with_its_session() {
    let d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    let mut main = Transcript::default();
    main.prompt("sa-p1", "Look up how the cache service is configured, please.")
        .tool(
            "sa-a1",
            "tu_task",
            "Task",
            json!({"subagent_type": "Explore", "description": "find the cache config", "prompt": "Find how the cache service is configured."}),
        )
        .tool_result("sa-r1", "tu_task", "done")
        .reply("sa-a1b", "Done.");
    d.send("shop", "sa1", &main, 0, "stop").await;

    let mut sub = Transcript::subagent("ag1");
    sub.prompt("ag-p1", "Find how the cache service is configured.")
        .reply(
            "ag-a1",
            "The cache service listens on port 6380 and keeps its data in /var/lib/cache; the config file is deploy/cache.toml and the service restarts nightly at 03:00 UTC.",
        );
    let a = d
        .send_q(
            TranscriptQuery {
                agent: "claude-code".into(),
                session: "sa1".into(),
                subagent: Some("ag1".into()),
                offset: 0,
                event: "subagent-stop".into(),
                cwd: Some(d.repo("shop").to_string_lossy().into_owned()),
                ..Default::default()
            },
            &sub.bytes,
        )
        .await;
    assert!(a.turns_stored >= 1, "{a:?}");
    let sub_uri = format!("{}:agent:ag1", uri("sa1"));

    let off = main.len();
    main.prompt("sa-p2", "Thanks, that is all for today.")
        .reply("sa-a2", HANDOFF);
    d.send("shop", "sa1", &main, off, "session-end").await;
    until("the session is distilled", || {
        d.state(&uri("sa1")).state == "done"
    })
    .await;
    let mems = d.distilled();
    let fact = mems
        .iter()
        .find(|m| m.kind == "fact")
        .unwrap_or_else(|| panic!("the report became a fact: {mems:?}"));
    assert!(fact.body.contains("port 6380"));
    assert!(
        fact.body
            .ends_with("\n\nContext: Find how the cache service is configured."),
        "the subagent's first chunk opens its turn, so its prompt is known: {}",
        fact.body
    );
    assert!(
        mems.iter().any(|m| m.kind == "handoff"),
        "a closing run offers the handoff: {mems:?}"
    );
    assert_eq!(
        d.provenance(&fact.id),
        d.chunks_with(&sub_uri, "port 6380"),
        "provenance in the subagent's own chunks"
    );
    let sub_state = d.state(&sub_uri);
    assert_eq!(
        sub_state.distill_ord, sub_state.next_ord,
        "the subagent's cursor moved with the run"
    );
    d.shutdown();
}

/// Spec §6.2: the client's `no_distill` and an excluded project are never distilled (raw
/// capture of the first goes on).
#[tokio::test(flavor = "multi_thread")]
async fn no_distill_and_excluded_projects_are_skipped() {
    let d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    let t = decision_and_bugfix("nd1");
    let a = d
        .send_q(
            TranscriptQuery {
                agent: "claude-code".into(),
                session: "nd1".into(),
                offset: 0,
                event: "session-end".into(),
                cwd: Some(d.repo("shop").to_string_lossy().into_owned()),
                no_distill: Some(1),
                ..Default::default()
            },
            &t.bytes,
        )
        .await;
    assert_eq!(a.turns_stored, 2, "raw capture goes on");
    until("the no_distill session is skipped", || {
        d.state(&uri("nd1")).state == "skipped_excluded"
    })
    .await;

    // A project excluded after its session was captured.
    let t = decision_and_bugfix("ex1");
    d.send("secret", "ex1", &t, 0, "stop").await;
    d.write_config(
        "[judge]\nprovider = \"jev\"\n\n[distill]\nprovider = \"jev\"\n\n[capture]\nexcluded_projects = [\"secret\"]\n",
        |s| !s.capture.excluded_projects.is_empty(),
    )
    .await;
    d.svc.capture_distill_now("ex1").await.unwrap();
    until("the excluded session is skipped", || {
        d.state(&uri("ex1")).state == "skipped_excluded"
    })
    .await;
    settle().await;
    assert_eq!(d.script.distill_calls(), 0);
    assert!(d.distilled().is_empty());
    d.shutdown();
}

/// A time `hours` ago, as the store writes times.
fn hours_ago(hours: i64) -> String {
    (chrono::Utc::now() - chrono::Duration::hours(hours))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Task 12 supplement, rulings 4 and 5: on a server tenant (no sweep), a session with no
/// capture for 24 h is marked ended and distilled as a closed session, so its handoff is offered.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_session_silent_for_a_day_is_ended_and_distilled() {
    let mut d = Daemon::start(
        Opts {
            tenant: true,
            ..Opts::jev()
        },
        DistillScript::new(ANSWERS),
    );
    let mut t = one_decision("st1");
    t.prompt("st1-p2", "Where do we stand with the cache work right now?")
        .reply("st1-a2", HANDOFF);
    d.send("shop", "st1", &t, 0, "stop").await;
    assert!(!d.state(&uri("st1")).ended);
    d.restart_with(&format!(
        "UPDATE capture_state SET last_capture_at = '{0}', created_at = '{0}'",
        hours_ago(30)
    ))
    .await;
    until("the silent session is distilled", || {
        d.state(&uri("st1")).state == "done"
    })
    .await;
    assert!(d.state(&uri("st1")).ended, "marked ended");
    let kinds: Vec<String> = d.distilled().into_iter().map(|m| m.kind).collect();
    assert_eq!(kinds, ["decision", "handoff"]);
    d.shutdown();
}

/// Fix round 1 (the Task 6b ruling), re-pointed by the merge fix round: locally the capture
/// sweep owns the stale end. A source it cannot read (an upload on a local daemon has no
/// transcript path) is ended by the sweep once nothing was captured for a day, without a final
/// pass. Distillation is off until then, so the order is fixed. Once it is on, the ended session
/// is distilled as a closed one and offers its handoff. (The distill worker's half of the
/// ruling, never ending a local source, is `only_the_sweep_ends_a_stale_local_session`.)
#[tokio::test(flavor = "multi_thread")]
async fn a_local_upload_silent_for_a_day_is_ended_by_the_sweep() {
    const DISTILL_OFF: &str = "[judge]\nprovider = \"jev\"\n\n[distill]\nprovider = \"off\"\n";
    let mut d = Daemon::start(
        Opts {
            config: DISTILL_OFF,
            ..Opts::jev()
        },
        DistillScript::new(ANSWERS),
    );
    let mut t = one_decision("sl1");
    t.prompt("sl1-p2", "Where do we stand with the cache work right now?")
        .reply("sl1-a2", HANDOFF);
    d.send("shop", "sl1", &t, 0, "stop").await;
    d.restart_with(&format!(
        "UPDATE capture_state SET last_capture_at = '{0}', created_at = '{0}'",
        hours_ago(30)
    ))
    .await;
    until("the sweep ends the silent upload", || {
        d.state(&uri("sl1")).ended
    })
    .await;
    let st = d.state(&uri("sl1"));
    assert_eq!((st.state.as_str(), st.distill_ord), ("idle", 0));
    assert_eq!(st.byte_offset, t.len() as i64, "no pass moved the cursor");
    assert_eq!(d.script.distill_calls(), 0);

    d.write_config(JEV, |s| {
        s.distill.provider == alice_core::settings::DistillProvider::Jev
    })
    .await;
    until("the ended session is distilled", || {
        d.state(&uri("sl1")).state == "done"
    })
    .await;
    let kinds: Vec<String> = d.distilled().into_iter().map(|m| m.kind).collect();
    assert_eq!(
        kinds,
        ["decision", "handoff"],
        "a closed session offers its handoff"
    );
    d.shutdown();
}

/// Spec §6.2: a run takes at most 60 turns; a longer backlog becomes several runs, oldest
/// first, each with its own request.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_session_is_distilled_in_runs_oldest_first() {
    let d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    let mut t = Transcript::default();
    t.prompt("lg-p0", BUGFIX_PROMPT).reply("lg-a0", BUGFIX);
    for i in 1..60 {
        t.prompt(
            &format!("lg-p{i}"),
            &format!("Question number {i} about the build pipeline settings?"),
        )
        .reply(&format!("lg-a{i}"), &format!("Answer {i}."));
    }
    t.prompt("lg-p60", DECISION_PROMPT)
        .reply("lg-a60", DECISION);
    let a = d.send("shop", "lg1", &t, 0, "session-end").await;
    assert_eq!(a.turns_stored, 61);
    until("the long session is distilled", || {
        d.state(&uri("lg1")).state == "done"
    })
    .await;
    let st = d.state(&uri("lg1"));
    assert_eq!(st.distill_ord, st.next_ord);
    assert_eq!(d.script.distill_calls(), 2, "two runs");
    let kinds: Vec<String> = d.distilled().into_iter().map(|m| m.kind).collect();
    assert_eq!(kinds, ["bugfix", "decision"], "the oldest run first");
    let runs = d.svc.distill_runs();
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert_eq!(runs[0].state, "due", "more was left after the first run");
    assert_eq!(runs[1].state, "done");
    d.shutdown();
}

/// Task 12 supplement, ruling 11: the session's first chunk goes by the text rule, so a session
/// opened with a slash command does not have the command quoted as a prompt.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_opened_with_a_command_does_not_quote_it() {
    let d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    let mut t = Transcript::default();
    t.prompt("cm-p1", "/review-pr 42 carefully please")
        .reply("cm-a1", DECISION)
        .prompt("cm-p2", BUGFIX_PROMPT)
        .reply("cm-a2", BUGFIX);
    d.send("shop", "cm1", &t, 0, "session-end").await;
    until("the session is distilled", || {
        d.state(&uri("cm1")).state == "done"
    })
    .await;
    let asked = d.script.questions();
    assert!(
        asked.iter().all(|q| !q.contains("review-pr")),
        "the command is never quoted: {asked:?}"
    );
    let mems = d.distilled();
    let decision = mems
        .iter()
        .find(|m| m.kind == "decision")
        .expect("a decision");
    assert!(!decision.body.contains("Context:"), "{}", decision.body);
    let bugfix = mems.iter().find(|m| m.kind == "bugfix").expect("a bugfix");
    assert!(
        bugfix
            .body
            .ends_with(&format!("\n\nContext: {BUGFIX_PROMPT}")),
        "a later turn keeps its prompt: {}",
        bugfix.body
    );
    d.shutdown();
}

/// Spec §6.4: a preference of the user's goes to `global`, every other kind to the session's
/// project.
#[tokio::test(flavor = "multi_thread")]
async fn a_users_preference_goes_to_global() {
    let d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    let mut t = one_decision("pu1");
    t.prompt("pu1-p2", "Please keep the wording consistent everywhere you write.")
        .reply(
            "pu1-a2",
            "Understood: from now on I will always answer in British English in every project, including code comments and commit messages.",
        );
    d.send("shop", "pu1", &t, 0, "session-end").await;
    until("the session is distilled", || {
        d.state(&uri("pu1")).state == "done"
    })
    .await;
    let mems = d.distilled();
    let pref = mems
        .iter()
        .find(|m| m.kind == "preference")
        .unwrap_or_else(|| panic!("a preference: {mems:?}"));
    assert_eq!(pref.project, "global");
    let decision = mems.iter().find(|m| m.kind == "decision").unwrap();
    assert_eq!(decision.project, "shop");
    d.shutdown();
}

/// The brief: a failed run backs the source off; after five attempts it is `failed`, and
/// `alice capture distill` tries it again from scratch.
#[tokio::test(flavor = "multi_thread")]
async fn five_failed_attempts_leave_a_source_failed_until_asked() {
    let mut d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    d.script.set_outage(Outage::Unreachable);
    let t = one_decision("fa1");
    d.send("shop", "fa1", &t, 0, "session-end").await;
    until("the first attempt failed", || {
        d.state(&uri("fa1")).attempts == 1
    })
    .await;
    let st = d.state(&uri("fa1"));
    let at = chrono::DateTime::parse_from_rfc3339(st.next_try_at.as_deref().unwrap()).unwrap();
    let wait = at.with_timezone(&chrono::Utc) - chrono::Utc::now();
    assert!(
        wait > chrono::Duration::minutes(4) && wait <= chrono::Duration::minutes(5),
        "five minutes first: {st:?}"
    );
    // Four attempts so far; the next one is the fifth (a restart also closes the breaker).
    d.restart_with("UPDATE capture_state SET distill_attempts = 4, distill_next_try_at = NULL")
        .await;
    until("the fifth attempt failed", || {
        d.state(&uri("fa1")).state == "failed"
    })
    .await;
    let st = d.state(&uri("fa1"));
    assert_eq!((st.attempts, st.next_try_at.as_deref()), (5, None));
    settle().await;
    assert_eq!(
        d.state(&uri("fa1")).state,
        "failed",
        "no trigger retries it"
    );

    d.script.set_outage(Outage::None);
    d.svc.capture_distill_now("fa1").await.unwrap();
    until("asked, it is distilled", || {
        d.state(&uri("fa1")).state == "done"
    })
    .await;
    assert_eq!(d.state(&uri("fa1")).attempts, 0);
    assert_eq!(d.distilled().len(), 1);
    d.shutdown();
}

/// A session that ends while it is being distilled is distilled to its end: the capture pass
/// finds it due already, and the run keeps it due for what it did not read.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_ends_during_its_run_is_distilled_to_the_end() {
    let d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    *d.script.delay.lock() = Duration::from_millis(1_500);
    let mut t = one_decision("dr1");
    d.send("shop", "dr1", &t, 0, "stop").await;
    d.svc.capture_distill_now("dr1").await.unwrap();
    until("the first run asks Jev", || d.script.distill_calls() == 1).await;
    // While Jev answers, the session goes on and ends.
    let off = t.len();
    t.prompt("dr1-p2", BUGFIX_PROMPT).reply("dr1-a2", BUGFIX);
    d.send("shop", "dr1", &t, off, "session-end").await;
    *d.script.delay.lock() = Duration::ZERO;
    until("the whole session is distilled", || {
        let st = d.state(&uri("dr1"));
        st.state == "done" && st.distill_ord == st.next_ord
    })
    .await;
    assert_eq!(d.script.distill_calls(), 2);
    let kinds: Vec<String> = d.distilled().into_iter().map(|m| m.kind).collect();
    assert_eq!(kinds, ["decision", "bugfix"]);
    d.shutdown();
}

/// A source whose chunks are gone (raw retention) has nothing to read: its cursor moves to its
/// end without a request, so the quiet check does not find it again and again.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_whose_chunks_are_gone_moves_on() {
    let mut d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    let t = one_decision("gc1");
    d.send("shop", "gc1", &t, 0, "session-end").await;
    until("the session is distilled", || {
        d.state(&uri("gc1")).state == "done"
    })
    .await;
    // Five more ords were taken, and their chunks are gone.
    d.restart_with(
        "UPDATE capture_state SET next_ord = next_ord + 5, distill_state = 'due', distill_next_try_at = NULL",
    )
    .await;
    until("the empty run ends", || {
        let st = d.state(&uri("gc1"));
        st.state == "done" && st.distill_ord == st.next_ord
    })
    .await;
    assert_eq!(d.script.distill_calls(), 1, "nothing to ask about");
    d.shutdown();
}

// ---- Fix round 1 ----

/// Fix round 1, C1: a subagent working in another repository is gated by its own project. A
/// subagent in a cloud-denied project is never sent (its chunks wait, and its state says why);
/// one in an allowed project is sent, and its memory lands in its own project, not the session's.
#[tokio::test(flavor = "multi_thread")]
async fn a_cloud_denied_subagent_is_never_sent() {
    let config = "[judge]\nprovider = \"jev\"\n\n[distill]\nprovider = \"jev\"\n\n[privacy]\ncloud_denied_projects = [\"work\"]\n";
    let answers: &[(&str, &str)] = &[
        ("decided to use pnpm workspaces", "decision"),
        ("The cache service listens on port", "fact"),
        ("zebra-quartz", "fact"),
    ];
    let d = Daemon::start(
        Opts {
            config,
            ..Opts::jev()
        },
        DistillScript::new(answers),
    );
    let mut main = one_decision("cs1");
    main.prompt("cs1-p2", "Ask two helpers about the payroll keys and the cache, please.")
        .tool(
            "cs1-a2",
            "tu_w",
            "Task",
            json!({"subagent_type": "Explore", "description": "payroll keys", "prompt": "Find when the payroll keys rotate."}),
        )
        .tool_result("cs1-r2", "tu_w", "done")
        .tool(
            "cs1-a3",
            "tu_t",
            "Task",
            json!({"subagent_type": "Explore", "description": "cache config", "prompt": "Find how the cache service is configured."}),
        )
        .tool_result("cs1-r3", "tu_t", "done")
        .reply("cs1-a4", "Done.");
    d.send("shop", "cs1", &main, 0, "stop").await;
    let subagent = |id: &str, repo: &str, prompt: &str, report: &str| {
        let mut t = Transcript::subagent(id);
        t.prompt(&format!("{id}-p"), prompt)
            .reply(&format!("{id}-a"), report);
        let q = TranscriptQuery {
            agent: "claude-code".into(),
            session: "cs1".into(),
            subagent: Some(id.into()),
            offset: 0,
            event: "subagent-stop".into(),
            cwd: Some(d.repo(repo).to_string_lossy().into_owned()),
            ..Default::default()
        };
        (q, t)
    };
    let (q, t) = subagent(
        "agw",
        "work",
        "Find when the payroll keys rotate.",
        "The payroll signing keys rotate every Monday at 02:00 UTC from the vault-west cluster; the rotation job is tagged zebra-quartz-41 in the scheduler.",
    );
    assert!(d.send_q(q, &t.bytes).await.turns_stored >= 1);
    let (q, t) = subagent(
        "agt",
        "tools",
        "Find how the cache service is configured.",
        "The cache service listens on port 6380 and keeps its data in /var/lib/cache; the config file is deploy/cache.toml, tracked as TCK-55321, and the service restarts nightly at 03:00 UTC.",
    );
    assert!(d.send_q(q, &t.bytes).await.turns_stored >= 1);
    // `tools` gains a rule after the capture: the request is redacted with every covered
    // project's rules, so the ticket never leaves (the daemon looks at a project file every 2 s).
    std::fs::write(
        d.repo("tools").join(".alice.toml"),
        "[privacy]\ncustom_patterns = [{ name = \"ticket\", regex = \"TCK-[0-9]{4,}\" }]\n",
    )
    .unwrap();
    let tools = alice_core::store::projects::tree_of(&d.db(), "tools").unwrap();
    until("the daemon holds the tools rule", || {
        !d.svc
            .settings_handle()
            .project_privacy(tools.as_ref())
            .custom_patterns
            .is_empty()
    })
    .await;
    let off = main.len();
    main.prompt("cs1-p3", "Thanks, that is all for today.")
        .reply("cs1-a5", "Glad to help.");
    d.send("shop", "cs1", &main, off, "session-end").await;
    until("the session is distilled", || {
        d.state(&uri("cs1")).state == "done"
    })
    .await;

    assert!(d.script.distill_calls() >= 1);
    assert!(
        !d.script.received("zebra-quartz") && !d.script.received("payroll signing keys"),
        "the denied subagent's text never left"
    );
    let work = d.state(&format!("{}:agent:agw", uri("cs1")));
    assert_eq!(work.state, "skipped_cloud", "{work:?}");
    assert_eq!(work.distill_ord, 0, "its chunks wait for the policy");
    let tools = d.state(&format!("{}:agent:agt", uri("cs1")));
    assert_eq!(tools.distill_ord, tools.next_ord);

    let mems = d.distilled();
    assert!(
        mems.iter().all(|m| !m.body.contains("zebra-quartz")),
        "{mems:?}"
    );
    let fact = mems
        .iter()
        .find(|m| m.body.contains("port 6380"))
        .unwrap_or_else(|| panic!("the allowed subagent's report: {mems:?}"));
    assert_eq!(
        fact.project, "tools",
        "a subagent's passage goes to its own project"
    );
    assert!(
        !d.script.received("TCK-55321"),
        "the request was redacted with the subagent's project rules too"
    );
    assert!(
        fact.body.contains("[REDACTED:custom:ticket]") && !fact.body.contains("TCK-55321"),
        "the memory was redacted with its project's rules: {}",
        fact.body
    );
    let in_shop: Vec<&str> = mems
        .iter()
        .filter(|m| m.project == "shop")
        .map(|m| m.kind.as_str())
        .collect();
    assert_eq!(
        in_shop,
        ["decision"],
        "nothing from a subagent lands in shop"
    );
    d.shutdown();
}

/// Fix round 1, I1, and fix round 2: while the database refuses writes, no run starts (a paid
/// answer could not be kept), and the worker sleeps between its ticks instead of spinning.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_sent_while_the_database_is_read_only() {
    let d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    *d.script.delay.lock() = Duration::from_millis(1_500);
    d.send(
        "shop",
        "ro1",
        &decision_marked("ro1", "ro1"),
        0,
        "session-end",
    )
    .await;
    until("the first run asks Jev", || d.script.distill_calls() == 1).await;
    // While Jev answers, a second session ends, and then the disk fills up.
    d.send(
        "shop",
        "ro2",
        &decision_marked("ro2", "ro2"),
        0,
        "session-end",
    )
    .await;
    assert_eq!(d.state(&uri("ro2")).state, "due");
    d.svc.force_read_only("the disk is full (test)");
    until("the first answer came", || d.script.answered() == 1).await;
    settle().await;
    let before = d.svc.distill_rounds();
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    let turns = d.svc.distill_rounds() - before;
    assert!(
        turns <= 30,
        "the worker sleeps while read-only (a 100 ms tick): {turns} turns in a second"
    );
    assert_eq!(
        d.script.distill_calls(),
        1,
        "the second session is not sent"
    );
    assert_eq!(d.state(&uri("ro2")).state, "due");
    assert!(
        d.distilled().is_empty(),
        "the first answer could not be kept"
    );
    d.shutdown();
}

/// Fix round 1, I2: the global capture switches leave a session idle (never skipped for good):
/// switched on again, it is distilled.
#[tokio::test(flavor = "multi_thread")]
async fn the_capture_switches_leave_a_session_idle_until_they_are_on() {
    let d = Daemon::start(
        Opts {
            idle: Some(Duration::from_millis(1_000)),
            ..Opts::jev()
        },
        DistillScript::new(ANSWERS),
    );
    let t = one_decision("sw1");
    d.send("shop", "sw1", &t, 0, "stop").await;
    d.write_config(
        "[judge]\nprovider = \"jev\"\n\n[distill]\nprovider = \"jev\"\n\n[capture]\nenabled = false\n",
        |s| !s.capture.enabled,
    )
    .await;
    // Quiet now, but its capture is off: the quiet trigger leaves it alone.
    tokio::time::sleep(Duration::from_millis(1_800)).await;
    assert!(
        d.svc.distill_runs().is_empty(),
        "no run while capture is off: {:?}",
        d.svc.distill_runs()
    );
    // Asked for, the run leaves it idle (never skipped for good).
    d.svc.capture_distill_now("sw1").await.unwrap();
    until("the run leaves it idle", || {
        d.svc
            .distill_runs()
            .iter()
            .any(|r| r.uri == uri("sw1") && r.state == "idle")
    })
    .await;
    assert_eq!(d.state(&uri("sw1")).state, "idle");
    assert_eq!(d.script.distill_calls(), 0);
    // Switched on again, the quiet trigger distils it by itself.
    d.write_config(JEV, |s| s.capture.enabled).await;
    until("switched on, it is distilled", || {
        d.state(&uri("sw1")).state == "done"
    })
    .await;
    assert_eq!(d.distilled().len(), 1);
    d.shutdown();
}

/// Fix round 1, I3: a run reads only below the cursor's `next_ord`. A turn whose last slice is
/// not written yet (its chunks are there, the cursor is not) is left whole for the next run.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_reads_only_complete_turns() {
    let mut d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    let t = decision_and_bugfix("ht1");
    d.send("shop", "ht1", &t, 0, "stop").await;
    assert_eq!(d.state(&uri("ht1")).next_ord, 2);
    // Turn 2's chunk is written, its slice's cursor is not (yet).
    d.restart_with("UPDATE capture_state SET next_ord = 1, distill_state = 'due'")
        .await;
    until("the first run", || d.state(&uri("ht1")).state == "done").await;
    let st = d.state(&uri("ht1"));
    assert_eq!(st.distill_ord, 1, "only the complete turn was read");
    let kinds: Vec<String> = d.distilled().into_iter().map(|m| m.kind).collect();
    assert_eq!(kinds, ["decision"]);
    // The last slice lands.
    d.restart_with("UPDATE capture_state SET next_ord = 2, distill_state = 'due'")
        .await;
    until("the second run", || d.state(&uri("ht1")).distill_ord == 2).await;
    let mems = d.distilled();
    let bugfix = mems.iter().find(|m| m.kind == "bugfix").expect("a bugfix");
    assert!(
        bugfix
            .body
            .ends_with(&format!("\n\nContext: {BUGFIX_PROMPT}")),
        "the turn was read whole, with its prompt: {}",
        bugfix.body
    );
    d.shutdown();
}

/// One decision turn whose reply carries `marker` (so sessions differ in text; a marker with no
/// number of its own leaves the decision a duplicate of an earlier session's, T-24).
fn decision_marked(s: &str, marker: &str) -> Transcript {
    let mut t = Transcript::default();
    t.prompt(&format!("{s}-p1"), DECISION_PROMPT).reply(
        &format!("{s}-a1"),
        &format!("{DECISION} Noted as {marker}."),
    );
    t
}

/// Fix round 1, I4: the quiet trigger marks only sessions captured within the last week, and
/// due sessions are run the most recently captured first; an older one waits to be asked.
#[tokio::test(flavor = "multi_thread")]
async fn the_backlog_is_drained_newest_first_within_a_week() {
    let mut d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    // Each marker holds its own number: the same decision with another number is new knowledge
    // to the cross-source dedupe (T-24), so all three are stored.
    for (s, marker) in [
        ("old1", "batch 101"),
        ("mid1", "batch 202"),
        ("new1", "batch 303"),
    ] {
        d.send("shop", s, &decision_marked(s, marker), 0, "stop")
            .await;
    }
    d.restart_with(&format!(
        "UPDATE capture_state SET last_capture_at = '{}' WHERE session_id = 'old1';
         UPDATE capture_state SET last_capture_at = '{}' WHERE session_id = 'mid1';
         UPDATE capture_state SET last_capture_at = '{}' WHERE session_id = 'new1';",
        hours_ago(8 * 24),
        hours_ago(3 * 24),
        hours_ago(24)
    ))
    .await;
    until("the recent sessions are distilled", || {
        d.state(&uri("mid1")).state == "done" && d.state(&uri("new1")).state == "done"
    })
    .await;
    settle().await;
    let order: Vec<String> = d.svc.distill_runs().into_iter().map(|r| r.uri).collect();
    assert_eq!(order, [uri("new1"), uri("mid1")], "newest first");
    assert_eq!(
        d.state(&uri("old1")).state,
        "idle",
        "older than a week: asked for, not quiet-triggered"
    );
    d.svc.capture_distill_now("old1").await.unwrap();
    until("asked, the old one is distilled", || {
        d.state(&uri("old1")).state == "done"
    })
    .await;
    assert_eq!(d.distilled().len(), 3);
    d.shutdown();
}

/// Fix round 1 (minor): an answer from the cache did not reach Jev, so it does not close the
/// breaker: two failures, a cached answer, and a third failure open it.
#[tokio::test(flavor = "multi_thread")]
async fn a_cached_answer_does_not_close_the_breaker() {
    let d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    d.send("shop", "x1", &one_decision("x1"), 0, "session-end")
        .await;
    until("the first session", || d.state(&uri("x1")).state == "done").await;
    assert_eq!(d.script.distill_calls(), 1);
    d.script.set_outage(Outage::Unreachable);
    let failing = |s: &str, prompt: &str, reply: &str| {
        let mut t = Transcript::default();
        t.prompt(&format!("{s}-p1"), prompt)
            .reply(&format!("{s}-a1"), reply);
        t
    };
    d.send(
        "shop",
        "y1",
        &failing("y1", BUGFIX_PROMPT, BUGFIX),
        0,
        "session-end",
    )
    .await;
    until("y1 failed", || d.state(&uri("y1")).attempts == 1).await;
    d.send(
        "shop",
        "y2",
        &failing(
            "y2",
            "Is it safe to run the migration on a Friday afternoon?",
            "Never run the schema migration on a Friday afternoon: the backup job locks the tables until midnight and the deploy then times out.",
        ),
        0,
        "session-end",
    )
    .await;
    until("y2 failed", || d.state(&uri("y2")).attempts == 1).await;
    assert_eq!(d.script.distill_calls(), 3);
    assert_ne!(d.capture_health().await.distill_state, "breaker_open");
    // The same text in another session: the same request, answered from the cache.
    d.send("shop", "x2", &one_decision("x2"), 0, "session-end")
        .await;
    until("x2 from the cache", || d.state(&uri("x2")).state == "done").await;
    assert_eq!(d.script.distill_calls(), 3, "nothing was sent for x2");
    d.send(
        "shop",
        "y3",
        &failing(
            "y3",
            "Look up how the cache service is configured, please.",
            "The cache service listens on port 6380 and keeps its data in /var/lib/cache; the config file is deploy/cache.toml.",
        ),
        0,
        "session-end",
    )
    .await;
    until("y3 failed", || d.state(&uri("y3")).attempts == 1).await;
    assert_eq!(
        d.capture_health().await.distill_state,
        "breaker_open",
        "the third real failure in a row opens it"
    );
    d.shutdown();
}

/// Fix round 1 (minor): a source whose run cannot read what it needs is put off with its
/// back-off, and the round goes on with the other sources.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_source_is_put_off_and_the_others_go_on() {
    let mut d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    d.send("shop", "ok1", &decision_marked("ok1", "ok1"), 0, "stop")
        .await;
    d.send("shop", "bad1", &decision_marked("bad1", "bad1"), 0, "stop")
        .await;
    // bad1's project row cannot be found (it runs first: it is the newest).
    d.restart_with(&format!(
        "PRAGMA foreign_keys = OFF;
         UPDATE sources SET project_id = 'NO-SUCH-PROJECT' WHERE uri = '{}';
         UPDATE capture_state SET distill_state = 'due', last_capture_at = '{}'
           WHERE session_id = 'bad1';
         UPDATE capture_state SET distill_state = 'due', last_capture_at = '{}'
           WHERE session_id = 'ok1';",
        uri("bad1"),
        hours_ago(1),
        hours_ago(2)
    ))
    .await;
    until("the readable one is distilled", || {
        d.state(&uri("ok1")).state == "done"
    })
    .await;
    let bad = d.state(&uri("bad1"));
    assert_eq!((bad.state.as_str(), bad.attempts), ("due", 1), "{bad:?}");
    assert!(bad.next_try_at.is_some(), "with its back-off: {bad:?}");
    d.shutdown();
}

// ---- Fix round 2 ----

/// A session with a subagent in the project `repo`, whose report is about the cache: the main
/// session `s` is uploaded (`stop`), then the subagent `agent`.
async fn session_with_subagent(d: &Daemon, s: &str, agent: &str, repo: &str) -> Transcript {
    let main = one_decision(s);
    d.send("shop", s, &main, 0, "stop").await;
    let mut sub = Transcript::subagent(agent);
    sub.prompt(&format!("{agent}-p"), "Find how the cache service is configured.")
        .reply(
            &format!("{agent}-a"),
            "The cache service listens on port 6380 and keeps its data in /var/lib/cache; the config file is deploy/cache.toml and it restarts at 03:00 UTC.",
        );
    let a = d
        .send_q(
            TranscriptQuery {
                agent: "claude-code".into(),
                session: s.into(),
                subagent: Some(agent.into()),
                offset: 0,
                event: "subagent-stop".into(),
                cwd: Some(d.repo(repo).to_string_lossy().into_owned()),
                ..Default::default()
            },
            &sub.bytes,
        )
        .await;
    assert!(a.turns_stored >= 1, "{a:?}");
    main
}

/// Fix round 2: a subagent the cloud policy lets go again wakes its session only when the
/// session is at rest; a failed one stays failed until `alice capture distill` asks for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_subagent_recheck_does_not_revive_a_failed_session() {
    let config = "[judge]\nprovider = \"jev\"\n\n[distill]\nprovider = \"jev\"\n\n[privacy]\ncloud_denied_projects = [\"work\"]\n";
    let mut d = Daemon::start(
        Opts {
            config,
            ..Opts::jev()
        },
        DistillScript::new(ANSWERS),
    );
    let main = session_with_subagent(&d, "rv1", "agr", "work").await;
    d.send("shop", "rv1", &main, main.len(), "session-end")
        .await;
    let sub_uri = format!("{}:agent:agr", uri("rv1"));
    until("the session ran, the subagent waits for the policy", || {
        d.state(&uri("rv1")).state == "done" && d.state(&sub_uri).state == "skipped_cloud"
    })
    .await;
    assert_eq!(d.script.distill_calls(), 1);
    d.restart_with(
        "UPDATE capture_state SET distill_state = 'failed', distill_attempts = 5
         WHERE session_id = 'rv1' AND parent_source_id IS NULL",
    )
    .await;
    // The policy lets `work` go: the subagent's recheck makes it due, which wakes no session.
    d.write_config(JEV, |s| s.privacy.cloud_denied_projects.is_empty())
        .await;
    until("the subagent was rechecked", || {
        d.state(&sub_uri).state == "idle"
    })
    .await;
    settle().await;
    assert_eq!(d.state(&uri("rv1")).state, "failed", "not revived");
    assert_eq!(d.state(&sub_uri).distill_ord, 0);
    assert_eq!(d.script.distill_calls(), 1);
    // Asked for, it goes on, with the subagent.
    d.svc.capture_distill_now("rv1").await.unwrap();
    until("asked, the session is distilled", || {
        let sub = d.state(&sub_uri);
        d.state(&uri("rv1")).state == "done" && sub.distill_ord == sub.next_ord
    })
    .await;
    assert!(d.distilled().iter().any(|m| m.kind == "fact"));
    d.shutdown();
}

/// Fix round 2: a subagent whose project rules are unknown right now (a broken `.alice.toml`)
/// is not sent; the session's own passages are, and the session is due again a few minutes
/// later for the subagent instead of done.
#[tokio::test(flavor = "multi_thread")]
async fn a_subagent_with_unknown_rules_puts_its_session_off() {
    let d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    let main = session_with_subagent(&d, "uk1", "agk", "lab").await;
    std::fs::write(
        d.repo("lab").join(".alice.toml"),
        "[privacy\nno_capture = tru",
    )
    .unwrap();
    let lab = alice_core::store::projects::tree_of(&d.db(), "lab").unwrap();
    until("the daemon sees the broken rules", || {
        d.svc.settings_handle().project_fail_closed(lab.as_ref())
    })
    .await;
    d.send("shop", "uk1", &main, main.len(), "session-end")
        .await;
    until("the session ran", || {
        let st = d.state(&uri("uk1"));
        st.distill_ord == st.next_ord && st.next_try_at.is_some()
    })
    .await;
    let st = d.state(&uri("uk1"));
    assert_eq!(st.state, "due", "{st:?}");
    let at = chrono::DateTime::parse_from_rfc3339(st.next_try_at.as_deref().unwrap()).unwrap();
    assert!(
        at > chrono::Utc::now() + chrono::Duration::minutes(4),
        "due again in five minutes: {st:?}"
    );
    let sub = d.state(&format!("{}:agent:agk", uri("uk1")));
    assert_eq!(sub.distill_ord, 0, "the subagent's chunks wait");
    assert!(!d.script.received("port 6380"), "and were not sent");
    let kinds: Vec<String> = d.distilled().into_iter().map(|m| m.kind).collect();
    assert_eq!(kinds, ["decision"]);
    settle().await;
    let runs = d
        .svc
        .distill_runs()
        .iter()
        .filter(|r| r.uri == uri("uk1"))
        .count();
    assert_eq!(runs, 1, "not run again every tick");
    d.shutdown();
}

// ---- The merge boundary: capture, distillation and the judge rules together ----

/// A Codex rollout, built line by line (format: `alice-core/tests/fixtures/capture/codex`).
#[derive(Default)]
struct Rollout {
    bytes: Vec<u8>,
    clock: u64,
}

impl Rollout {
    fn line(&mut self, kind: &str, payload: serde_json::Value) -> &mut Self {
        self.clock += 1;
        let c = self.clock;
        let v = json!({
            "timestamp": format!("2026-10-16T{:02}:{:02}:{:02}.000Z", (c / 3600) % 24, (c / 60) % 60, c % 60),
            "ordinal": c - 1, "type": kind, "payload": payload,
        });
        self.bytes.extend(serde_json::to_vec(&v).unwrap());
        self.bytes.push(b'\n');
        self
    }

    fn message(&mut self, role: &str, kind: &str, text: &str) -> &mut Self {
        let block = if role == "assistant" {
            "output_text"
        } else {
            "input_text"
        };
        self.line(
            "response_item",
            json!({"type": "message", "id": format!("m{}", self.clock), "role": role,
                   "content": [{"type": block, "text": text}],
                   "internal_chat_message_metadata_passthrough": {"content_item_kinds": [kind]}}),
        )
    }

    fn prompt(&mut self, text: &str) -> &mut Self {
        self.message("user", "user.text", text)
    }

    fn reply(&mut self, text: &str) -> &mut Self {
        self.message("assistant", "unknown", text)
    }
}

/// Sets `path`'s modification time to `age` ago (an idle transcript, without waiting).
fn age(path: &Path, age: Duration) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - age)
        .unwrap();
}

/// Merge boundary (Tasks 12 and 17a): a Codex session on a server tenant is distilled like a
/// Claude Code one. It takes one run and one request, the memories' author is the Codex session,
/// a conclusion carries its prompt, and the provenance is the rollout's own chunks.
#[tokio::test(flavor = "multi_thread")]
async fn a_codex_session_is_distilled_like_a_claude_code_one() {
    let d = Daemon::start(
        Opts {
            tenant: true,
            ..Opts::jev()
        },
        DistillScript::new(ANSWERS),
    );
    let mut r = Rollout::default();
    r.line(
        "session_meta",
        json!({"id": "cxd1", "cwd": "/home/user/shop"}),
    )
    .prompt(DECISION_PROMPT)
    .reply(DECISION)
    .prompt(BUGFIX_PROMPT)
    .reply(BUGFIX);
    let a = d
        .send_q(
            TranscriptQuery {
                agent: "codex".into(),
                session: "cxd1".into(),
                offset: 0,
                event: "session-end".into(),
                project_header: Some("shop".into()),
                ..Default::default()
            },
            &r.bytes,
        )
        .await;
    assert_eq!(a.turns_stored, 2);
    let uri = "codex:session:cxd1";
    until("the Codex session is distilled", || {
        d.state(uri).state == "done"
    })
    .await;
    let st = d.state(uri);
    assert_eq!(st.distill_ord, st.next_ord, "the cursor is at the end");
    assert!(st.ended);
    assert_eq!(d.script.distill_calls(), 1, "one request for the run");
    let mems = d.distilled();
    let mut kinds: Vec<&str> = mems.iter().map(|m| m.kind.as_str()).collect();
    kinds.sort_unstable();
    assert_eq!(kinds, ["bugfix", "decision"], "{mems:?}");
    for m in &mems {
        assert_eq!(m.agent.as_deref(), Some("codex"));
        assert_eq!(m.session.as_deref(), Some("cxd1"));
        assert_eq!(m.project, "shop");
    }
    let decision = mems.iter().find(|m| m.kind == "decision").unwrap();
    assert!(
        decision
            .body
            .ends_with(&format!("\n\nContext: {DECISION_PROMPT}")),
        "a Codex conclusion carries its prompt: {}",
        decision.body
    );
    assert_eq!(
        d.provenance(&decision.id),
        d.chunks_with(uri, "decided to use pnpm workspaces")
    );
    assert!(!d.provenance(&decision.id).is_empty());
    d.shutdown();
}

/// Merge boundary (Tasks 6b and 12): a session end that the local worker reads after a notify
/// makes the session due at once (the quiet trigger would wait 15 minutes here), and the ended
/// session offers its handoff.
#[tokio::test(flavor = "multi_thread")]
async fn a_local_session_end_notify_makes_the_session_due_at_once() {
    let d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    let mut t = one_decision("ln1");
    t.prompt("ln1-p2", "Where do we stand with the cache work right now?")
        .reply("ln1-a2", HANDOFF);
    let path = d.write_transcript("ln1", &t);
    d.notify("shop", "ln1", &path, "session-end").await;
    until("the local session is distilled", || {
        d.has_state(&uri("ln1")) && d.state(&uri("ln1")).state == "done"
    })
    .await;
    let st = d.state(&uri("ln1"));
    assert!(st.ended, "the session end ended the source");
    assert_eq!(st.byte_offset, t.len() as i64, "the worker read the file");
    assert_eq!(st.distill_ord, st.next_ord);
    assert_eq!(d.script.distill_calls(), 1);
    let kinds: Vec<String> = d.distilled().into_iter().map(|m| m.kind).collect();
    assert_eq!(kinds, ["decision", "handoff"]);
    d.shutdown();
}

/// Merge boundary (Tasks 6b, 12 and 15): a session end sent in several bodies (a capped upload
/// says `more=1`; the local worker reads a long transcript in several passes) makes the session
/// due only with its last body. A run before it would take part of the session for its end and
/// offer a handoff from the middle of the session.
#[tokio::test(flavor = "multi_thread")]
async fn a_capped_session_end_is_due_only_after_its_last_body() {
    let d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    let mut t = decision_and_bugfix("cp1");
    let capped = t.len() as usize;
    t.prompt("cp1-p3", "Where do we stand with the cache work right now?")
        .reply("cp1-a3", HANDOFF);
    let q = |offset: u64, more: Option<u8>| TranscriptQuery {
        agent: "claude-code".into(),
        session: "cp1".into(),
        offset,
        event: "session-end".into(),
        cwd: Some(d.repo("shop").to_string_lossy().into_owned()),
        more,
        ..Default::default()
    };
    // The first body: a capped one, whose last turn stays open.
    let a = d.send_q(q(0, Some(1)), &t.bytes[..capped]).await;
    assert_eq!(a.turns_stored, 1);
    settle().await;
    let st = d.state(&uri("cp1"));
    assert_eq!(st.state, "idle", "not due before the last body: {st:?}");
    assert!(!st.ended);
    assert_eq!(
        d.script.distill_calls(),
        0,
        "no run over part of the session"
    );

    // The last body: the session end, whole.
    let a2 = d
        .send_q(q(a.next_offset, None), &t.bytes[a.next_offset as usize..])
        .await;
    assert_eq!(a2.turns_stored, 2);
    until("the whole session is distilled", || {
        d.state(&uri("cp1")).state == "done"
    })
    .await;
    let st = d.state(&uri("cp1"));
    assert!(st.ended);
    assert_eq!(st.distill_ord, st.next_ord);
    assert_eq!(
        d.script.distill_calls(),
        1,
        "one run, over the whole session"
    );
    let kinds: Vec<String> = d.distilled().into_iter().map(|m| m.kind).collect();
    assert_eq!(kinds, ["decision", "bugfix", "handoff"]);
    d.shutdown();
}

/// Merge boundary (Tasks 6b and 12; the ruling "locally Task 6b's sweep owns the stale end"): on
/// a local daemon both workers run. A session whose last capture was 30 hours ago is not ended
/// by the distill worker while its transcript is fresh. The sweep ends it once the file has been
/// idle for a day, and its final pass captures the trailing turn. An end by the distill worker
/// would have lost that turn, because an ended source is never swept again.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_sweep_ends_a_stale_local_session() {
    let mut d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    let mut t = one_decision("sw1");
    let open_at = t.len() as i64;
    // The trailing turn waits for its tool call: a `stop` leaves it open.
    t.prompt("sw1-p2", "Watch the nightly build for me.").tool(
        "sw1-a2",
        "tu_sw",
        "Bash",
        json!({"command": "sleep 999"}),
    );
    let path = d.write_transcript("sw1", &t);
    d.notify("shop", "sw1", &path, "stop").await;
    until("the complete turn is captured", || {
        d.has_state(&uri("sw1")) && d.state(&uri("sw1")).byte_offset == open_at
    })
    .await;
    d.restart_with(&format!(
        "UPDATE capture_state SET last_capture_at = '{0}', created_at = '{0}'",
        hours_ago(30)
    ))
    .await;
    // The quiet session is distilled as an open one meanwhile; it is not ended.
    until("the quiet session is distilled", || {
        d.state(&uri("sw1")).state == "done"
    })
    .await;
    settle().await;
    let open = d.state(&uri("sw1"));
    assert!(
        !open.ended,
        "the distill worker leaves a local session to the sweep"
    );
    assert_eq!(open.byte_offset, open_at);
    let runs = |d: &Daemon| {
        d.svc
            .distill_runs()
            .iter()
            .filter(|r| r.uri == uri("sw1"))
            .count()
    };
    let open_runs = runs(&d);

    age(&path, Duration::from_secs(25 * 3600));
    until("the sweep ends the stale session", || {
        d.state(&uri("sw1")).ended
    })
    .await;
    let st = d.state(&uri("sw1"));
    assert_eq!(
        st.byte_offset,
        t.len() as i64,
        "the final pass read to the end"
    );
    assert_eq!(
        d.chunks_with(&uri("sw1"), "sleep 999").len(),
        1,
        "the final pass closed the trailing turn"
    );
    // Merge fix round 1, minor 1: the final pass ends the source, so it marks the session due at
    // once (the quiet trigger would wait 15 minutes after that capture).
    assert!(
        st.next_ord > open.next_ord,
        "the trailing turn is new: {st:?}"
    );
    until("the ended session's last turn is distilled", || {
        let s = d.state(&uri("sw1"));
        runs(&d) > open_runs && s.state == "done" && s.distill_ord == st.next_ord
    })
    .await;
    d.shutdown();
}

/// Merge boundary (Tasks 12 and 16, rule R11): capture retention empties a captured session but
/// keeps its source and its state. Asked to distil it, the distiller finds nothing left to read
/// and settles it as `done`, with no request and no second run.
#[tokio::test(flavor = "multi_thread")]
async fn an_emptied_capture_source_settles_done_without_a_request() {
    let config = "[judge]\nprovider = \"jev\"\n\n[distill]\nprovider = \"jev\"\n\n[capture]\nraw_retention = \"30d\"\n";
    let mut d = Daemon::start(
        Opts {
            config,
            ..Opts::jev()
        },
        DistillScript::new(ANSWERS),
    );
    let t = decision_and_bugfix("er1");
    d.send("shop", "er1", &t, 0, "stop").await;
    // Captured 40 days ago (a state is stamped before its first chunk) and never distilled.
    d.restart_with(&format!(
        "UPDATE chunks SET created_at = '{0}'
           WHERE source_id IN (SELECT source_id FROM capture_state);
         UPDATE capture_state SET created_at = '{1}', last_capture_at = '{0}';",
        hours_ago(40 * 24),
        hours_ago(41 * 24)
    ))
    .await;
    d.svc
        .run_job(alice_daemon::maintenance::Job::CaptureRetention)
        .await
        .unwrap();
    until("retention empties the session", || {
        d.chunks_with(&uri("er1"), "").is_empty()
    })
    .await;
    let st = d.state(&uri("er1"));
    assert!(
        st.next_ord > 0,
        "R11 keeps the emptied source and its state: {st:?}"
    );
    assert_eq!((st.state.as_str(), st.distill_ord), ("idle", 0));

    d.svc.capture_distill_now("er1").await.unwrap();
    until("the empty run settles", || {
        let st = d.state(&uri("er1"));
        st.state == "done" && st.distill_ord == st.next_ord
    })
    .await;
    settle().await;
    let st = d.state(&uri("er1"));
    assert_eq!(st.state, "done", "{st:?}");
    assert_eq!((st.attempts, st.next_try_at.as_deref()), (0, None));
    assert_eq!(d.script.distill_calls(), 0, "nothing to ask about");
    let runs = d
        .svc
        .distill_runs()
        .iter()
        .filter(|r| r.uri == uri("er1"))
        .count();
    assert_eq!(runs, 1, "one run, then it rests");
    assert!(d.distilled().is_empty());
    d.shutdown();
}

/// `n` pseudo-words of random syllables, so generated passages share few trigrams.
fn words(seed: u64, n: usize) -> String {
    const C: [&str; 17] = [
        "b", "d", "f", "g", "k", "l", "m", "n", "p", "r", "s", "t", "v", "z", "ch", "sh", "th",
    ];
    const V: [&str; 6] = ["a", "e", "i", "o", "u", "ai"];
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(1);
    let mut next = || {
        x = x
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (x >> 33) as usize
    };
    (0..n)
        .map(|_| {
            (0..2 + next() % 2)
                .map(|_| format!("{}{}", C[next() % C.len()], V[next() % V.len()]))
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Task 12b's flow under Task 12c's best set: one session of three main runs and twelve
/// subagent sources, every passage answered at p 0.95 as knowledge, with
/// `distill.max_per_subagent_run = 4`. The session never holds more than 16, nor more than 8
/// from subagents; a full session is still asked about every run, and its later runs keep
/// main-session memories by replacing subagent ones (a main passage outranks any subagent
/// report), each replaced one trashed by `distill:cap`.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_session_with_many_subagents_keeps_at_most_its_cap() {
    let config =
        "[judge]\nprovider = \"jev\"\n\n[distill]\nprovider = \"jev\"\nmax_per_subagent_run = 4\n";
    let d = Daemon::start(
        Opts {
            config,
            ..Opts::jev()
        },
        DistillScript::new(&[("Main fact", "fact"), ("Review finding", "decision")]),
    );
    *d.script.top.lock() = 0.95;
    let cwd = d.repo("shop").to_string_lossy().into_owned();
    let mut main = Transcript::default();
    let mut sent = 0;
    let mut agents = 0;
    // (main turns, subagents) per run; the fourth comes after the set is full.
    for (run, turns, subagents) in [(1u64, 3, 4), (2, 3, 4), (3, 4, 4), (4, 2, 1)] {
        for i in 0..turns {
            main.prompt(&format!("fl-p{run}-{i}"), &format!("Go on {run}.{i}."))
                .reply(
                    &format!("fl-a{run}-{i}"),
                    &format!("Main fact {run}.{i}: {}.", words(100 * run + i, 18)),
                );
        }
        d.send("shop", "fl1", &main, sent, "stop").await;
        sent = main.len();
        for _ in 0..subagents {
            agents += 1;
            let id = format!("ag{agents}");
            let mut sub = Transcript::subagent(&id);
            sub.prompt(
                &format!("{id}-p"),
                "Review this part of the change and report back.",
            )
            .reply(
                &format!("{id}-a"),
                &format!("Review finding {agents}: {}.", words(5_000 + agents, 30)),
            );
            let a = d
                .send_q(
                    TranscriptQuery {
                        agent: "claude-code".into(),
                        session: "fl1".into(),
                        subagent: Some(id.clone()),
                        offset: 0,
                        event: "subagent-stop".into(),
                        cwd: Some(cwd.clone()),
                        ..Default::default()
                    },
                    &sub.bytes,
                )
                .await;
            assert!(a.turns_stored >= 1, "{a:?}");
        }
        d.svc.capture_distill_now("fl1").await.unwrap();
        until("the run is judged", || {
            let runs = d.svc.distill_runs();
            runs.len() as u64 == run && d.state(&uri("fl1")).state == "done" && settled(&d)
        })
        .await;
        assert_eq!(
            d.script.distill_calls() as u64,
            run,
            "every run is asked about, a full session's too"
        );
        let got = d.svc.distill_runs().last().cloned().unwrap();
        let live: Vec<Distilled> = d
            .distilled()
            .into_iter()
            .filter(|m| m.status != "trashed" && m.status != "superseded")
            .collect();
        let key = |m: &Distilled| -> String {
            d.db()
                .query_row(
                    "SELECT idempotency_key FROM memories WHERE id = ?1",
                    [&m.id],
                    |r| r.get(0),
                )
                .unwrap()
        };
        let in_subagents = |m: &Distilled| -> bool {
            d.db()
                .query_row(
                    "SELECT count(*) FROM provenance p JOIN chunks ch ON ch.id = p.chunk_id
                     JOIN capture_state s ON s.source_id = ch.source_id
                     WHERE p.memory_id = ?1 AND s.parent_source_id IS NOT NULL",
                    [&m.id],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap()
                > 0
        };
        let subs = live.iter().filter(|m| in_subagents(m)).count();
        assert_eq!(
            subs,
            live.iter()
                .filter(|m| key(m).starts_with("distill:sub:"))
                .count(),
            "run {run}"
        );
        let mains = live.len() - subs;
        assert!(live.len() <= 16 && subs <= 8, "run {run}: {live:#?}");
        let cap_trashed: i64 = d
            .db()
            .query_row(
                "SELECT count(*) FROM events WHERE action = 'memory.forget' AND actor = 'distill:cap'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        match run {
            1 => assert_eq!((live.len(), mains, subs), (7, 3, 4), "{got:?}"),
            2 => assert_eq!((live.len(), mains, subs), (14, 6, 8), "{got:?}"),
            3 => {
                assert_eq!((live.len(), mains), (16, 10), "{got:?}");
                let asked = d.script.questions.lock().last().cloned().unwrap();
                assert_eq!(asked.len(), 8, "the full session is asked about all of it");
            }
            _ => assert_eq!((live.len(), mains), (16, 12), "{got:?}"),
        }
        assert_eq!(
            cap_trashed as usize,
            d.distilled().len() - live.len(),
            "every memory that left the set was trashed by distill:cap"
        );
    }
    let st = d.state(&uri("fl1"));
    assert_eq!(st.distill_ord, st.next_ord);
    d.shutdown();
}

/// The options offered in the last distillation request, per question in id order.
fn last_distill_options(script: &DistillScript) -> Vec<Vec<String>> {
    let bodies = script.bodies.lock();
    let body = bodies
        .iter()
        .rev()
        .find(|b| {
            serde_json::from_str::<serde_json::Value>(b).unwrap()["questions"]
                .as_object()
                .unwrap()
                .keys()
                .any(|k| is_distill_question(k))
        })
        .expect("a distillation request");
    let req: serde_json::Value = serde_json::from_str(body).unwrap();
    let mut questions: Vec<(&String, &serde_json::Value)> =
        req["questions"].as_object().unwrap().iter().collect();
    questions.sort_by_key(|(id, _)| id[1..].parse::<u32>().unwrap());
    questions
        .into_iter()
        .map(|(_, q)| {
            let mut options: Vec<String> =
                q["criteria"].as_object().unwrap().keys().cloned().collect();
            options.sort();
            options
        })
        .collect()
}

/// Task 12c, the controller's ruling P1 and M1: `max_per_session` (4 here) is the size of the
/// session's best set. A full session is still asked about each run; a better later passage
/// replaces the weakest held memory (trashed by `distill:cap`); a worse one is not stored; the
/// handoff of a compaction always enters, outside the room (final review B-I2), so it replaces
/// nothing; and a superseded memory holds no slot.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_session_keeps_its_best_memories() {
    let config =
        "[judge]\nprovider = \"jev\"\n\n[distill]\nprovider = \"jev\"\nmax_per_session = 4\n";
    let mut d = Daemon::start(
        Opts {
            config,
            ..Opts::jev()
        },
        DistillScript::new(&[
            ("Weak fact", "fact"),
            ("Strong fact", "fact"),
            ("Weaker fact", "fact"),
            ("Extra fact", "fact"),
            ("Where things stand:", "handoff"),
        ]),
    );
    *d.script.p_of.lock() = vec![
        ("Weak fact", 0.75),
        ("Strong fact", 0.95),
        ("Weaker fact", 0.72),
        ("Extra fact", 0.85),
        ("Where things stand:", 0.71),
    ];
    let mut t = Transcript::default();
    let mut turn = 0u64;
    let mut add = |t: &mut Transcript, what: &str| {
        turn += 1;
        t.prompt(&format!("bn-p{turn}"), &format!("Go on {turn}."))
            .reply(
                &format!("bn-a{turn}"),
                &format!("{what} {turn}: {}.", words(700 + turn, 18)),
            );
    };
    // The live distilled memories, each named by the first two words of its body.
    let live = |d: &Daemon| -> Vec<String> {
        let mut n: Vec<String> = d
            .distilled()
            .into_iter()
            .filter(|m| m.status != "trashed" && m.status != "superseded")
            .map(|m| m.body.split(' ').take(2).collect::<Vec<_>>().join(" "))
            .collect();
        n.sort();
        n
    };
    for _ in 0..4 {
        add(&mut t, "Weak fact");
    }
    d.send("shop", "bn1", &t, 0, "stop").await;
    d.svc.capture_distill_now("bn1").await.unwrap();
    until("the first run is judged", || {
        d.svc.distill_runs().len() == 1 && settled(&d)
    })
    .await;
    assert_eq!(live(&d), ["Weak fact"; 4]);

    // A full session is asked again: the better passages replace the weakest.
    let off = t.len();
    add(&mut t, "Strong fact");
    add(&mut t, "Strong fact");
    add(&mut t, "Weaker fact");
    d.send("shop", "bn1", &t, off, "stop").await;
    d.svc.capture_distill_now("bn1").await.unwrap();
    until("the second run is judged", || {
        d.svc.distill_runs().len() == 2 && d.distilled().len() == 6 && settled(&d)
    })
    .await;
    assert_eq!(d.script.distill_calls(), 2);
    let run = d.svc.distill_runs()[1].clone();
    assert_eq!((run.stored, run.capped), (2, 1), "{run:?}");
    assert_eq!(
        live(&d),
        ["Strong fact", "Strong fact", "Weak fact", "Weak fact"],
        "the weaker one is not stored"
    );
    let trashed: Vec<(String, String)> = d
        .db()
        .prepare(
            "SELECT m.status, e.actor FROM memories m JOIN events e ON e.target_id = m.id
             WHERE m.origin = 'distill' AND e.action = 'memory.forget' ORDER BY m.seq",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        trashed,
        [
            ("trashed".to_string(), "distill:cap".to_string()),
            ("trashed".to_string(), "distill:cap".to_string())
        ]
    );

    // A compaction: its handoff always enters, beside the set (it replaces nothing), and a
    // better fact replaces one of the weak ones.
    let off = t.len();
    add(&mut t, "Extra fact");
    t.prompt("bn-hp", "Where are we?").reply("bn-ha", HANDOFF);
    d.send("shop", "bn1", &t, off, "pre-compact").await;
    until("the closing run is judged", || {
        d.svc.distill_runs().len() == 3 && d.distilled().len() == 8 && settled(&d)
    })
    .await;
    assert_eq!(
        live(&d),
        [
            "Extra fact",
            "Strong fact",
            "Strong fact",
            "Weak fact",
            "Where things"
        ]
    );
    assert!(
        d.distilled()
            .iter()
            .any(|m| m.kind == "handoff" && m.status != "trashed")
    );

    // M1: a superseded memory holds no slot, so the next run adds without replacing.
    d.restart_with(
        "UPDATE memories SET status = 'superseded'
           WHERE origin = 'distill' AND body LIKE 'Extra fact%'",
    )
    .await;
    let off = t.len();
    add(&mut t, "Weaker fact");
    d.send("shop", "bn1", &t, off, "stop").await;
    let calls = d.script.distill_calls();
    d.svc.capture_distill_now("bn1").await.unwrap();
    until("the last run is judged", || {
        d.svc.distill_runs().len() == 1 && d.distilled().len() == 9 && settled(&d)
    })
    .await;
    assert_eq!(d.script.distill_calls(), calls + 1);
    let run = d.svc.distill_runs()[0].clone();
    assert_eq!((run.stored, run.capped), (1, 0), "{run:?}");
    assert_eq!(
        live(&d),
        [
            "Strong fact",
            "Strong fact",
            "Weak fact",
            "Weaker fact",
            "Where things"
        ]
    );
    assert_eq!(cap_trashes(&d), 3, "nothing more was evicted");
    d.shutdown();
}

/// The Task 12c addendum (pane 4): `distill:cap` never replaces a memory a person or an agent
/// touched; those still hold their slots. A memory an explicit exact copy promoted is no longer
/// distilled: it holds no slot. When no member that may go is weaker (here: every one is
/// protected), the newcomer is not stored, and the run's record counts it. A handoff is outside
/// the room (final review B-I2): it enters the full set without replacing anything, and one the
/// agent touched stays beside a newer one.
#[tokio::test(flavor = "multi_thread")]
async fn the_cap_never_replaces_what_a_person_or_an_agent_touched() {
    let config =
        "[judge]\nprovider = \"jev\"\n\n[distill]\nprovider = \"jev\"\nmax_per_session = 4\n";
    let d = Daemon::start(
        Opts {
            config,
            ..Opts::jev()
        },
        DistillScript::new(&[
            ("Weak fact", "fact"),
            ("Strong fact", "fact"),
            ("Extra fact", "fact"),
            ("Where things stand:", "handoff"),
            ("Where we are now:", "handoff"),
        ]),
    );
    *d.script.p_of.lock() = vec![
        ("Weak fact", 0.72),
        ("Strong fact", 0.95),
        ("Extra fact", 0.99),
        ("Where things stand:", 0.71),
        ("Where we are now:", 0.95),
    ];
    let mut t = Transcript::default();
    let mut turn = 0u64;
    let mut add = |t: &mut Transcript, what: &str| {
        turn += 1;
        t.prompt(&format!("pt-p{turn}"), &format!("Go on {turn}."))
            .reply(
                &format!("pt-a{turn}"),
                &format!("{what} {turn}: {}.", words(900 + turn, 18)),
            );
    };
    let live = |d: &Daemon| -> Vec<Distilled> {
        d.distilled()
            .into_iter()
            .filter(|m| m.status != "trashed" && m.status != "superseded")
            .collect()
    };
    let agent = || Author {
        agent: Some("claude-code".into()),
        ..Default::default()
    };
    for _ in 0..4 {
        add(&mut t, "Weak fact");
    }
    d.send("shop", "pt1", &t, 0, "stop").await;
    d.svc.capture_distill_now("pt1").await.unwrap();
    until("the first run is judged", || {
        d.svc.distill_runs().len() == 1 && settled(&d)
    })
    .await;
    let weak = live(&d);
    assert_eq!(weak.len(), 4);

    // The agent edits the first, cites the second as a fact's source, and saves the third again
    // word for word (which makes it the agent's); the fourth is left alone.
    d.svc
        .update(UpdateRequest {
            id: weak[0].id.clone(),
            update: MemoryUpdate {
                action: UpdateAction::Edit,
                title: Some("Weak fact, checked".into()),
                ..Default::default()
            },
            author: agent(),
        })
        .await
        .unwrap();
    d.svc
        .assert_fact(AssertFactRequest {
            subject: "shop".into(),
            predicate: "caches with".into(),
            object: "redis".into(),
            source_memory_id: Some(weak[1].id.clone()),
            author: agent(),
            ..Default::default()
        })
        .await
        .unwrap();
    d.svc
        .remember(RememberRequest {
            content: weak[2].body.clone(),
            title: Some(weak[2].title.clone()),
            kind: Some(alice_core::model::Kind::Fact),
            cwd: Some(d.repo("shop").to_string_lossy().into_owned()),
            author: agent(),
            ..Default::default()
        })
        .await
        .unwrap();
    let origin_of = |d: &Daemon, id: &str| -> (String, String) {
        d.db()
            .query_row(
                "SELECT origin, status FROM memories WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    };
    assert_ne!(
        origin_of(&d, &weak[2].id).0,
        "distill",
        "the copy promotes it"
    );

    // Three better passages: the promoted one left a free slot, and only the untouched one may
    // make room; the third is not stored.
    let off = t.len();
    for _ in 0..3 {
        add(&mut t, "Strong fact");
    }
    d.send("shop", "pt1", &t, off, "stop").await;
    d.svc.capture_distill_now("pt1").await.unwrap();
    until("the second run is judged", || {
        d.svc.distill_runs().len() == 2 && d.distilled().len() == 5 && settled(&d)
    })
    .await;
    let run = d.svc.distill_runs()[1].clone();
    assert_eq!((run.stored, run.capped), (2, 1), "{run:?}");
    let ids = |v: Vec<Distilled>| -> Vec<String> { v.into_iter().map(|m| m.id).collect() };
    let now = ids(live(&d));
    assert!(
        now.contains(&weak[0].id) && now.contains(&weak[1].id),
        "{now:?}"
    );
    assert!(!now.contains(&weak[3].id));
    assert_eq!(origin_of(&d, &weak[3].id).1, "trashed");
    let (origin, status) = origin_of(&d, &weak[2].id);
    assert_ne!((origin.as_str(), status.as_str()), ("distill", "trashed"));
    assert_ne!(status, "trashed");

    // A compaction: its handoff enters beside the full set; no strong passage leaves.
    let off = t.len();
    t.prompt("pt-hp", "Where are we?").reply("pt-ha", HANDOFF);
    d.send("shop", "pt1", &t, off, "pre-compact").await;
    until("the third run is judged", || {
        d.svc.distill_runs().len() == 3 && d.distilled().len() == 6 && settled(&d)
    })
    .await;
    let held = live(&d);
    assert_eq!(held.len(), 5);
    let handoff = held
        .iter()
        .find(|m| m.kind == "handoff")
        .unwrap()
        .id
        .clone();
    let strong: Vec<String> = held
        .iter()
        .filter(|m| m.body.starts_with("Strong fact"))
        .map(|m| m.id.clone())
        .collect();
    assert_eq!(strong.len(), 2);
    for (id, title) in [
        (&strong[0], "Strong fact, checked"),
        (&strong[1], "Strong fact, checked too"),
        (&handoff, "Where things stand, checked"),
    ] {
        d.svc
            .update(UpdateRequest {
                id: id.clone(),
                update: MemoryUpdate {
                    action: UpdateAction::Edit,
                    title: Some(title.into()),
                    ..Default::default()
                },
                author: agent(),
            })
            .await
            .unwrap();
    }
    until("the edits are judged", || settled(&d)).await;

    // Every member is protected now: a better fact replaces nothing and is not stored (the run
    // counts it). A later compaction's handoff is stored, and the one the agent touched stays.
    let trashed_before = d
        .distilled()
        .iter()
        .filter(|m| m.status == "trashed")
        .count();
    let off = t.len();
    add(&mut t, "Extra fact");
    t.prompt("pt-hp2", "And now?").reply(
        "pt-ha2",
        "Where we are now: the redis cache is checked, and next we size its memory for the nightly load.",
    );
    d.send("shop", "pt1", &t, off, "pre-compact").await;
    until("the last run is over", || d.svc.distill_runs().len() == 4).await;
    let run = d.svc.distill_runs()[3].clone();
    assert!(run.questions > 0, "{run:?}");
    assert_eq!((run.stored, run.capped), (1, 1), "{run:?}");
    until("the newer handoff is judged", || settled(&d)).await;
    let newer = d
        .distilled()
        .into_iter()
        .find(|m| m.body.starts_with("Where we are now"))
        .unwrap()
        .id;
    let mut after = ids(live(&d));
    let mut want = vec![
        weak[0].id.clone(),
        weak[1].id.clone(),
        strong[0].clone(),
        strong[1].clone(),
        handoff,
        newer,
    ];
    after.sort();
    want.sort();
    assert_eq!(after, want);
    assert_eq!(
        d.distilled()
            .iter()
            .filter(|m| m.status == "trashed")
            .count(),
        trashed_before
    );
    d.shutdown();
}

/// The controller's ruling on review I1 (option b, Task 12c fix round 1): eviction waits for the
/// judge. A newcomer that outranks a full set's weakest is written without evicting anything; one
/// the judge then trashes as a duplicate, or one that supersedes a member, evicts nothing, so the
/// set's unique weakest memory stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_newcomer_the_judge_trashes_or_that_supersedes_a_member_evicts_nothing() {
    const DUP: &str = "warmed by the night job with the tide data";
    const BETA: &str = "berth planner reads the tide table";
    let config =
        "[judge]\nprovider = \"jev\"\n\n[distill]\nprovider = \"jev\"\nmax_per_session = 3\n";
    let d = Daemon::start(
        Opts {
            config,
            ..Opts::jev()
        },
        DistillScript::new(&[
            ("Alpha note", "fact"),
            ("Beta note", "fact"),
            ("Gamma note", "fact"),
            ("Repeat note", "fact"),
            ("Refine note", "fact"),
        ]),
    );
    *d.script.p_of.lock() = vec![
        ("Alpha note", 0.72),
        ("Beta note", 0.9),
        ("Gamma note", 0.85),
        ("Repeat note", 0.95),
        ("Refine note", 0.95),
    ];
    d.script.relate(DUP, "duplicate");
    d.script.relate(BETA, "updates");
    let mut t = Transcript::default();
    t.prompt("ev-p1", "Where does the crane schedule live?")
        .reply(
            "ev-a1",
            "Alpha note: the harbour crane schedule lives in the ops folder and changes every week.",
        )
        .prompt("ev-p2", "How does the berth planner work?")
        .reply(
            "ev-a2",
            &format!("Beta note: the {BETA} from the shared drive before each shift."),
        )
        .prompt("ev-p3", "When do invoices go out?")
        .reply(
            "ev-a3",
            "Gamma note: invoices for the dock workers go out on Fridays through the billing service.",
        );
    d.send("shop", "ev1", &t, 0, "stop").await;
    d.svc.capture_distill_now("ev1").await.unwrap();
    until("the first run is judged", || {
        d.distilled().len() == 3 && settled(&d)
    })
    .await;
    // The agent saved the cache fact itself.
    let saved = d
        .svc
        .remember(RememberRequest {
            content: format!("The berth tracker cache is {DUP}."),
            title: Some("Berth tracker cache".into()),
            kind: Some(alice_core::model::Kind::Fact),
            cwd: Some(d.repo("shop").to_string_lossy().into_owned()),
            ..Default::default()
        })
        .await
        .unwrap()
        .id
        .expect("a new memory");
    until("the agent's memory is judged", || {
        d.db()
            .query_row(
                "SELECT judge_state = 'done' FROM memories WHERE id = ?1",
                [&saved],
                |r| r.get::<_, bool>(0),
            )
            .unwrap()
    })
    .await;

    // A restatement of it outranks the weakest member; the judge trashes it as the agent's
    // duplicate, and the weakest member stays.
    let off = t.len();
    t.prompt("ev-p4", "Remind me about the cache?").reply(
        "ev-a4",
        &format!("Repeat note: the berth tracker cache is {DUP}."),
    );
    d.send("shop", "ev1", &t, off, "stop").await;
    d.svc.capture_distill_now("ev1").await.unwrap();
    until("the second run is judged", || {
        d.distilled().len() == 4 && settled(&d)
    })
    .await;
    assert_eq!(status_of(&d, "Repeat note"), "trashed");
    assert_ne!(
        status_of(&d, "Alpha note"),
        "trashed",
        "the unique member stays"
    );
    assert_eq!(cap_trashes(&d), 0);
    assert_eq!(
        d.capture_health().await.distill_dropped_24h,
        1,
        "a duplicate is a drop"
    );

    // A refinement of a member supersedes it: the set is back to its size, nothing is evicted.
    let off = t.len();
    t.prompt("ev-p5", "Anything new on the planner?").reply(
        "ev-a5",
        &format!("Refine note: the {BETA} from the shared drive before each shift and again after each storm."),
    );
    d.send("shop", "ev1", &t, off, "stop").await;
    d.svc.capture_distill_now("ev1").await.unwrap();
    until("the third run is judged", || {
        d.distilled().len() == 5 && settled(&d)
    })
    .await;
    assert_eq!(status_of(&d, "Beta note"), "superseded");
    assert_ne!(status_of(&d, "Refine note"), "trashed");
    assert_ne!(status_of(&d, "Alpha note"), "trashed");
    assert_eq!(cap_trashes(&d), 0);
    d.shutdown();
}

/// Review I1, option b: while the judge is out, a newcomer over a full set waits (`retry`) and
/// evicts nothing. Once the judge finds it live, the weakest member that may go leaves, trashed by
/// `distill:cap` in the judgement's op: here not the weakest one, which the agent edited.
#[tokio::test(flavor = "multi_thread")]
async fn a_live_newcomer_evicts_the_weakest_unprotected_member_once_judged() {
    let config =
        "[judge]\nprovider = \"jev\"\n\n[distill]\nprovider = \"jev\"\nmax_per_session = 3\n";
    let d = Daemon::start(
        Opts {
            config,
            judge_retry_base: Some(Duration::from_millis(50)),
            ..Opts::jev()
        },
        DistillScript::new(&[
            ("Alpha note", "fact"),
            ("Beta note", "fact"),
            ("Gamma note", "fact"),
            ("Delta note", "fact"),
        ]),
    );
    *d.script.p_of.lock() = vec![
        ("Alpha note", 0.72),
        ("Beta note", 0.75),
        ("Gamma note", 0.9),
        ("Delta note", 0.95),
    ];
    let mut t = Transcript::default();
    t.prompt("lv-p1", "Where does the crane schedule live?")
        .reply(
            "lv-a1",
            "Alpha note: the harbour crane schedule lives in the ops folder and changes every week.",
        )
        .prompt("lv-p2", "Who signs the berth plans?")
        .reply(
            "lv-a2",
            "Beta note: the harbour master signs the berth plans before the morning briefing.",
        )
        .prompt("lv-p3", "When do invoices go out?")
        .reply(
            "lv-a3",
            "Gamma note: invoices for the dock workers go out on Fridays through the billing service.",
        );
    d.send("shop", "lv1", &t, 0, "stop").await;
    d.svc.capture_distill_now("lv1").await.unwrap();
    until("the first run is judged", || {
        d.distilled().len() == 3 && settled(&d)
    })
    .await;
    let alpha = d
        .distilled()
        .into_iter()
        .find(|m| m.body.starts_with("Alpha note"))
        .unwrap()
        .id;
    d.svc
        .update(UpdateRequest {
            id: alpha.clone(),
            update: MemoryUpdate {
                action: UpdateAction::Edit,
                title: Some("Crane schedule, checked".into()),
                ..Default::default()
            },
            author: Author {
                agent: Some("claude-code".into()),
                ..Default::default()
            },
        })
        .await
        .unwrap();
    until("the edit is judged", || settled(&d)).await;

    d.script.set_judge_down(true);
    let off = t.len();
    t.prompt("lv-p4", "Which crane is the fastest?").reply(
        "lv-a4",
        "Delta note: the north quay crane is the fastest and takes the container ships first.",
    );
    d.send("shop", "lv1", &t, off, "stop").await;
    d.svc.capture_distill_now("lv1").await.unwrap();
    until("the newcomer waits for the judge", || {
        d.distilled()
            .iter()
            .any(|m| m.body.starts_with("Delta note") && m.judge_state == "retry")
    })
    .await;
    assert_eq!(cap_trashes(&d), 0, "nothing is evicted before the judge");
    for phrase in ["Alpha note", "Beta note", "Gamma note"] {
        assert_ne!(status_of(&d, phrase), "trashed", "{phrase}");
    }

    d.script.set_judge_down(false);
    until("the newcomer is judged", || {
        d.distilled().len() == 4 && settled(&d)
    })
    .await;
    assert_eq!(status_of(&d, "Beta note"), "trashed");
    assert_ne!(
        status_of(&d, "Alpha note"),
        "trashed",
        "the agent edited it"
    );
    assert_ne!(status_of(&d, "Delta note"), "trashed");
    let actor: String = d
        .db()
        .query_row(
            "SELECT e.actor FROM events e JOIN memories m ON m.id = e.target_id
             WHERE e.action = 'memory.forget' AND m.body LIKE 'Beta note%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(actor, "distill:cap");
    assert_eq!(cap_trashes(&d), 1);
    // Final review B M6: a cap eviction is no drop (spec §8.4: duplicates and uncertain ones).
    assert_eq!(d.capture_health().await.distill_dropped_24h, 0);
    assert_eq!(d.svc.stats().await.unwrap().distill_dropped_today, 0);
    d.shutdown();
}

/// Every distilled memory has its judgement (`judge_state = 'done'`).
fn settled(d: &Daemon) -> bool {
    d.distilled().iter().all(|m| m.judge_state == "done")
}

/// The trashes that made room in a session's best set (`distill:cap`).
fn cap_trashes(d: &Daemon) -> i64 {
    d.db()
        .query_row(
            "SELECT count(*) FROM events WHERE actor = 'distill:cap' AND action = 'memory.forget'",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

/// The status of the distilled memory whose body starts with `phrase`.
fn status_of(d: &Daemon, phrase: &str) -> String {
    d.distilled()
        .into_iter()
        .find(|m| m.body.starts_with(phrase))
        .unwrap_or_else(|| panic!("no distilled memory starts with {phrase}"))
        .status
}

/// Task 12d: a session's room grows with its captured turns. With a base of 2, a cap of 10 and
/// 101 turns the room is 10, so four kept passages all stay, through the run's placement and
/// the judge's eviction alike; at 100 turns the room would be 2.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_sessions_room_grows_with_its_turns() {
    let config = "[judge]\nprovider = \"jev\"\n\n[distill]\nprovider = \"jev\"\nmax_per_session = 2\nmax_per_session_cap = 10\n";
    let d = Daemon::start(
        Opts {
            config,
            ..Opts::jev()
        },
        DistillScript::new(&[("Main fact", "fact")]),
    );
    let mut t = Transcript::default();
    for i in 0..101u64 {
        let reply = if i < 4 {
            format!("Main fact {i}: {}.", words(600 + i, 18))
        } else {
            "Done.".to_string()
        };
        t.prompt(&format!("rg-p{i}"), &format!("Go on {i}."))
            .reply(&format!("rg-a{i}"), &reply);
    }
    d.send("shop", "rg1", &t, 0, "stop").await;
    d.svc.capture_distill_now("rg1").await.unwrap();
    until("the session is distilled and judged", || {
        d.state(&uri("rg1")).state == "done" && d.distilled().len() == 4 && settled(&d)
    })
    .await;
    let turns: i64 = d
        .db()
        .query_row("SELECT count(*) FROM capture_turns", [], |r| r.get(0))
        .unwrap();
    assert_eq!(turns, 101);
    let live = d
        .distilled()
        .iter()
        .filter(|m| m.status != "trashed" && m.status != "superseded")
        .count();
    assert_eq!(live, 4, "{:?}", d.distilled());
    assert_eq!(cap_trashes(&d), 0);
    d.shutdown();
}

/// Task 12d, from re-check 2: a distilled title never holds a redaction marker, even when the
/// project gained a rule after the capture. The passage's first sentence names the ticket, so the
/// title is redacted when the memory is written: the title becomes the passage's first sentence
/// without a marker, and the body keeps its marker.
#[tokio::test(flavor = "multi_thread")]
async fn a_distilled_title_never_holds_a_redaction_marker() {
    let d = Daemon::start(
        Opts::jev(),
        DistillScript::new(&[("rotation ticket", "fact")]),
    );
    let mut t = Transcript::default();
    t.prompt("rd-p1", "Where is the key rotation tracked?").reply(
        "rd-a1",
        "The key rotation ticket TCK-48213 tracks the vault move for the deploy tokens. It closes after the release.",
    );
    d.send("shop", "rd1", &t, 0, "stop").await;
    std::fs::write(
        d.repo("shop").join(".alice.toml"),
        "[privacy]\ncustom_patterns = [{ name = \"ticket\", regex = \"TCK-[0-9]{4,}\" }]\n",
    )
    .unwrap();
    let shop = alice_core::store::projects::tree_of(&d.db(), "shop").unwrap();
    until("the daemon holds the shop rule", || {
        !d.svc
            .settings_handle()
            .project_privacy(shop.as_ref())
            .custom_patterns
            .is_empty()
    })
    .await;
    d.svc.capture_distill_now("rd1").await.unwrap();
    until("the passage is distilled", || d.distilled().len() == 1).await;
    let m = d.distilled().remove(0);
    assert!(
        m.body.contains("[REDACTED:custom:ticket]") && !m.body.contains("TCK-48213"),
        "{m:?}"
    );
    assert_eq!(m.title, "It closes after the release.");
    d.shutdown();
}

/// Task 12b review, M3: a session's kept memories are counted by their author (the session and
/// the agent, which a subagent's memories share with their session), not by provenance, so raw
/// retention deleting the session's chunks does not give a full session fresh room: its next
/// run is asked about (Task 12c), and the set stays at its size.
#[tokio::test(flavor = "multi_thread")]
async fn raw_retention_does_not_reset_a_sessions_cap() {
    let config = "[judge]\nprovider = \"jev\"\n\n[distill]\nprovider = \"jev\"\nmax_per_session = 3\n\n[capture]\nraw_retention = \"30d\"\n";
    let mut d = Daemon::start(
        Opts {
            config,
            ..Opts::jev()
        },
        DistillScript::new(&[("Main fact", "fact")]),
    );
    let mut t = Transcript::default();
    for i in 0..3u64 {
        t.prompt(&format!("rr-p{i}"), &format!("Go on {i}.")).reply(
            &format!("rr-a{i}"),
            &format!("Main fact {i}: {}.", words(400 + i, 18)),
        );
    }
    d.send("shop", "rr1", &t, 0, "stop").await;
    d.svc.capture_distill_now("rr1").await.unwrap();
    until("the first run is over", || d.svc.distill_runs().len() == 1).await;
    assert_eq!(d.distilled().len(), 3, "the set is full");
    // The session's chunks age out, and their provenance with them.
    d.restart_with(&format!(
        "UPDATE chunks SET created_at = '{0}'
           WHERE source_id IN (SELECT source_id FROM capture_state);
         UPDATE capture_state SET created_at = '{1}';",
        hours_ago(40 * 24),
        hours_ago(41 * 24)
    ))
    .await;
    d.svc
        .run_job(alice_daemon::maintenance::Job::CaptureRetention)
        .await
        .unwrap();
    until("retention empties the session", || {
        d.chunks_with(&uri("rr1"), "").is_empty()
    })
    .await;
    let provenance: i64 = d
        .db()
        .query_row("SELECT count(*) FROM provenance", [], |r| r.get(0))
        .unwrap();
    assert_eq!(provenance, 0, "the memories lost their provenance");

    let off = t.len();
    for i in 3..6u64 {
        t.prompt(&format!("rr-p{i}"), &format!("Go on {i}.")).reply(
            &format!("rr-a{i}"),
            &format!("Main fact {i}: {}.", words(400 + i, 18)),
        );
    }
    d.send("shop", "rr1", &t, off, "stop").await;
    let calls = d.script.distill_calls();
    let runs = d.svc.distill_runs().len();
    d.svc.capture_distill_now("rr1").await.unwrap();
    until("the next run is judged", || {
        d.svc.distill_runs().len() > runs && settled(&d)
    })
    .await;
    assert_eq!(
        d.script.distill_calls(),
        calls + 1,
        "a full session is asked"
    );
    let live = d
        .distilled()
        .into_iter()
        .filter(|m| m.status != "trashed")
        .count();
    assert_eq!(live, 3, "still full, not refilled: {:?}", d.distilled());
    d.shutdown();
}

/// Task 12b, ruling F4: the worker hands the project's names to the routing guard. A preference
/// of the user's that names the repository's folder (`Shop_Front`, whose slug is not that) stays
/// in the project; one that names nothing of it goes to `global`.
#[tokio::test(flavor = "multi_thread")]
async fn a_users_preference_that_names_the_repository_stays_in_it() {
    let d = Daemon::start(
        Opts::jev(),
        DistillScript::new(&[
            ("Shop_Front changelog", "preference_user"),
            ("always answer in British English", "preference_user"),
        ]),
    );
    let mut t = Transcript::default();
    t.prompt("pr-p1", "Go on.")
        .reply(
            "pr-a1",
            "Noted: keep the Shop_Front changelog in English and Thai, and update both in the same commit.",
        )
        .prompt("pr-p2", "And one more.")
        .reply(
            "pr-a2",
            "Understood: from now on I will always answer in British English in every project, including code comments and commit messages.",
        );
    d.send("Shop_Front", "pr1", &t, 0, "session-end").await;
    until("the session is distilled", || {
        d.state(&uri("pr1")).state == "done"
    })
    .await;
    let mems = d.distilled();
    assert_eq!(mems.len(), 2, "{mems:?}");
    let project = |needle: &str| -> String {
        mems.iter()
            .find(|m| m.body.contains(needle))
            .unwrap_or_else(|| panic!("{needle}: {mems:?}"))
            .project
            .clone()
    };
    assert_ne!(project("Shop_Front changelog"), "global", "{mems:?}");
    assert!(
        !project("Shop_Front changelog").contains('_'),
        "the slug is not the folder's name"
    );
    assert_eq!(project("British English"), "global");
    d.shutdown();
}

/// Task 12b review 2: a closing run whose last turns hold a handoff the agent already saved
/// (`remember`) offers `already_saved` beside `handoff`, and the distilled copy is not kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_remembered_handoff_is_not_distilled_again() {
    let d = Daemon::start(
        Opts::jev(),
        DistillScript::new(&[
            ("Main fact", "fact"),
            ("Where things stand:", "already_saved"),
        ]),
    );
    let mut t = Transcript::default();
    t.prompt("rh-p4", "Go on 4.")
        .reply("rh-a4", &format!("Main fact 4: {}.", words(604, 18)))
        .prompt("rh-p5", "Save where we are, please.")
        .tool(
            "rh-t5",
            "toolu_rh5",
            "mcp__alice__remember",
            json!({"title": "Cache work: config written down, restart moves next", "content": HANDOFF, "kind": "handoff"}),
        )
        .tool_result("rh-r5", "toolu_rh5", "saved")
        .reply("rh-a5", HANDOFF);
    d.send("shop", "rh1", &t, 0, "pre-compact").await;
    until("the closing run is over", || {
        d.svc.distill_runs().len() == 1
    })
    .await;
    assert_eq!(d.script.distill_calls(), 1);
    let asked = d.script.questions();
    let options = last_distill_options(&d.script);
    assert!(
        asked.iter().any(|q| q.contains("Where things stand:")),
        "the handoff passage was asked about"
    );
    assert!(
        options.iter().any(|o| o.contains(&"handoff".to_string())
            && o.contains(&"already_saved".to_string())),
        "{options:?}"
    );
    let kinds: Vec<String> = d.distilled().into_iter().map(|m| m.kind).collect();
    assert_eq!(kinds, ["fact"], "the saved handoff is not kept again");
    assert_eq!(d.state(&uri("rh1")).state, "done");
    d.shutdown();
}

// ---- Task 11b ----

/// Task 11b (a) and (b): the agent saved two user-wide preferences in the session's project
/// (`shop`), and the same preferences were distilled as `preference_user` into `global` (the
/// local filter and `already_saved` did not catch them, as three such items in the Task 13
/// evaluation were not). The judge compares each one with its source project's memories too and
/// trashes it as a duplicate of the agent's copy: one the judge calls a duplicate, one it calls
/// an update (a distilled memory never replaces an explicit one). The agent's memories stay.
#[tokio::test(flavor = "multi_thread")]
async fn a_users_preference_the_agent_saved_in_the_project_is_trashed_as_its_duplicate() {
    const BRITISH: &str = "always answer in British English";
    const TABS: &str = "always use tabs for indentation";
    let d = Daemon::start(
        Opts::jev(),
        DistillScript::new(&[(BRITISH, "preference_user"), (TABS, "preference_user")]),
    );
    d.script.relate(BRITISH, "duplicate");
    d.script.relate(TABS, "updates");
    let mut saved = Vec::new();
    for (title, phrase) in [
        ("Answer in British English", BRITISH),
        ("Indent with tabs", TABS),
    ] {
        let m = d
            .svc
            .remember(RememberRequest {
                content: format!("The owner wants me to {phrase}, in every project."),
                title: Some(title.into()),
                kind: Some(alice_core::model::Kind::Preference),
                cwd: Some(d.repo("shop").to_string_lossy().into_owned()),
                ..Default::default()
            })
            .await
            .unwrap();
        saved.push((phrase, m.id.expect("a new memory")));
    }
    let judged = |id: &str| -> bool {
        d.db()
            .query_row(
                "SELECT judge_state = 'done' FROM memories WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap()
    };
    until("the agent's memories are judged", || {
        saved.iter().all(|(_, id)| judged(id))
    })
    .await;

    let mut t = Transcript::default();
    t.prompt(
        "pd-p1",
        "Please keep the wording consistent everywhere you write.",
    )
    .reply(
        "pd-a1",
        "Understood: from now on I will always answer in British English in every project, including code comments and commit messages.",
    )
    .prompt("pd-p2", "And the indentation, how should new files look?")
    .reply(
        "pd-a2",
        "Noted: I will always use tabs for indentation in every project, with a tab width of four where an editor asks.",
    );
    d.send("shop", "pd1", &t, 0, "session-end").await;
    until("both distilled preferences are judged", || {
        let m = d.distilled();
        m.len() == 2 && m.iter().all(|m| m.judge_state == "done")
    })
    .await;
    let c = d.db();
    for m in d.distilled() {
        assert_eq!(
            (m.kind.as_str(), m.project.as_str(), m.status.as_str()),
            ("preference", "global", "trashed"),
            "{m:?}"
        );
        let (_, survivor) = saved
            .iter()
            .find(|(phrase, _)| m.body.contains(phrase))
            .unwrap_or_else(|| panic!("a distilled copy of a saved preference: {m:?}"));
        let to: String = c
            .query_row(
                "SELECT to_id FROM links WHERE from_id = ?1 AND type = 'duplicate_of'",
                [&m.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(&to, survivor, "{m:?}");
    }
    let live: i64 = c
        .query_row(
            "SELECT count(*) FROM memories WHERE origin = 'agent' AND status = 'active'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(live, 2, "the agent's memories stay");
    let reviews: i64 = c
        .query_row("SELECT count(*) FROM review_items", [], |r| r.get(0))
        .unwrap();
    assert_eq!(reviews, 0, "nothing is asked");
    d.shutdown();
}

/// Final review B-I1 (spec §6.6, R19), the order §11.3's doubles never measure: a session is
/// distilled first, and then the agent saves the same lessons in its own words. Jev, unsure,
/// calls the agent's decision a duplicate of the distilled one at 0.6 and its bugfix an update
/// of the distilled one at 0.7, both between `judge.review_threshold` and
/// `judge.auto_apply_threshold`. The agent's memories win, and nobody is asked: the distilled
/// decision goes to the trash as the agent's duplicate, the distilled bugfix is superseded by
/// the agent's, and no review item is opened.
#[tokio::test(flavor = "multi_thread")]
async fn an_explicit_memory_saved_after_distilling_wins_without_a_question() {
    const PNPM: &str = "pnpm workspaces";
    const CLOCK: &str = "clock mock";
    let d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    d.script.relate_p(PNPM, "duplicate", 0.6);
    d.script.relate_p(CLOCK, "updates", 0.7);
    let t = decision_and_bugfix("xa1");
    d.send("shop", "xa1", &t, 0, "session-end").await;
    until("both distilled memories are judged", || {
        d.distilled().len() == 2 && settled(&d)
    })
    .await;
    assert!(d.distilled().iter().all(|m| m.status == "active"));

    let mut saved = Vec::new();
    for (title, content, kind) in [
        (
            "Use pnpm workspaces",
            "The workspace uses pnpm workspaces for every package, since npm hoisting broke the lockfile.",
            alice_core::model::Kind::Decision,
        ),
        (
            "Reset the clock mock",
            "The lease renewal test needs the clock mock reset in the shared setup hook, or its expiry check reads a stale time.",
            alice_core::model::Kind::Bugfix,
        ),
    ] {
        let m = d
            .svc
            .remember(RememberRequest {
                content: content.into(),
                title: Some(title.into()),
                kind: Some(kind),
                cwd: Some(d.repo("shop").to_string_lossy().into_owned()),
                ..Default::default()
            })
            .await
            .unwrap();
        saved.push(m.id.expect("a new memory"));
    }
    let judged = |id: &str| -> bool {
        d.db()
            .query_row(
                "SELECT judge_state = 'done' FROM memories WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap()
    };
    until("the agent's memories are judged", || {
        saved.iter().all(|id| judged(id))
    })
    .await;

    let c = d.db();
    let link = |from: &str, to: &str, kind: &str| -> i64 {
        c.query_row(
            "SELECT count(*) FROM links WHERE from_id = ?1 AND to_id = ?2 AND type = ?3",
            [from, to, kind],
            |r| r.get(0),
        )
        .unwrap()
    };
    let mems = d.distilled();
    let decision = mems.iter().find(|m| m.body.contains(PNPM)).unwrap();
    let bugfix = mems.iter().find(|m| m.body.contains(CLOCK)).unwrap();
    assert_eq!(decision.status, "trashed", "{decision:?}");
    assert_eq!(link(&decision.id, &saved[0], "duplicate_of"), 1);
    assert_eq!(bugfix.status, "superseded", "{bugfix:?}");
    assert_eq!(link(&saved[1], &bugfix.id, "supersedes"), 1);
    let live: i64 = c
        .query_row(
            "SELECT count(*) FROM memories WHERE origin = 'agent' AND status = 'active'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(live, 2, "the agent's memories stay");
    let reviews: i64 = c
        .query_row("SELECT count(*) FROM review_items", [], |r| r.get(0))
        .unwrap();
    assert_eq!(reviews, 0, "nothing is asked");
    d.shutdown();
}

/// Task 11b (c), spec §6.2 and §10: a stale end makes the session due, as a session end does,
/// when it captured within the last 7 days plus the stale age. One captured 2 days ago is
/// distilled as a closed session (its handoff is offered); one captured 30 days ago is ended but
/// not marked, so turning capture or distillation on makes no backlog. The quiet trigger is held
/// off (a year of quiet), so only the stale end can mark them. `tenant`: the distill worker's
/// stale end on a server tenant; otherwise the local sweep's end of a source it cannot read (an
/// upload on a local daemon has no transcript path, so there is no final pass).
async fn a_stale_end_makes_a_recent_session_due(tenant: bool) {
    let mut d = Daemon::start(
        Opts {
            tenant,
            idle: Some(Duration::from_secs(365 * 24 * 3600)),
            ..Opts::jev()
        },
        DistillScript::new(ANSWERS),
    );
    for s in ["sr1", "so1"] {
        let mut t = one_decision(s);
        t.prompt(
            &format!("{s}-p2"),
            "Where do we stand with the cache work right now?",
        )
        .reply(&format!("{s}-a2"), HANDOFF);
        d.send("shop", s, &t, 0, "stop").await;
    }
    d.restart_with(&format!(
        "UPDATE capture_state SET last_capture_at = '{0}', created_at = '{0}' WHERE session_id = 'sr1';
         UPDATE capture_state SET last_capture_at = '{1}', created_at = '{1}' WHERE session_id = 'so1';",
        hours_ago(48),
        hours_ago(30 * 24)
    ))
    .await;
    until("both silent sessions are ended", || {
        d.state(&uri("sr1")).ended && d.state(&uri("so1")).ended
    })
    .await;
    settle().await;
    let recent = d.state(&uri("sr1"));
    assert!(
        matches!(recent.state.as_str(), "due" | "done"),
        "the stale end made the recent session due: {recent:?}"
    );
    until("the recent session is distilled", || {
        d.state(&uri("sr1")).state == "done"
    })
    .await;
    let kinds: Vec<String> = d.distilled().into_iter().map(|m| m.kind).collect();
    assert_eq!(
        kinds,
        ["decision", "handoff"],
        "a closed session offers its handoff"
    );
    let old = d.state(&uri("so1"));
    assert_eq!(
        (old.state.as_str(), old.distill_ord),
        ("idle", 0),
        "a month-old session waits to be asked: {old:?}"
    );
    assert_eq!(d.script.distill_calls(), 1, "one run, the recent session's");
    d.shutdown();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_sweeps_stale_end_makes_a_recent_session_due() {
    a_stale_end_makes_a_recent_session_due(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_tenant_stale_end_makes_a_recent_session_due() {
    a_stale_end_makes_a_recent_session_due(true).await;
}

/// Task 11b review (M1): the sweep's final pass of a stale transcript is windowed too. It makes
/// the session due only when the session captured within the last 7 days plus the stale age (8
/// days by default), so a long downtime or a restored backup makes no backlog. A session last
/// captured 2 days ago is distilled as a closed one; one last captured 30 days ago is ended by
/// the same final pass but not marked. The quiet trigger is held off (a year of quiet).
#[tokio::test(flavor = "multi_thread")]
async fn the_sweeps_final_pass_makes_only_a_recent_session_due() {
    let mut d = Daemon::start(
        Opts {
            idle: Some(Duration::from_secs(365 * 24 * 3600)),
            ..Opts::jev()
        },
        DistillScript::new(ANSWERS),
    );
    let mut paths = Vec::new();
    for s in ["fr1", "fo1"] {
        let mut t = one_decision(s);
        t.prompt(
            &format!("{s}-p2"),
            "Where do we stand with the cache work right now?",
        )
        .reply(&format!("{s}-a2"), HANDOFF);
        let path = d.write_transcript(s, &t);
        d.notify("shop", s, &path, "stop").await;
        until("the session is captured", || {
            d.has_state(&uri(s)) && d.state(&uri(s)).byte_offset == t.len() as i64
        })
        .await;
        paths.push(path);
    }
    d.restart_with(&format!(
        "UPDATE capture_state SET last_capture_at = '{0}', created_at = '{0}' WHERE session_id = 'fr1';
         UPDATE capture_state SET last_capture_at = '{1}', created_at = '{1}' WHERE session_id = 'fo1';",
        hours_ago(48),
        hours_ago(30 * 24)
    ))
    .await;
    // The transcripts go stale: the sweep makes a final pass of each and ends it.
    age(&paths[0], Duration::from_secs(48 * 3600));
    age(&paths[1], Duration::from_secs(30 * 24 * 3600));
    until("the sweep ends both sessions", || {
        d.state(&uri("fr1")).ended && d.state(&uri("fo1")).ended
    })
    .await;
    settle().await;
    let recent = d.state(&uri("fr1"));
    assert!(
        matches!(recent.state.as_str(), "due" | "done"),
        "the final pass made the recent session due: {recent:?}"
    );
    until("the recent session is distilled", || {
        d.state(&uri("fr1")).state == "done"
    })
    .await;
    let kinds: Vec<String> = d.distilled().into_iter().map(|m| m.kind).collect();
    assert_eq!(kinds, ["decision", "handoff"]);
    let old = d.state(&uri("fo1"));
    assert_eq!(
        (old.state.as_str(), old.distill_ord),
        ("idle", 0),
        "a month-old session waits to be asked: {old:?}"
    );
    assert_eq!(d.script.distill_calls(), 1, "one run, the recent session's");
    d.shutdown();
}

/// Task 11b (pane 2's note): `alice capture distill` on a backfilled session distils its
/// subagents with it, and they leave `skipped_backfill` as the session does, so `alice capture
/// status` no longer shows them waiting to be asked.
#[tokio::test(flavor = "multi_thread")]
async fn asking_for_a_backfilled_session_revives_its_subagents_too() {
    let mut d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    session_with_subagent(&d, "bs1", "agb", "shop").await;
    let sub_uri = format!("{}:agent:agb", uri("bs1"));
    // As a backfill registers them (Task 18b).
    d.restart_with("UPDATE capture_state SET distill_state = 'skipped_backfill'")
        .await;
    settle().await;
    assert_eq!(d.state(&sub_uri).state, "skipped_backfill");
    assert_eq!(d.script.distill_calls(), 0);

    d.svc.capture_distill_now("bs1").await.unwrap();
    until("asked, the session is distilled with its subagent", || {
        let sub = d.state(&sub_uri);
        d.state(&uri("bs1")).state == "done" && sub.distill_ord == sub.next_ord
    })
    .await;
    assert_eq!(
        d.state(&sub_uri).state,
        "idle",
        "the subagent is no longer backfilled"
    );
    let mut kinds: Vec<String> = d.distilled().into_iter().map(|m| m.kind).collect();
    kinds.sort();
    assert_eq!(kinds, ["decision", "fact"]);
    d.shutdown();
}

// ---------------------------------------------------------------------------------------
// Session labels and bounds (Alula design `alice-core`, AL-2): what a session's launcher
// declared is kept for the session, so what is distilled from it later, with no request of the
// session's at hand, carries its labels and stays within its bounds.
// ---------------------------------------------------------------------------------------

fn declared(pairs: &[(&str, &str)]) -> SessionDeclared {
    let get = |k: &str| {
        pairs
            .iter()
            .find(|(name, _)| *name == k)
            .map(|(_, v)| v.to_string())
    };
    SessionDeclared {
        session: get("session"),
        topics: get("topics"),
        read_scope: get("read_scope"),
        write: get("write"),
        share: get("share"),
    }
}

fn headers_audience(pairs: &[(&str, &str)]) -> alice_daemon::gate::Audience {
    let mut h = axum::http::HeaderMap::new();
    for (k, v) in pairs {
        h.append(
            axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            axum::http::HeaderValue::from_str(v).unwrap(),
        );
    }
    alice_daemon::gate::Audience::from_headers(&h)
}

impl Daemon {
    /// What `alice hook <event>` sends for a session whose launcher declared `said`.
    /// `true`: a pass was queued.
    async fn notify_declared(
        &self,
        slug: &str,
        session: &str,
        path: &Path,
        event: &str,
        said: Option<SessionDeclared>,
    ) -> bool {
        self.svc
            .capture_notify_for(
                CaptureNotify {
                    agent: "claude-code".into(),
                    event: event.into(),
                    session_id: session.into(),
                    transcript_path: path.to_string_lossy().into_owned(),
                    cwd: Some(self.repo(slug).to_string_lossy().into_owned()),
                    declared: said,
                    ..Default::default()
                },
                &alice_daemon::gate::Audience::internal(),
            )
            .await
            .unwrap()
    }

    /// The topics of the memory `id`, in name order.
    fn topics(&self, id: &str) -> Vec<String> {
        let c = self.db();
        let mut st = c
            .prepare("SELECT topic FROM memory_topics WHERE memory_id = ?1 ORDER BY topic")
            .unwrap();
        st.query_map([id], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn chunk_count(&self) -> i64 {
        self.db()
            .query_row("SELECT count(*) FROM chunks", [], |r| r.get(0))
            .unwrap()
    }
}

/// The memories distilled from a labelled session carry the session's topics, whichever way
/// the declaration came (the hook's notice, an upload's headers); those of a session that
/// declared nothing are as before. The author stays the agent and its own session id, which
/// the session's best set is read by.
#[tokio::test(flavor = "multi_thread")]
async fn a_labelled_sessions_distilled_memories_carry_its_topics() {
    let d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    // The hook's notice: the declaration is in its body (it survives the spool there).
    let t = decision_and_bugfix("lb1");
    let path = d.write_transcript("lb1", &t);
    let said = declared(&[
        ("session", "pane-7"),
        ("topics", "alula:bot:coder, alula:pane:7"),
        ("read_scope", "project+global"),
        ("write", "private"),
        ("share", "deny"),
    ]);
    assert!(
        d.notify_declared("shop", "lb1", &path, "session-end", Some(said))
            .await
    );
    // An upload: the declaration is in its headers.
    // (Each session holds passages of its own: the same passage is stored once.)
    let mut t2 = Transcript::default();
    t2.prompt("lb2-p1", "Is there anything to watch out for when the schema changes?")
        .reply(
            "lb2-a1",
            "Never run the schema migration while the nightly export is writing, because the export holds a lock on the orders table and the migration then times out half way.",
        );
    let aud = headers_audience(&[
        ("x-alice-session", "pane-8"),
        ("x-alice-topics", "alula:bot:reviewer"),
    ]);
    d.svc
        .capture_transcript_for(
            TranscriptQuery {
                agent: "claude-code".into(),
                session: "lb2".into(),
                offset: 0,
                event: "session-end".into(),
                cwd: Some(d.repo("shop").to_string_lossy().into_owned()),
                ..Default::default()
            },
            Bytes::copy_from_slice(&t2.bytes),
            &aud,
        )
        .await
        .unwrap()
        .unwrap();
    // Nothing declared.
    let mut t3 = Transcript::default();
    t3.prompt("lb3-p1", "Where does the cache service run, and how do I reach it?")
        .reply(
            "lb3-a1",
            "The cache service listens on port 6380 on the build host, behind the internal proxy, and it is reached through the tunnel the deploy script opens.",
        );
    d.send("shop", "lb3", &t3, 0, "session-end").await;
    for s in ["lb1", "lb2", "lb3"] {
        // The notified session's source is registered by the worker's pass, a moment later.
        until("the session is distilled", || {
            d.has_state(&uri(s)) && d.state(&uri(s)).state == "done"
        })
        .await;
    }
    let mems = d.distilled();
    let of = |s: &str| -> Vec<&Distilled> {
        mems.iter()
            .filter(|m| m.session.as_deref() == Some(s))
            .collect()
    };
    assert_eq!(of("lb1").len(), 2, "{mems:?}");
    for m in of("lb1") {
        assert_eq!(
            d.topics(&m.id),
            ["alula-bot-coder", "alula-pane-7"],
            "{m:?}"
        );
        assert_eq!(m.agent.as_deref(), Some("claude-code"));
        assert_eq!(m.project, "shop");
    }
    assert_eq!(of("lb2").len(), 1, "{mems:?}");
    assert_eq!(d.topics(&of("lb2")[0].id), ["alula-bot-reviewer"]);
    assert_eq!(of("lb3").len(), 1, "{mems:?}");
    assert!(
        d.topics(&of("lb3")[0].id).is_empty(),
        "nothing declared: as before"
    );
    // What is kept, and the session the launcher named.
    let kept = d.svc.session_declared("claude-code", "lb1").await.unwrap();
    assert_eq!(kept.topics, ["alula:bot:coder", "alula:pane:7"]);
    assert_eq!(
        (kept.read, kept.write, kept.share),
        (
            alice_daemon::gate::ReadScope::ProjectGlobal,
            alice_daemon::gate::WriteScope::Private,
            alice_daemon::gate::Share::Deny
        )
    );
    let label: Option<String> = d
        .db()
        .query_row(
            "SELECT label FROM session_bounds WHERE agent = 'claude-code' AND session_id = 'lb1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(label.as_deref(), Some("pane-7"));
    let rows: i64 = d
        .db()
        .query_row("SELECT count(*) FROM session_bounds", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 2, "a session that declared nothing has no row");
    d.shutdown();
}

/// One id on both kinds of memory (docs/session-bounds.md, "One session id"): the launcher
/// declares the agent's own session id as the session, as Alula does (it starts the agent with
/// the id it declares). A memory the session saves by a tool call and the memories distilled
/// from its transcript then have the same author session and the same topics.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_declared_by_the_agents_own_id_is_one_author_on_saved_and_distilled_memories() {
    const SID: &str = "8f14e45f-ceea-467a-9575-6b6f2b8e3c21";
    const TOPICS: &str = "alula:bot:coder, alula:pane:7";
    let d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    // Saved by a tool call: the session and its topics come from the request's headers.
    let aud = headers_audience(&[
        ("x-alice-session", SID),
        ("x-alice-topics", TOPICS),
        ("x-alice-read-scope", "project+global"),
        ("x-alice-write", "private"),
        ("x-alice-share", "deny"),
    ]);
    let saved = d
        .svc
        .remember_for(
            RememberRequest {
                content:
                    "The staging database is restored from the weekly dump every Monday at six."
                        .into(),
                title: Some("Staging database: restored every Monday".into()),
                kind: Some(alice_core::model::Kind::Fact),
                cwd: Some(d.repo("shop").to_string_lossy().into_owned()),
                ..Default::default()
            },
            &aud,
        )
        .await
        .unwrap()
        .id
        .expect("a new memory");
    // Distilled: the transcript is the agent's, under the same id.
    let t = decision_and_bugfix("own");
    let path = d.write_transcript(SID, &t);
    let said = declared(&[
        ("session", SID),
        ("topics", TOPICS),
        ("read_scope", "project+global"),
        ("write", "private"),
        ("share", "deny"),
    ]);
    assert!(
        d.notify_declared("shop", SID, &path, "session-end", Some(said))
            .await
    );
    until("the session is distilled", || {
        d.has_state(&uri(SID)) && d.state(&uri(SID)).state == "done"
    })
    .await;
    let mut by_session: Vec<(String, String, Option<String>)> = {
        let c = d.db();
        let mut st = c
            .prepare(
                "SELECT id, origin, author_agent FROM memories
                 WHERE author_session = ?1 AND status != 'trashed' ORDER BY seq",
            )
            .unwrap();
        st.query_map([SID], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        by_session.len(),
        3,
        "one saved, two distilled: {by_session:?}"
    );
    for (id, _, _) in &by_session {
        assert_eq!(d.topics(id), ["alula-bot-coder", "alula-pane-7"], "{id}");
    }
    by_session.retain(|(_, origin, _)| origin == "distill");
    assert_eq!(by_session.len(), 2, "{by_session:?}");
    assert!(
        by_session
            .iter()
            .all(|(id, _, agent)| *id != saved && agent.as_deref() == Some("claude-code"))
    );
    let distilled = d.distilled();
    assert_eq!(distilled.len(), 2);
    assert!(
        distilled.iter().all(|m| m.session.as_deref() == Some(SID)),
        "{distilled:?}"
    );
    // The kept declaration is under the same id, so no other name is kept beside it.
    let (rows, label): (i64, Option<String>) = d
        .db()
        .query_row(
            "SELECT count(*), max(label) FROM session_bounds WHERE agent = 'claude-code' AND session_id = ?1",
            [SID],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((rows, label), (1, None));
    d.shutdown();
}

/// A session whose launcher declared that it writes nothing is not captured and not distilled,
/// by whatever way its transcript comes, then and later: the hook's notice, a notice that
/// declares nothing (the session resumed outside its launcher), an upload, a backfill. An
/// empty or unknown value, and labels that cannot be applied, are the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_writes_nothing_is_not_captured_or_distilled() {
    let d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    for (i, said) in [
        declared(&[("write", "none")]),
        declared(&[("write", "")]),
        declared(&[("write", "everything")]),
        declared(&[("topics", "not a name")]),
        declared(&[("write", "private"), ("topics", "https://x.example/a")]),
    ]
    .into_iter()
    .enumerate()
    {
        let s = format!("wn{i}");
        let t = decision_and_bugfix(&s);
        let path = d.write_transcript(&s, &t);
        assert!(
            !d.notify_declared("shop", &s, &path, "session-end", Some(said.clone()))
                .await,
            "{said:?}: no pass is queued"
        );
        // Later, with nothing declared: what was declared still holds.
        for event in ["stop", "session-end", "backfill"] {
            assert!(
                !d.notify_declared("shop", &s, &path, event, None).await,
                "{said:?} {event}"
            );
        }
        // An upload of the same session: nothing is read, and the client moves past the body.
        let a = d.send("shop", &s, &t, 0, "session-end").await;
        assert_eq!(
            (a.turns_stored, a.chunks_stored, a.next_offset),
            (0, 0, t.len()),
            "{said:?}"
        );
        assert!(!d.has_state(&uri(&s)), "{said:?}: no source is registered");
    }
    settle().await;
    assert_eq!(d.chunk_count(), 0, "nothing was captured");
    assert_eq!(
        d.script.distill_calls(),
        0,
        "nothing was sent to be distilled"
    );
    assert!(d.distilled().is_empty());
    d.shutdown();
}

/// A session captured before its launcher's declaration arrived (its chunks are stored) is not
/// distilled once it is declared to write nothing, and no later pass adds to it; its end still
/// lands, so the sweep stops passing it.
#[tokio::test(flavor = "multi_thread")]
async fn a_captured_session_declared_to_write_nothing_is_not_distilled() {
    let d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    let mut t = one_decision("wl1");
    let first = t.len();
    d.send("shop", "wl1", &t, 0, "stop").await;
    let stored = d.chunk_count();
    assert!(stored > 0);
    let kept = d
        .svc
        .capture_declare(
            CaptureDeclare {
                agent: "claude-code".into(),
                session_id: "wl1".into(),
                declared: declared(&[("write", "none")]),
            },
            &alice_daemon::gate::Audience::internal(),
        )
        .await
        .unwrap();
    assert_eq!(kept.write, alice_daemon::gate::WriteScope::Nothing);
    // A declaration only tightens: a later one that allows writes changes nothing.
    let kept = d
        .svc
        .capture_declare(
            CaptureDeclare {
                agent: "claude-code".into(),
                session_id: "wl1".into(),
                declared: declared(&[("write", "private"), ("topics", "alula:bot:coder")]),
            },
            &alice_daemon::gate::Audience::internal(),
        )
        .await
        .unwrap();
    assert_eq!(kept.write, alice_daemon::gate::WriteScope::Nothing);
    t.prompt("wl1-p2", BUGFIX_PROMPT).reply("wl1-a2", BUGFIX);
    let a = d.send("shop", "wl1", &t, first, "session-end").await;
    assert_eq!((a.turns_stored, a.chunks_stored), (0, 0));
    assert_eq!(d.chunk_count(), stored, "nothing more is captured");
    assert!(d.state(&uri("wl1")).ended, "the end landed");
    // Asked for by hand, too: the run finds the session excluded.
    d.svc.capture_distill_now("wl1").await.unwrap();
    until("the session is skipped", || {
        d.state(&uri("wl1")).state == "skipped_excluded"
    })
    .await;
    settle().await;
    assert_eq!(d.script.distill_calls(), 0);
    assert!(d.distilled().is_empty());
    // Another agent's session with the same id is another session.
    assert_eq!(
        d.svc.session_declared("codex", "wl1").await.unwrap(),
        alice_daemon::gate::Bounds::default()
    );
    d.shutdown();
}

/// A session bounded to its project writes nothing outside it: a preference of the user's,
/// which goes to `global` otherwise, stays in the session's project. One that may read the
/// general memory has it there, as a session that declared nothing does.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_bound_to_its_project_distills_nothing_into_global() {
    let d = Daemon::start(Opts::jev(), DistillScript::new(ANSWERS));
    for (s, scope) in [("pg1", "project"), ("pg2", "project+global"), ("pg3", "")] {
        let mut t = Transcript::default();
        t.prompt(&format!("{s}-p1"), "Please keep the wording consistent everywhere you write.")
            .reply(
                &format!("{s}-a1"),
                &format!("Understood ({s}): from now on I will always answer in British English in every project, including code comments and commit messages."),
            );
        let path = d.write_transcript(s, &t);
        let said = declared(&[("read_scope", scope), ("topics", "alula:bot:coder")]);
        assert!(
            d.notify_declared("shop", s, &path, "session-end", Some(said))
                .await
        );
        until("the session is distilled", || {
            d.has_state(&uri(s)) && d.state(&uri(s)).state == "done"
        })
        .await;
    }
    let mems = d.distilled();
    let project = |s: &str| {
        mems.iter()
            .find(|m| m.session.as_deref() == Some(s))
            .unwrap_or_else(|| panic!("{s}: {mems:?}"))
            .project
            .clone()
    };
    assert_eq!(project("pg1"), "shop", "bounded to its project");
    assert_eq!(project("pg2"), "global");
    assert_eq!(project("pg3"), "shop", "an empty scope is the strictest");
    for m in &mems {
        assert_eq!(d.topics(&m.id), ["alula-bot-coder"], "{m:?}");
    }
    d.shutdown();
}

/// T-24: a kept passage that repeats a recent memory of its project, saved by any source (here
/// an agent's `remember` in another session), is not stored; one that states a number the
/// memory does not is a new value and is stored.
#[tokio::test(flavor = "multi_thread")]
async fn a_passage_its_project_already_holds_is_not_stored_again() {
    const LOOSE: &str =
        "[judge]\nprovider = \"jev\"\n\n[distill]\nprovider = \"jev\"\ndedupe_similarity = 0.8\n";
    // (case, the passage distilled, memories stored)
    for (case, passage, stored) in [
        ("same", DECISION.to_string(), 0),
        ("number", DECISION.replace("twice", "3 times"), 1),
    ] {
        let d = Daemon::start(
            Opts {
                config: LOOSE,
                ..Opts::jev()
            },
            DistillScript::new(ANSWERS),
        );
        d.svc
            .remember(RememberRequest {
                content: DECISION.into(),
                title: Some("Use pnpm workspaces for every package".into()),
                kind: Some(alice_core::model::Kind::Decision),
                cwd: Some(d.repo("shop").to_string_lossy().into_owned()),
                ..Default::default()
            })
            .await
            .unwrap();
        until("the agent's memory has its vector", || {
            d.db()
                .query_row(
                    "SELECT count(*) FROM memories WHERE embed_state = 'done'",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap()
                == 1
        })
        .await;
        let mut t = Transcript::default();
        t.prompt("dd-p1", DECISION_PROMPT).reply("dd-a1", &passage);
        d.send("shop", &format!("dd-{case}"), &t, 0, "session-end")
            .await;
        until("the session is distilled", || {
            d.state(&uri(&format!("dd-{case}"))).state == "done"
        })
        .await;
        let report = d
            .svc
            .distill_runs()
            .into_iter()
            .find(|r| r.uri == uri(&format!("dd-{case}")))
            .unwrap();
        assert_eq!(
            (report.stored, report.deduped),
            (stored, 1 - stored),
            "{case}: {report:?}"
        );
        assert_eq!(d.distilled().len(), stored, "{case}");
        d.shutdown();
    }
}
