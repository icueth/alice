//! T-512: security review of T-493 (AL-2, session labels and bounds), branch al-scope @ 26bf8ff.
//!
//! The fixture (alpha, beta, global; a memory of alpha supersedes one of beta; a beta duplicate
//! merged into another; one fact per project) is a copy of `session_scope.rs`'s, so these tests
//! stand alone. The tests that pass are guards found to hold. The `#[ignore]`d ones state what a
//! bounded session should get and fail on 26bf8ff; each names its finding in REPORT.md
//! (`/tmp/al-scoper/REPORT.md`). Run them with `cargo test --test review_al_scope -- --ignored`.

#![allow(deprecated, dead_code, unused_imports)]

use alice_core::api::*;
use alice_core::embed::{Embedder, FakeEmbedder};
use alice_core::project::ProjectRef;
use alice_daemon::client::Launcher;
use alice_daemon::discovery::{DaemonInfo, write_info};
use alice_daemon::gate::{Audience, ChatPlace, HTTP_ROUTES};
use alice_daemon::http::BOUNDED_ROUTES;
use alice_daemon::mcp::{AliceMcp, Backend, RemoteBackend};
use alice_daemon::paths::AliceHome;
use alice_daemon::service::{Service, ServiceOptions};
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use rmcp::model::{
    CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation, ListRootsResult,
    ReadResourceRequestParams, Root,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use rmcp::{ClientHandler, ErrorData as McpError, RoleClient, ServiceExt};
use std::collections::BTreeSet;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

// The canaries. Every memory, chunk and fact is about "zebrafish", so one query finds them all.
const ALPHA: &str = "CANARYALPHA";
const ALPHA_CHUNK: &str = "CANARYALPHACHUNK";
const ALPHA_FACT: &str = "CANARYALPHAFACT";
const BETA: &str = "CANARYBETA";
const BETA_TITLE: &str = "CANARYBETATITLE";
const BETA_TOPIC: &str = "canarybetatopic";
const BETA_OLD: &str = "CANARYBETAOLD";
const BETA_DUP: &str = "CANARYBETADUP";
const BETA_CHUNK: &str = "CANARYBETACHUNK";
const BETA_FACT: &str = "CANARYBETAFACT";
const GLOBAL: &str = "CANARYGLOBAL";
const GLOBAL_PREF: &str = "CANARYGLOBALPREF";
const GLOBAL_FACT: &str = "CANARYGLOBALFACT";
/// What a session bounded to `alpha` must never get.
const OTHER: [&str; 7] = [
    BETA, BETA_TITLE, BETA_TOPIC, BETA_OLD, BETA_DUP, BETA_CHUNK, BETA_FACT,
];
/// The general memory: for a session with `project+global`, not for one with `project`.
const GENERAL: [&str; 3] = [GLOBAL, GLOBAL_PREF, GLOBAL_FACT];

const REFUSED: &str = "is not available to this session";

fn detect(p: &std::path::Path) -> ProjectRef {
    let slug = p.file_name().unwrap().to_string_lossy().into_owned();
    ProjectRef {
        key: format!("test/{slug}"),
        slug: slug.clone(),
        name: slug,
        root: Some(p.to_path_buf()),
        remote: None,
    }
}

struct Fx {
    _d: tempfile::TempDir,
    svc: Arc<Service>,
    alpha: String,
    beta: String,
    a1: String,
    /// An alpha memory that supersedes `b_old`: its links name a beta memory.
    a2: String,
    b1: String,
    b_old: String,
    /// A beta memory merged into `b1`: asking for it leads to `b1`.
    b_dup: String,
    g1: String,
    alpha_chunk: String,
    beta_chunk: String,
}

fn options(env: &[(&str, &str)]) -> ServiceOptions {
    ServiceOptions {
        detect_project: detect,
        settings_env: Some(
            env.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        ),
        ..ServiceOptions::default()
    }
}

fn fact(v: serde_json::Value) -> alice_core::store::kg::AssertFact {
    serde_json::from_value(v).unwrap()
}

async fn fx(env: &[(&str, &str)]) -> Fx {
    alice_daemon::install_tls();
    let d = tempfile::tempdir().unwrap();
    let svc = Service::start(
        AliceHome::new(d.path().join("home")),
        &|| Ok(Arc::new(FakeEmbedder::new(384)) as Arc<dyn Embedder>),
        options(env),
    )
    .unwrap();
    let dir = |name: &str| {
        let p = d.path().join(name);
        std::fs::create_dir_all(&p).unwrap();
        p.to_string_lossy().into_owned()
    };
    let (alpha, beta) = (dir("alpha"), dir("beta"));
    use alice_core::model::Kind;
    let add = |req: RememberRequest| {
        let svc = svc.clone();
        async move { svc.remember(req).await.unwrap().id.unwrap() }
    };
    let note = |content: String, kind: Kind, cwd: Option<&String>| RememberRequest {
        content,
        kind: Some(kind),
        importance: Some(5),
        cwd: cwd.cloned(),
        ..Default::default()
    };
    let a1 = add(note(
        format!("zebrafish alpha loader notes\n{ALPHA} reads its file at start"),
        Kind::Fact,
        Some(&alpha),
    ))
    .await;
    let b1 = add(RememberRequest {
        title: Some(format!("zebrafish {BETA_TITLE} portal steps")),
        topics: vec![BETA_TOPIC.into()],
        ..note(
            format!("zebrafish beta portal steps\n{BETA} the account and the way in"),
            Kind::Howto,
            Some(&beta),
        )
    })
    .await;
    let b_old = add(note(
        format!("zebrafish beta older runbook\n{BETA_OLD} the old way in"),
        Kind::Howto,
        Some(&beta),
    ))
    .await;
    let b_dup = add(note(
        format!("zebrafish beta copy of the portal steps\n{BETA_DUP} the same again"),
        Kind::Howto,
        Some(&beta),
    ))
    .await;
    let a2 = add(RememberRequest {
        supersedes: vec![b_old.clone()],
        ..note(
            format!("zebrafish alpha runbook that replaced an older one\n{ALPHA} the new way"),
            Kind::Howto,
            Some(&alpha),
        )
    })
    .await;
    let g1 = add(note(
        format!("zebrafish general note\n{GLOBAL} applies everywhere"),
        Kind::Fact,
        None,
    ))
    .await;
    add(note(
        format!("zebrafish answers are short\n{GLOBAL_PREF} always"),
        Kind::Preference,
        None,
    ))
    .await;
    svc.merge(MergeRequest {
        survivor: b1.clone(),
        others: vec![b_dup.clone()],
        author: Default::default(),
    })
    .await
    .unwrap();
    for (cwd, session, text) in [
        (&alpha, "alpha-session", ALPHA_CHUNK),
        (&beta, "beta-session", BETA_CHUNK),
    ] {
        svc.ingest(IngestRequest {
            source: alice_core::store::sources::SourceInput {
                source_type: alice_core::model::SourceType::Session,
                uri: format!("file:///tmp/{session}.jsonl"),
                agent: Some("claude-code".into()),
                session_id: Some(session.into()),
                started_at: None,
                ended_at: None,
                legacy_ref: None,
            },
            chunks: vec![alice_core::store::sources::ChunkInput {
                ord: 0,
                text: format!("zebrafish chunk of the session {text} transcript"),
                authored_at: None,
                legacy_id: None,
            }],
            cwd: Some(cwd.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
    }
    for (object, source, predicate) in [
        (ALPHA_FACT, Some(&a1), "loads"),
        (BETA_FACT, Some(&b1), "stores"),
        (GLOBAL_FACT, None, "likes"),
    ] {
        svc.assert_fact(fact(serde_json::json!({
            "subject": "zebrafish", "predicate": predicate, "object": object,
            "source_memory_id": source,
        })))
        .await
        .unwrap();
    }
    let c = rusqlite::Connection::open(svc.home().db()).unwrap();
    c.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
    let chunk = |like: &str| -> String {
        c.query_row(
            "SELECT id FROM chunks WHERE text LIKE ?1",
            [format!("%{like} %")],
            |r| r.get(0),
        )
        .unwrap()
    };
    let (alpha_chunk, beta_chunk) = (chunk(ALPHA_CHUNK), chunk(BETA_CHUNK));
    drop(c);
    for _ in 0..500 {
        let h = svc.health().await.unwrap();
        if h.embed_backlog == 0 && h.judge_backlog == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    Fx {
        _d: d,
        svc,
        alpha,
        beta,
        a1,
        a2,
        b1,
        b_old,
        b_dup,
        g1,
        alpha_chunk,
        beta_chunk,
    }
}

fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert("x-alice-channel", HeaderValue::from_static("mcp"));
    for (k, v) in pairs {
        h.append(
            HeaderName::from_bytes(k.as_bytes()).unwrap(),
            HeaderValue::from_str(v).unwrap(),
        );
    }
    h
}

/// A session that declares `pairs`, in the chat whose working directory is `cwd`.
fn session(pairs: &[(&str, &str)], cwd: Option<&String>) -> Audience {
    Audience::from_headers(&headers(pairs)).at(ChatPlace::new(cwd.cloned(), None))
}

fn found<'a>(body: &str, of: &[&'a str]) -> Vec<&'a str> {
    of.iter().copied().filter(|c| body.contains(c)).collect()
}

fn recall(cwd: Option<&String>, format: OutputFormat) -> RecallRequest {
    RecallRequest {
        query: "zebrafish".into(),
        cwd: cwd.cloned(),
        include_raw: true,
        format,
        limit: Some(30),
        max_tokens: Some(30_000),
        ..Default::default()
    }
}

fn js<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap()
}

fn get(ids: &[&String]) -> GetRequest {
    GetRequest {
        ids: ids.iter().map(|s| s.to_string()).collect(),
        include_provenance: true,
    }
}

fn update(v: serde_json::Value) -> UpdateRequest {
    serde_json::from_value(v).unwrap()
}

// ------------------------------------------------------------------------------- HTTP

struct Http {
    port: u16,
    token: String,
    client: reqwest::Client,
}

impl Http {
    async fn start(svc: &Arc<Service>) -> Http {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "t".repeat(64);
        let app =
            alice_daemon::http::router(svc.clone(), token.clone(), port, CancellationToken::new());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Http {
            port,
            token,
            client: reqwest::Client::new(),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    /// `(status, body)` of a request with `headers` (a name may repeat).
    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<serde_json::Value>,
    ) -> (u16, String) {
        let mut r = self
            .client
            .request(method, self.url(path))
            .bearer_auth(&self.token);
        for (k, v) in headers {
            r = r.header(*k, *v);
        }
        if let Some(b) = body {
            r = r.json(&b);
        }
        let r = r.send().await.unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }

    async fn post(
        &self,
        path: &str,
        headers: &[(&str, &str)],
        body: serde_json::Value,
    ) -> (u16, String) {
        self.send(reqwest::Method::POST, path, headers, Some(body))
            .await
    }
}

// ------------------------------------------------------------------------------- T-512 review

/// An id no memory has (a well-formed ULID).
const UNKNOWN: &str = "01JZZZZZZZZZZZZZZZZZZZZZZZ";

fn shape(e: &str, id: &str) -> String {
    e.replace(id, "<id>")
}

fn bounded(f: &Fx) -> Audience {
    session(&[("x-alice-read-scope", "project")], Some(&f.alpha))
}

/// Facts of `zebrafish` as the person sees them (nothing declared).
async fn all_facts(f: &Fx) -> Vec<alice_core::store::kg::Fact> {
    let q: FactsRequest =
        serde_json::from_value(serde_json::json!({"entity": "zebrafish", "timeline": true}))
            .unwrap();
    f.svc.facts(q).await.unwrap().facts
}

/// R1. `update_memory` with `action: move` (the MCP schema hides it, serde still takes it)
/// answers "unknown id" for a memory outside the reach and "cannot move" for an id nothing
/// has: the error tells a bounded session that the id exists in another project.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "R1 (fails on 26bf8ff): update_memory action move is an existence oracle"]
async fn r1_move_answers_alike_for_an_id_outside_the_reach_and_an_unknown_id() {
    let f = fx(&[]).await;
    let aud = bounded(&f);
    let mv = |id: &str| update(serde_json::json!({"id": id, "action": "move", "project": "alpha"}));
    let outside = f
        .svc
        .update_for(mv(&f.b1), &aud)
        .await
        .unwrap_err()
        .to_string();
    let unknown = f
        .svc
        .update_for(mv(UNKNOWN), &aud)
        .await
        .unwrap_err()
        .to_string();
    eprintln!("outside: {outside}\nunknown: {unknown}");
    assert_eq!(shape(&outside, &f.b1), shape(&unknown, UNKNOWN));
}

/// R1b. The same question through `superseded_by` (an in-reach memory superseded by an id).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "R1 (fails on 26bf8ff): update_memory superseded_by is an existence oracle"]
async fn r1b_superseded_by_answers_alike_for_an_id_outside_the_reach_and_an_unknown_id() {
    let f = fx(&[]).await;
    let aud = bounded(&f);
    let by = |id: &str| {
        update(serde_json::json!({"id": f.a1, "action": "supersede", "superseded_by": id}))
    };
    let outside = f
        .svc
        .update_for(by(&f.b1), &aud)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string());
    let unknown = f
        .svc
        .update_for(by(UNKNOWN), &aud)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string());
    eprintln!("outside: {outside:?}\nunknown: {unknown:?}");
    assert_eq!(
        outside.map_err(|e| shape(&e, &f.b1)),
        unknown.map_err(|e| shape(&e, UNKNOWN))
    );
}

/// R2. `assert_fact` with a `source_memory_id`: a memory outside the reach and an id nothing
/// has must get the same answer.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "R2 (fails on 26bf8ff): assert_fact source_memory_id is an existence oracle"]
async fn r2_a_fact_source_answers_alike_for_an_id_outside_the_reach_and_an_unknown_id() {
    let f = fx(&[]).await;
    let aud = bounded(&f);
    let add = |src: &str| {
        fact(serde_json::json!({
            "subject": "probe", "predicate": "cites", "object": "x", "source_memory_id": src
        }))
    };
    let outside = f
        .svc
        .assert_fact_for(add(&f.b1), &aud)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string());
    let unknown = f
        .svc
        .assert_fact_for(add(UNKNOWN), &aud)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string());
    eprintln!("outside: {outside:?}\nunknown: {unknown:?}");
    assert_eq!(
        outside.map_err(|e| shape(&e, &f.b1)),
        unknown.map_err(|e| shape(&e, UNKNOWN))
    );
}

/// R3. `assert_fact` `add` of a triple another project already holds answers with that
/// project's fact (its `relation_id`) and stores nothing of the session's: an oracle for
/// "is (subject, predicate, object) known elsewhere", and the session's fact is lost.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "R3 (fails on 26bf8ff): assert_fact add hands over the id of a fact outside the reach"]
async fn r3_adding_a_fact_another_project_holds_does_not_answer_with_it() {
    let f = fx(&[]).await;
    let aud = bounded(&f);
    let beta_fact = all_facts(&f)
        .await
        .into_iter()
        .find(|x| x.object == BETA_FACT)
        .unwrap();
    let out = f
        .svc
        .assert_fact_for(
            fact(serde_json::json!({
                "subject": "zebrafish", "predicate": "stores", "object": BETA_FACT,
                "source_memory_id": f.a1
            })),
            &aud,
        )
        .await
        .unwrap();
    eprintln!("beta fact {} / answer {:?}", beta_fact.id, out.relation_id);
    assert_ne!(out.relation_id.as_deref(), Some(beta_fact.id.as_str()));
    // And what the session just recorded, it can read back.
    let q: FactsRequest =
        serde_json::from_value(serde_json::json!({"entity": "zebrafish"})).unwrap();
    let seen = js(&f.svc.facts_for(q, &aud).await.unwrap().into_inner());
    assert!(
        seen.contains(BETA_FACT),
        "the session's own fact is not there: {seen}"
    );
}

/// R4. A session bounded to `project` writes a fact with no source: it lands in the general
/// memory (a fact without a source counts as `global`), which this session may neither read
/// nor, by `remember`, write. Every other session of the person then reads it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "R4 (fails on 26bf8ff): a project-bounded session writes general-memory facts"]
async fn r4_a_project_bounded_session_cannot_write_a_general_fact() {
    let f = fx(&[]).await;
    let aud = bounded(&f);
    // `remember` into the general memory is refused...
    let e = f
        .svc
        .remember_for(
            RememberRequest {
                content: "zebrafish general by a bounded bot".into(),
                project: Some("global".into()),
                cwd: Some(f.alpha.clone()),
                ..Default::default()
            },
            &aud,
        )
        .await;
    assert!(e.is_err(), "remember into global is refused");
    // ...and a fact without a source must be too (or be kept in the session's project).
    let r = f
        .svc
        .assert_fact_for(
            fact(serde_json::json!({
                "subject": "zebrafish", "predicate": "advises", "object": "CANARYBOTGLOBALFACT"
            })),
            &aud,
        )
        .await;
    let general = session(&[("x-alice-read-scope", "project+global")], Some(&f.beta));
    let q: FactsRequest =
        serde_json::from_value(serde_json::json!({"entity": "zebrafish"})).unwrap();
    let seen = js(&f.svc.facts_for(q, &general).await.unwrap().into_inner());
    eprintln!("assert: {r:?}\nbeta+global sees: {seen}");
    assert!(
        r.is_err() && !seen.contains("CANARYBOTGLOBALFACT"),
        "a project-bounded session put a fact into the general memory"
    );
}

/// R5. `supersede` checks the facts of `(subject, predicate)` the session cannot see before it
/// writes, by the predicate as sent. A predicate the vocabulary has not seen may be mapped to
/// an existing one in the write itself; the check must hold for what is ended, whatever
/// spelling is sent. On 26bf8ff `store` (new, mapped to `stores` by the heuristic judge in the
/// write) passes the check and ends beta's `stores` fact.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "R5 (fails on 26bf8ff): supersede with a predicate the judge maps ends another project's fact"]
async fn r5_supersede_never_ends_a_fact_outside_the_reach_whatever_the_predicate_spelling() {
    for p in [
        "stores",
        "Stores",
        " STORES ",
        "stores!",
        "store",
        "stored",
        "storing",
        "Stores data",
        "is_storing",
    ] {
        let f = fx(&[]).await;
        let aud = bounded(&f);
        let r = f
            .svc
            .assert_fact_for(
                fact(serde_json::json!({
                    "subject": "zebrafish", "predicate": p, "object": "alpha-new-value",
                    "action": "supersede", "source_memory_id": f.a1
                })),
                &aud,
            )
            .await;
        let beta = all_facts(&f)
            .await
            .into_iter()
            .find(|x| x.object == BETA_FACT)
            .unwrap();
        eprintln!(
            "{p:?}: {:?} -> beta valid_to {:?}",
            r.as_ref().map(|o| (&o.predicate, o.ended)),
            beta.valid_to
        );
        assert_eq!(beta.valid_to, None, "{p:?} ended beta's fact: {r:?}");
    }
}

/// R6. `/api/v1/health` is on the bounded list and answers the whole store's counts
/// (memories, chunks, projects): a bounded session watches the other projects grow.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "R6 (fails on 26bf8ff): /api/v1/health gives a bounded session the counts of every project"]
async fn r6_health_gives_a_bounded_session_no_count_of_other_projects() {
    let f = fx(&[]).await;
    let http = Http::start(&f.svc).await;
    let h = [("x-alice-read-scope", "project")];
    let (s1, b1) = http
        .send(reqwest::Method::GET, "/api/v1/health", &h, None)
        .await;
    f.svc
        .remember(RememberRequest {
            content: "zebrafish beta grows while alpha watches".into(),
            cwd: Some(f.beta.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
    let (_, b2) = http
        .send(reqwest::Method::GET, "/api/v1/health", &h, None)
        .await;
    let count = |b: &str| {
        serde_json::from_str::<serde_json::Value>(b)
            .ok()
            .and_then(|v| v["memories"].as_u64())
    };
    eprintln!("{s1}: {:?} -> {:?}", count(&b1), count(&b2));
    assert!(
        s1 != 200 || count(&b1) == count(&b2),
        "a write in beta changed what an alpha-bounded session reads"
    );
}

/// R7. A merge chain that passes through a memory outside the reach (alpha → beta → alpha)
/// lists the beta hop's id in `redirects`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "R7 (fails on 26bf8ff): get's redirects name a hop outside the reach"]
async fn r7_a_merge_chain_through_another_project_does_not_name_its_hop() {
    let f = fx(&[]).await;
    let add = |content: &str| {
        let (svc, cwd) = (f.svc.clone(), f.alpha.clone());
        let content = content.to_string();
        async move {
            svc.remember(RememberRequest {
                content,
                cwd: Some(cwd),
                ..Default::default()
            })
            .await
            .unwrap()
            .id
            .unwrap()
        }
    };
    let ax = add("zebrafish alpha first copy").await;
    let ay = add("zebrafish alpha final copy").await;
    let merge = |survivor: &String, other: &String| {
        f.svc.merge(MergeRequest {
            survivor: survivor.clone(),
            others: vec![other.clone()],
            author: Default::default(),
        })
    };
    if let Err(e) = merge(&f.b1, &ax).await {
        eprintln!("cross-project merge refused: {e}");
        return;
    }
    merge(&ay, &f.b1).await.unwrap();
    let out = f
        .svc
        .get_for(get(&[&ax]), &bounded(&f))
        .await
        .unwrap()
        .into_inner();
    let body = js(&out);
    eprintln!("{body}");
    assert!(!body.contains(&f.b1), "beta's id is in the answer: {body}");
}

/// G1 (passes). The configuration T-497 should launch with: `ALICE_SHARE=deny` alone bounds
/// the session, so the calls the "labels without bounds" gap leaves open are refused. Labels
/// alone (topics) leave them open, as docs/session-bounds.md says.
#[tokio::test(flavor = "multi_thread")]
async fn g1_share_deny_closes_the_labels_only_gap() {
    let f = fx(&[]).await;
    let labels = session(&[("x-alice-topics", "alula:bot:coder")], Some(&f.alpha));
    let deny = session(
        &[
            ("x-alice-topics", "alula:bot:coder"),
            ("x-alice-share", "deny"),
        ],
        Some(&f.alpha),
    );
    let merge = || MergeRequest {
        survivor: f.a1.clone(),
        others: vec![f.b1.clone()],
        author: Default::default(),
    };
    assert!(
        f.svc.stats_for(&labels).await.is_ok(),
        "labels only: stats open (the gap)"
    );
    let e = f
        .svc
        .merge_for(merge(), &deny)
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains(REFUSED), "{e}");
    for e in [
        f.svc.stats_for(&deny).await.err().map(|e| e.to_string()),
        f.svc
            .reviews_for(Default::default(), &deny)
            .await
            .err()
            .map(|e| e.to_string()),
    ] {
        assert!(e.as_deref().is_some_and(|e| e.contains(REFUSED)), "{e:?}");
    }
    // Share deny alone does not bound reads: beta is still read.
    let r = js(&f
        .svc
        .recall_for(recall(Some(&f.alpha), OutputFormat::Json), &deny)
        .await
        .unwrap()
        .into_inner());
    assert!(r.contains(BETA), "share=deny alone leaves reads open");
    // And with labels only, a merge of another project's memory goes through (the gap).
    assert!(
        f.svc.merge_for(merge(), &labels).await.is_ok(),
        "labels only: merge open (the gap)"
    );
}

/// G2 (passes). What is kept for a captured session only tightens, whatever a later
/// declaration (by the body or by headers) asks: `all` / `any` / `allow` / no topics after
/// `project` / `none` / `deny` / a topic leave the kept row as strict as it was.
#[tokio::test(flavor = "multi_thread")]
async fn g2_a_later_declaration_never_loosens_what_is_kept() {
    let f = fx(&[]).await;
    let declare = |d: serde_json::Value, h: &[(&str, &str)]| {
        let (svc, aud) = (f.svc.clone(), Audience::from_headers(&headers(h)));
        let r: CaptureDeclare = serde_json::from_value(serde_json::json!({
            "agent": "claude-code", "session_id": "s-bot-1", "declared": d
        }))
        .unwrap();
        async move { svc.capture_declare(r, &aud).await.unwrap() }
    };
    let first = declare(
        serde_json::json!({"read_scope": "project", "write": "none", "share": "deny", "topics": "alula:bot:coder"}),
        &[],
    )
    .await;
    for (d, h) in [
        (
            serde_json::json!({"read_scope": "all", "write": "any", "share": "allow"}),
            vec![],
        ),
        (
            serde_json::json!({}),
            vec![("x-alice-read-scope", "all"), ("x-alice-share", "allow")],
        ),
        (
            serde_json::json!({"write": "private", "topics": ""}),
            vec![],
        ),
    ] {
        let kept = declare(d, &h).await;
        assert_eq!(
            (kept.read, kept.write, kept.share, kept.topics.clone()),
            (first.read, first.write, first.share, first.topics.clone())
        );
    }
    assert!(
        !f.svc
            .session_declared("claude-code", "s-bot-1")
            .await
            .unwrap()
            .check_write("x")
            .is_ok()
    );
}
