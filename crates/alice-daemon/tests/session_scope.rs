//! Session labels and bounds (Alula design `alice-core` §1.6, task AL-2; `gate::Bounds`).
//!
//! A launcher declares, per session, labels (`X-Alice-Session`, `X-Alice-Topics`) and bounds
//! (`X-Alice-Read-Scope`, `X-Alice-Write`, `X-Alice-Share`), or the same through the
//! environment of `alice mcp`. These tests go through every way in (the service's `*_for`
//! calls, the HTTP routes, MCP over HTTP, `alice mcp`'s backend and its spool) and check that:
//!
//! * with nothing declared, every answer and every write is as it was;
//! * a session bounded to its project gets nothing of another project, whatever it names or
//!   sends (a project, a path, an id, a second header, an empty value);
//! * its labels are on every memory it writes, and it can neither forge nor remove them;
//! * a session that may not write, or may not share, cannot.
//!
//! Each test has its own data directory under a temporary one and its own port (port 0).

#![allow(deprecated)] // roots are deprecated by SEP-2577 but current clients still provide them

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

/// Everything a session can read through the service, as one text per call: what each bounded
/// test checks its canaries against.
async fn reads(f: &Fx, aud: &Audience) -> Vec<(&'static str, String)> {
    let mut out: Vec<(&'static str, String)> = Vec::new();
    for (name, format) in [
        ("recall text", OutputFormat::Text),
        ("recall json", OutputFormat::Json),
    ] {
        let r = f
            .svc
            .recall_for(recall(Some(&f.alpha), format), aud)
            .await
            .unwrap()
            .into_inner();
        out.push((name, js(&r)));
    }
    // The chat's place alone (a tool that sends no path).
    let r = f
        .svc
        .recall_for(recall(None, OutputFormat::Json), aud)
        .await
        .unwrap()
        .into_inner();
    out.push(("recall, placed by the audience", js(&r)));
    let c = f
        .svc
        .context_for(
            ContextRequest {
                cwd: Some(f.alpha.clone()),
                max_tokens: Some(20_000),
                ..Default::default()
            },
            aud,
        )
        .await
        .unwrap()
        .into_inner();
    out.push(("context", js(&c)));
    let b = f
        .svc
        .capture_briefing_for(
            serde_json::from_value(serde_json::json!({"cwd": f.alpha})).unwrap(),
            aud,
        )
        .await
        .unwrap()
        .into_inner();
    out.push(("briefing", b.unwrap_or_default()));
    let g = f
        .svc
        .get_for(
            get(&[
                &f.a1,
                &f.a2,
                &f.b1,
                &f.b_old,
                &f.b_dup,
                &f.g1,
                &f.alpha_chunk,
                &f.beta_chunk,
            ]),
            aud,
        )
        .await
        .unwrap()
        .into_inner();
    out.push(("get", js(&g)));
    let q: FactsRequest =
        serde_json::from_value(serde_json::json!({"entity": "zebrafish"})).unwrap();
    let facts = f.svc.facts_for(q, aud).await.unwrap().into_inner();
    out.push(("facts", js(&facts)));
    let t: FactsRequest =
        serde_json::from_value(serde_json::json!({"entity": "zebrafish", "timeline": true}))
            .unwrap();
    let facts = f.svc.facts_for(t, aud).await.unwrap().into_inner();
    out.push(("facts timeline", js(&facts)));
    out
}

// ------------------------------------------------------------------------------- nothing declared

/// Nothing declared: every read gives what it gave (all three projects), every wide call
/// answers, and a write keeps what the caller sent. `X-Alice-Read-Scope: all` and
/// `X-Alice-Share: allow` say the same thing out loud.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_declared_is_as_before() {
    let f = fx(&[("ALICE_COMPAT_MEMPALACE", "true")]).await;
    let plain = session(&[], Some(&f.alpha));
    assert_eq!(plain.bounds, Default::default());
    let loud = session(
        &[("x-alice-read-scope", "all"), ("x-alice-share", "allow")],
        Some(&f.alpha),
    );
    assert!(!loud.bounds.bounded());
    for aud in [&plain, &loud] {
        let all = reads(&f, aud).await;
        let text = |name: &str| &all.iter().find(|(n, _)| *n == name).unwrap().1;
        // A general recall reaches the other project and the general memory.
        let r = text("recall json");
        assert!(
            r.contains(ALPHA) && r.contains(BETA) && r.contains(GLOBAL),
            "{r}"
        );
        assert!(r.contains(BETA_CHUNK) && r.contains(ALPHA_CHUNK), "{r}");
        // By id: every memory and chunk, the merged one through its survivor.
        let g = text("get");
        for c in [ALPHA, BETA, BETA_OLD, GLOBAL, ALPHA_CHUNK, BETA_CHUNK] {
            assert!(g.contains(c), "{c}: {g}");
        }
        let facts = text("facts");
        for c in [ALPHA_FACT, BETA_FACT, GLOBAL_FACT] {
            assert!(facts.contains(c), "{c}: {facts}");
        }
        assert!(text("context").contains(GLOBAL_PREF), "{}", text("context"));
        // Another project by name.
        let named = f
            .svc
            .recall_for(
                RecallRequest {
                    project: Some("beta".into()),
                    ..recall(Some(&f.alpha), OutputFormat::Json)
                },
                aud,
            )
            .await
            .unwrap()
            .into_inner();
        assert!(js(&named).contains(BETA));
        let ctx = f
            .svc
            .context_for(
                ContextRequest {
                    project: Some("beta".into()),
                    ..Default::default()
                },
                aud,
            )
            .await
            .unwrap()
            .into_inner();
        assert!(ctx.text.contains(BETA_TITLE), "{}", ctx.text);
        // The wide calls.
        assert!(f.svc.stats_for(aud).await.is_ok());
        assert!(f.svc.projects_for(aud).await.unwrap().into_inner().len() >= 3);
        assert!(
            f.svc
                .project_counts_for(aud)
                .await
                .unwrap()
                .into_inner()
                .len()
                >= 3
        );
        let listed = f
            .svc
            .list_memories_for(serde_json::from_value(serde_json::json!({})).unwrap(), aud)
            .await
            .unwrap()
            .into_inner();
        let listed = js(&listed);
        assert!(listed.contains(BETA_TITLE), "{listed}");
        assert!(
            f.svc
                .graph_for(f.b1.clone(), None, None, None, aud)
                .await
                .is_ok()
        );
        assert!(f.svc.entities_for(None, None, None, aud).await.is_ok());
        assert!(f.svc.project_links_for(None, aud).await.is_ok());
        assert!(f.svc.team_list_for(None, aud).await.is_ok());
        let exported = f
            .svc
            .export_for(serde_json::from_value(serde_json::json!({})).unwrap(), aud)
            .await
            .unwrap()
            .into_inner();
        assert!(js(&exported).contains(BETA_TITLE));
        let ev = f
            .svc
            .events_for(serde_json::from_value(serde_json::json!({})).unwrap(), aud)
            .await
            .unwrap()
            .into_inner();
        assert!(!ev.is_empty());
        assert!(
            f.svc
                .reviews_for(serde_json::from_value(serde_json::json!({})).unwrap(), aud)
                .await
                .is_ok()
        );
        let compat = f
            .svc
            .compat_call_for(
                serde_json::from_value(serde_json::json!({
                    "tool": "mempalace_search",
                    "arguments": {"query": "zebrafish beta portal steps", "limit": 30},
                    "cwd": f.alpha,
                }))
                .unwrap(),
                aud,
            )
            .await
            .unwrap()
            .into_inner();
        assert!(js(&compat.value).contains(BETA), "{}", js(&compat.value));
    }
    // A write: the topics and the author are the caller's, as before; a topic that looks like a
    // launcher's label is a topic like any other.
    let r = f
        .svc
        .remember_for(
            RememberRequest {
                content: "zebrafish unbounded note".into(),
                topics: vec!["alula:bot:coder".into(), "mine".into()],
                project: Some("beta".into()),
                supersedes: vec![f.b_old.clone()],
                author: alice_core::model::Author {
                    agent: Some("cursor".into()),
                    model: Some("m1".into()),
                    session: Some("sent-by-the-caller".into()),
                },
                ..Default::default()
            },
            &plain,
        )
        .await
        .unwrap();
    assert_eq!(r.project, "beta");
    let m = f.svc.get(get(&[&r.id.unwrap()])).await.unwrap().memories[0]
        .memory
        .clone();
    assert_eq!(m.topics, ["alula-bot-coder", "mine"]);
    assert_eq!(m.author.session.as_deref(), Some("sent-by-the-caller"));
    assert_eq!(m.author.model.as_deref(), Some("m1"));
    // Any memory can be edited, moved, and cited by a fact; a fact can be ended.
    let up = f
        .svc
        .update_for(
            update(serde_json::json!({"id": f.b1, "action": "edit", "topics": ["renamed"]})),
            &plain,
        )
        .await
        .unwrap()
        .into_inner();
    assert_eq!(up.memory.topics, ["renamed"]);
    f.svc
        .update_for(
            update(serde_json::json!({"id": f.a1, "action": "move", "project": "beta"})),
            &plain,
        )
        .await
        .unwrap();
    f.svc
        .assert_fact_for(
            fact(serde_json::json!({
                "subject": "zebrafish", "predicate": "stores", "object": "elsewhere",
                "action": "supersede", "source_memory_id": f.b1,
            })),
            &plain,
        )
        .await
        .unwrap();
    // A shared write without a team link says so (it is not the bounds' refusal).
    let e = f
        .svc
        .remember_for(
            RememberRequest {
                content: "zebrafish shared".into(),
                shared: true,
                ..Default::default()
            },
            &plain,
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(!e.contains("this session may not"), "{e}");
}

// ------------------------------------------------------------------------------- read scope

/// `X-Alice-Read-Scope: project`: nothing of another project and nothing of the general memory,
/// on any read. `project+global`: the general memory too, still nothing of another project.
#[tokio::test(flavor = "multi_thread")]
async fn a_bounded_session_reads_only_its_project() {
    let f = fx(&[("ALICE_COMPAT_MEMPALACE", "true")]).await;
    for (scope, general) in [("project", false), ("project+global", true)] {
        let aud = session(&[("x-alice-read-scope", scope)], Some(&f.alpha));
        assert!(aud.bounds.reads_bounded());
        for (name, body) in reads(&f, &aud).await {
            let leaked = found(&body, &OTHER);
            assert!(
                leaked.is_empty(),
                "{scope} · {name} gave {leaked:?}\n{body}"
            );
            let g = found(&body, &GENERAL);
            if !general {
                assert!(g.is_empty(), "{scope} · {name} gave {g:?}\n{body}");
            }
            // The other project is not named either (a label would name it).
            assert!(
                !body.contains("\"beta\"") && !body.contains("[beta]"),
                "{scope} · {name} names the other project\n{body}"
            );
        }
        let all = reads(&f, &aud).await;
        let text = |name: &str| all.iter().find(|(n, _)| *n == name).unwrap().1.clone();
        // Its own project is all there.
        for name in [
            "recall text",
            "recall json",
            "recall, placed by the audience",
        ] {
            let r = text(name);
            assert!(r.contains(ALPHA) && r.contains(ALPHA_CHUNK), "{name}: {r}");
            assert_eq!(r.contains(GLOBAL), general, "{name}: {r}");
        }
        assert!(text("facts").contains(ALPHA_FACT));
        assert_eq!(text("facts").contains(GLOBAL_FACT), general);
        assert_eq!(text("context").contains(GLOBAL_PREF), general);
        assert_eq!(text("briefing").contains(GLOBAL_PREF), general);
        // By id: the ids of the other project are missing, exactly like an id nothing has.
        let nothing = "01ZZZZZZZZZZZZZZZZZZZZZZZZ".to_string();
        let g = f
            .svc
            .get_for(
                get(&[
                    &f.a1,
                    &f.a2,
                    &f.b1,
                    &f.b_old,
                    &f.b_dup,
                    &f.beta_chunk,
                    &f.alpha_chunk,
                    &nothing,
                ]),
                &aud,
            )
            .await
            .unwrap()
            .into_inner();
        let ids: BTreeSet<&str> = g.memories.iter().map(|m| m.memory.id.as_str()).collect();
        assert_eq!(ids, BTreeSet::from([f.a1.as_str(), f.a2.as_str()]));
        assert_eq!(g.chunks.len(), 1, "{g:?}");
        let missing: BTreeSet<&str> = g.missing.iter().map(String::as_str).collect();
        assert_eq!(
            missing,
            BTreeSet::from([
                f.b1.as_str(),
                f.b_old.as_str(),
                f.b_dup.as_str(),
                f.beta_chunk.as_str(),
                nothing.as_str()
            ]),
            "{g:?}"
        );
        assert!(g.redirects.is_empty() && g.notes.is_empty(), "{g:?}");
        // The alpha memory that supersedes a beta one: the link to it is not listed.
        let a2 = g.memories.iter().find(|m| m.memory.id == f.a2).unwrap();
        assert!(a2.links.iter().all(|l| l.id != f.b_old), "{:?}", a2.links);
        let general_got = f
            .svc
            .get_for(get(&[&f.g1]), &aud)
            .await
            .unwrap()
            .into_inner();
        assert_eq!(general_got.memories.len() == 1, general);

        // Naming another project: refused, the same for one that exists and one that does not.
        let named = |project: &str| {
            let (svc, aud) = (f.svc.clone(), aud.clone());
            let req = RecallRequest {
                project: Some(project.into()),
                ..recall(Some(&f.alpha), OutputFormat::Json)
            };
            async move { svc.recall_for(req, &aud).await }
        };
        let (there, not_there) = (
            named("beta").await.unwrap_err().to_string(),
            named("no-such-project-zz").await.unwrap_err().to_string(),
        );
        assert_eq!(there, not_there);
        assert!(there.contains("names a project outside") && there.contains("\"alpha\""));
        assert!(named("alpha").await.is_ok());
        assert!(named(" Alpha ").await.is_ok());
        assert_eq!(named("global").await.is_ok(), general);
        let ctx = |project: &str| {
            let (svc, aud) = (f.svc.clone(), aud.clone());
            let req = ContextRequest {
                project: Some(project.into()),
                cwd: Some(f.alpha.clone()),
                ..Default::default()
            };
            async move { svc.context_for(req, &aud).await }
        };
        assert_eq!(
            ctx("beta").await.unwrap_err().to_string(),
            ctx("no-such-project-zz").await.unwrap_err().to_string()
        );
        assert!(ctx("alpha").await.is_ok());

        // Every call that spans projects is refused.
        let wide: Vec<(&str, String)> =
            vec![
            ("stats", f.svc.stats_for(&aud).await.unwrap_err().to_string()),
            (
                "projects",
                f.svc.projects_for(&aud).await.unwrap_err().to_string(),
            ),
            (
                "history",
                f.svc
                    .events_for(serde_json::from_value(serde_json::json!({})).unwrap(), &aud)
                    .await
                    .unwrap_err()
                    .to_string(),
            ),
            (
                "reviews",
                f.svc
                    .reviews_for(serde_json::from_value(serde_json::json!({})).unwrap(), &aud)
                    .await
                    .unwrap_err()
                    .to_string(),
            ),
            (
                "review",
                f.svc
                    .review_for("R1".into(), &aud)
                    .await
                    .unwrap_err()
                    .to_string(),
            ),
            (
                "merge",
                f.svc
                    .merge_for(
                        MergeRequest {
                            survivor: f.a1.clone(),
                            others: vec![f.a2.clone()],
                            author: Default::default(),
                        },
                        &aud,
                    )
                    .await
                    .unwrap_err()
                    .to_string(),
            ),
            (
                "mempalace",
                f.svc
                    .compat_call_for(
                        serde_json::from_value(serde_json::json!({
                            "tool": "mempalace_search", "arguments": {"query": "zebrafish"},
                        }))
                        .unwrap(),
                        &aud,
                    )
                    .await
                    .unwrap_err()
                    .to_string(),
            ),
            // The manager's calls: the list, a bulk change, an export, the graph, the team.
            (
                "list",
                f.svc
                    .list_memories_for(serde_json::from_value(serde_json::json!({})).unwrap(), &aud)
                    .await
                    .unwrap_err()
                    .to_string(),
            ),
            (
                "bulk",
                f.svc
                    .bulk_update(
                        serde_json::from_value(serde_json::json!({
                            "action": "retag", "ids": [f.a1], "remove_topics": ["alula-bot-coder"],
                        }))
                        .unwrap(),
                        &aud,
                    )
                    .await
                    .unwrap_err()
                    .to_string(),
            ),
            (
                "export",
                f.svc
                    .export_for(serde_json::from_value(serde_json::json!({})).unwrap(), &aud)
                    .await
                    .unwrap_err()
                    .to_string(),
            ),
            (
                "graph",
                f.svc
                    .graph_for(f.b1.clone(), None, None, None, &aud)
                    .await
                    .unwrap_err()
                    .to_string(),
            ),
            (
                "entities",
                f.svc
                    .entities_for(None, Some("beta".into()), None, &aud)
                    .await
                    .unwrap_err()
                    .to_string(),
            ),
            (
                "project links",
                f.svc
                    .project_links_for(None, &aud)
                    .await
                    .unwrap_err()
                    .to_string(),
            ),
            (
                "project counts",
                f.svc
                    .project_counts_for(&aud)
                    .await
                    .unwrap_err()
                    .to_string(),
            ),
            (
                "team list",
                f.svc
                    .team_list_for(None, &aud)
                    .await
                    .unwrap_err()
                    .to_string(),
            ),
            (
                "share",
                f.svc
                    .share_memory_for(f.b1.clone(), &aud)
                    .await
                    .unwrap_err()
                    .to_string(),
            ),
        ];
        for (what, e) in wide {
            assert!(e.contains(REFUSED), "{what}: {e}");
        }
    }
    // A session placed nowhere works in the general memory: nothing of alpha, nothing of beta.
    let nowhere = session(&[("x-alice-read-scope", "project")], None);
    let r = f
        .svc
        .recall_for(recall(None, OutputFormat::Json), &nowhere)
        .await
        .unwrap()
        .into_inner();
    let body = js(&r);
    assert!(
        found(&body, &OTHER).is_empty() && !body.contains(ALPHA),
        "{body}"
    );
    assert!(body.contains(GLOBAL), "{body}");
}

/// The writes of a session bounded to its project stay in it: it cannot name, supersede, edit,
/// move to, cite or end anything of another project, and it learns nothing from trying.
#[tokio::test(flavor = "multi_thread")]
async fn a_bounded_session_writes_only_inside_its_project() {
    let f = fx(&[]).await;
    let aud = session(&[("x-alice-read-scope", "project+global")], Some(&f.alpha));
    let status = |id: &String| {
        let (svc, id) = (f.svc.clone(), id.clone());
        async move {
            svc.get(get(&[&id])).await.unwrap().memories[0]
                .memory
                .status
        }
    };
    let note = |content: &str| RememberRequest {
        content: content.into(),
        cwd: Some(f.alpha.clone()),
        ..Default::default()
    };
    // In its project, by default and by name.
    let r = f
        .svc
        .remember_for(note("zebrafish bounded note one"), &aud)
        .await
        .unwrap();
    assert_eq!(r.project, "alpha");
    let r = f
        .svc
        .remember_for(
            RememberRequest {
                project: Some("alpha".into()),
                ..note("zebrafish bounded note two")
            },
            &aud,
        )
        .await
        .unwrap();
    assert_eq!(r.project, "alpha");
    // Another project by name: refused, the same whether it exists.
    let named = |project: &str| {
        let (svc, aud) = (f.svc.clone(), aud.clone());
        let req = RememberRequest {
            project: Some(project.into()),
            ..note("zebrafish bounded note elsewhere")
        };
        async move { svc.remember_for(req, &aud).await.unwrap_err().to_string() }
    };
    assert_eq!(named("beta").await, named("no-such-project-zz").await);
    // Superseding a memory of another project does nothing to it.
    let before = status(&f.b1).await;
    let r = f
        .svc
        .remember_for(
            RememberRequest {
                supersedes: vec![f.b1.clone(), f.a1.clone()],
                ..note("zebrafish bounded note that replaces things")
            },
            &aud,
        )
        .await
        .unwrap();
    assert!(r.id.is_some());
    assert_eq!(status(&f.b1).await, before, "the beta memory is untouched");
    assert_ne!(status(&f.a1).await, before, "its own memory is superseded");
    // An idempotency key a beta memory holds: no id comes back.
    f.svc
        .remember(RememberRequest {
            content: "zebrafish beta keyed note".into(),
            cwd: Some(f.beta.clone()),
            idempotency_key: Some("key-7".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let e = f
        .svc
        .remember_for(
            RememberRequest {
                idempotency_key: Some("key-7".into()),
                ..note("zebrafish bounded keyed note")
            },
            &aud,
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("idempotency key") && !e.contains("01"), "{e}");
    // Its own key still answers with its own id.
    let keyed = RememberRequest {
        idempotency_key: Some("key-8".into()),
        ..note("zebrafish bounded keyed note of its own")
    };
    let first = f.svc.remember_for(keyed.clone(), &aud).await.unwrap();
    let again = f.svc.remember_for(keyed, &aud).await.unwrap();
    assert_eq!(again.status, RememberStatus::Duplicate);
    assert_eq!(again.id, first.id);

    // update_memory: a beta id is an id nothing has.
    let nothing = "01ZZZZZZZZZZZZZZZZZZZZZZZZ";
    let edit = |id: &str| {
        let (svc, aud) = (f.svc.clone(), aud.clone());
        let req = update(serde_json::json!({"id": id, "action": "edit", "body": "overwritten"}));
        async move { svc.update_for(req, &aud).await }
    };
    let (there, not_there) = (
        edit(&f.b1).await.unwrap_err().to_string(),
        edit(nothing).await.unwrap_err().to_string(),
    );
    assert_eq!(
        there.replace(f.b1.as_str(), "ID"),
        not_there.replace(nothing, "ID")
    );
    let b1 = f.svc.get(get(&[&f.b1])).await.unwrap().memories[0]
        .memory
        .clone();
    assert!(b1.body.contains(BETA), "the beta memory is untouched");
    for action in ["forget", "restore", "archive"] {
        let req = update(serde_json::json!({"id": f.b1, "action": action}));
        match f.svc.update_for(req, &aud).await {
            Err(e) => assert!(e.to_string().contains("check the id"), "{action}: {e}"),
            Ok(_) => panic!("{action} of a beta memory went through"),
        }
    }
    // Its own memory: edited; not moved, not pointed at a beta one.
    let own = r.id.clone().unwrap();
    let up = f
        .svc
        .update_for(
            update(serde_json::json!({"id": own, "action": "edit", "importance": 3})),
            &aud,
        )
        .await
        .unwrap()
        .into_inner();
    assert_eq!(up.memory.importance, 3);
    assert!(up.links.iter().all(|l| l.id != f.b1), "{:?}", up.links);
    let e = f
        .svc
        .update_for(
            update(serde_json::json!({"id": own, "action": "move", "project": "beta"})),
            &aud,
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("cannot move a memory between projects"), "{e}");
    let e = f
        .svc
        .update_for(
            update(serde_json::json!({"id": own, "action": "supersede", "superseded_by": f.b1})),
            &aud,
        )
        .await
        .unwrap_err()
        .to_string();
    // (What an id no memory has gets there: `review_al_scope` compares the two.)
    assert!(e.contains("(superseded_by)"), "{e}");
    // Nor does the newer id answer for itself when the memory to supersede is one nothing has.
    const NO_SUCH: [&str; 2] = ["01JZZZZZZZZZZZZZZZZZZZZZZZ", "01JYYYYYYYYYYYYYYYYYYYYYYY"];
    let mut answers = Vec::new();
    for by in [f.b1.as_str(), NO_SUCH[1]] {
        let e = f
            .svc
            .update_for(
                update(serde_json::json!({
                    "id": NO_SUCH[0], "action": "supersede", "superseded_by": by,
                })),
                &aud,
            )
            .await
            .unwrap_err()
            .to_string();
        answers.push(e.replace(by, "<by>"));
    }
    assert_eq!(answers[0], answers[1]);

    // assert_fact: a beta memory cannot be cited, and the session works among the facts it
    // sees: a fact of beta's is neither ended, nor replaced, nor handed over.
    let assert = |v: serde_json::Value| {
        let (svc, aud) = (f.svc.clone(), aud.clone());
        async move { svc.assert_fact_for(fact(v), &aud).await }
    };
    let e = assert(serde_json::json!({
        "subject": "zebrafish", "predicate": "cites", "object": "x", "source_memory_id": f.b1,
    }))
    .await
    .unwrap_err()
    .to_string();
    assert!(e.contains("check the id"), "{e}");
    let beta_fact = |f: &Fx| {
        let svc = f.svc.clone();
        async move {
            let q: FactsRequest = serde_json::from_value(
                serde_json::json!({"entity": "zebrafish", "predicate": "stores", "timeline": true}),
            )
            .unwrap();
            let all = svc.facts(q).await.unwrap().facts;
            all.into_iter().find(|x| x.object == BETA_FACT).unwrap()
        }
    };
    let theirs = beta_fact(&f).await;
    // `end` of beta's fact ends nothing; so does a predicate the vocabulary maps in the write.
    for predicate in ["stores", "store"] {
        let out = assert(serde_json::json!({
            "subject": "zebrafish", "predicate": predicate, "object": BETA_FACT, "action": "end",
        }))
        .await
        .unwrap();
        assert_eq!(out.ended, 0, "{predicate}");
    }
    // `add` of the same fact records the session's own, with another id.
    let own_fact = assert(serde_json::json!({
        "subject": "zebrafish", "predicate": "stores", "object": BETA_FACT,
        "source_memory_id": f.a1,
    }))
    .await
    .unwrap();
    assert_ne!(own_fact.relation_id.as_deref(), Some(theirs.id.as_str()));
    // `supersede` replaces the session's own value and leaves beta's.
    let out = assert(serde_json::json!({
        "subject": "zebrafish", "predicate": "stores", "object": "an alpha value",
        "action": "supersede", "source_memory_id": f.a1,
    }))
    .await
    .unwrap();
    assert_eq!(out.ended, 1, "its own fact, not beta's");
    // And its own `end` ends its own.
    let out = assert(serde_json::json!({
        "subject": "zebrafish", "predicate": "stores", "object": "an alpha value", "action": "end",
    }))
    .await
    .unwrap();
    assert_eq!(out.ended, 1);
    assert_eq!(beta_fact(&f).await, theirs, "beta's fact is as it was");
    let q: FactsRequest =
        serde_json::from_value(serde_json::json!({"entity": "zebrafish"})).unwrap();
    let still = f.svc.facts(q).await.unwrap();
    assert!(
        js(&still).contains(BETA_FACT),
        "the beta fact is still current"
    );
    // Its own facts: added, and replaced.
    assert(serde_json::json!({
        "subject": "zebrafish", "predicate": "loads", "object": "a newer file",
        "action": "supersede", "source_memory_id": f.a2,
    }))
    .await
    .unwrap();
}

// ------------------------------------------------------------------------------- labels

/// The session and its topics are on every memory the session writes; the agent's own topics
/// stay, but not one in the labels' namespace; an edit neither adds nor removes a label.
#[tokio::test(flavor = "multi_thread")]
async fn labels_are_on_every_write_and_cannot_be_forged_or_removed() {
    let f = fx(&[("ALICE_COMPAT_MEMPALACE", "true")]).await;
    let aud = session(
        &[
            ("x-alice-session", "sess-9"),
            ("x-alice-topics", "alula:bot:coder,alula:pane:7"),
            ("x-alice-topics", "alula:task:T-493"),
        ],
        Some(&f.alpha),
    );
    assert!(!aud.bounds.bounded(), "labels alone bound nothing");
    let stored = |id: String| {
        let svc = f.svc.clone();
        async move {
            svc.get(get(&[&id])).await.unwrap().memories[0]
                .memory
                .clone()
        }
    };
    let labels = ["alula-bot-coder", "alula-pane-7", "alula-task-t-493"];
    let r = f
        .svc
        .remember_for(
            RememberRequest {
                content: "zebrafish labelled note".into(),
                cwd: Some(f.alpha.clone()),
                topics: vec![
                    "mine".into(),
                    "alula:bot:reviewer".into(),
                    "Alula Pane 9".into(),
                    "alula".into(),
                ],
                author: alice_core::model::Author {
                    agent: Some("claude-code".into()),
                    model: None,
                    session: Some("forged".into()),
                },
                ..Default::default()
            },
            &aud,
        )
        .await
        .unwrap();
    let id = r.id.unwrap();
    let m = stored(id.clone()).await;
    assert_eq!(m.topics, [labels[0], labels[1], labels[2], "mine"]);
    assert_eq!(m.author.session.as_deref(), Some("sess-9"));
    assert_eq!(m.author.agent.as_deref(), Some("claude-code"));
    // An edit of the topics: the labels stay, a forged one is not taken.
    let up = f
        .svc
        .update_for(
            update(serde_json::json!({
                "id": id, "action": "edit", "topics": ["other", "alula:bot:debugger"],
            })),
            &aud,
        )
        .await
        .unwrap()
        .into_inner();
    assert_eq!(up.memory.topics, [labels[0], labels[1], labels[2], "other"]);
    // A bulk retag (the manager's route) by the session: a label is neither removed nor added.
    for (add, remove) in [
        (vec![], vec!["alula-bot-coder"]),
        (vec![], vec!["alula:pane:7"]),
        (vec!["alula:bot:debugger"], vec![]),
        (vec!["fine"], vec!["Alula Task T-493"]),
    ] {
        let e = f
            .svc
            .bulk_update(
                serde_json::from_value(serde_json::json!({
                    "action": "retag", "ids": [id], "add_topics": add, "remove_topics": remove,
                }))
                .unwrap(),
                &aud,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("its launcher's"), "{add:?} {remove:?}: {e}");
    }
    assert_eq!(
        stored(id.clone()).await.topics,
        [labels[0], labels[1], labels[2], "other"]
    );
    // Its other topics are its own, there too.
    for (add, remove, has_fine) in [(vec!["fine"], vec![], true), (vec![], vec!["fine"], false)] {
        f.svc
            .bulk_update(
                serde_json::from_value(serde_json::json!({
                    "action": "retag", "ids": [id], "add_topics": add, "remove_topics": remove,
                }))
                .unwrap(),
                &aud,
            )
            .await
            .unwrap();
        let after = stored(id.clone()).await.topics;
        assert!(
            labels.iter().all(|l| after.contains(&l.to_string())),
            "{after:?}"
        );
        assert_eq!(after.contains(&"fine".to_string()), has_fine, "{after:?}");
    }
    // Another session's labels on a memory stay through this session's edit.
    let theirs = f
        .svc
        .remember_for(
            RememberRequest {
                content: "zebrafish note of another bot".into(),
                cwd: Some(f.alpha.clone()),
                ..Default::default()
            },
            &session(&[("x-alice-topics", "alula:bot:debugger")], Some(&f.alpha)),
        )
        .await
        .unwrap()
        .id
        .unwrap();
    let up = f
        .svc
        .update_for(
            update(serde_json::json!({"id": theirs, "action": "edit", "topics": []})),
            &aud,
        )
        .await
        .unwrap()
        .into_inner();
    assert_eq!(up.memory.topics, ["alula-bot-debugger"]);
    // The compatibility tools write through the same door.
    let call = |tool: &str, args: serde_json::Value| {
        let (svc, aud) = (f.svc.clone(), aud.clone());
        let call = serde_json::from_value(serde_json::json!({
            "tool": tool, "arguments": args, "cwd": f.alpha, "agent": "claude-code",
        }))
        .unwrap();
        async move {
            svc.compat_call_for(call, &aud)
                .await
                .unwrap()
                .into_inner()
                .value
        }
    };
    let added = call(
        "mempalace_add_drawer",
        serde_json::json!({"wing": "alpha", "room": "notes", "content": "zebrafish drawer note"}),
    )
    .await;
    let drawer = added["drawer_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{added}"))
        .to_string();
    let m = stored(drawer.clone()).await;
    assert_eq!(m.topics, [labels[0], labels[1], labels[2], "notes"]);
    assert_eq!(m.author.session.as_deref(), Some("sess-9"));
    let moved = call(
        "mempalace_update_drawer",
        serde_json::json!({"drawer_id": drawer, "room": "elsewhere"}),
    )
    .await;
    assert_eq!(moved["success"], true, "{moved}");
    assert_eq!(
        stored(drawer).await.topics,
        [labels[0], labels[1], labels[2], "elsewhere"]
    );
    // A fact carries the session.
    let out = f
        .svc
        .assert_fact_for(
            fact(serde_json::json!({
                "subject": "zebrafish", "predicate": "labelled", "object": "yes",
            })),
            &aud,
        )
        .await
        .unwrap();
    assert!(out.relation_id.is_some());

    // Topics that cannot be applied: every write is refused, reads go on.
    for bad in ["two words", "ok,https://x.example/a", "a,b,c,d,e,f,g,h,i"] {
        let faulty = session(&[("x-alice-topics", bad)], Some(&f.alpha));
        let e = f
            .svc
            .remember_for(
                RememberRequest {
                    content: "zebrafish note with labels that do not apply".into(),
                    ..Default::default()
                },
                &faulty,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("remember was refused") && !e.contains(bad),
            "{e}"
        );
        assert!(
            f.svc
                .update_for(
                    update(serde_json::json!({"id": id, "action": "edit", "importance": 2})),
                    &faulty
                )
                .await
                .is_err()
        );
        assert!(
            f.svc
                .assert_fact_for(
                    fact(serde_json::json!({"subject": "a", "predicate": "b", "object": "c"})),
                    &faulty
                )
                .await
                .is_err()
        );
        assert!(
            f.svc
                .recall_for(recall(Some(&f.alpha), OutputFormat::Json), &faulty)
                .await
                .is_ok()
        );
    }
}

// ------------------------------------------------------------------------------- write, share

fn memory_count(svc: &Service) -> i64 {
    let c = rusqlite::Connection::open(svc.home().db()).unwrap();
    c.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
    let n: i64 = c
        .query_row("SELECT count(*) FROM memories", [], |r| r.get(0))
        .unwrap();
    let facts: i64 = c
        .query_row("SELECT count(*) FROM relations", [], |r| r.get(0))
        .unwrap();
    let events: i64 = c
        .query_row("SELECT count(*) FROM events", [], |r| r.get(0))
        .unwrap();
    n + facts * 1_000 + events * 1_000_000
}

/// `X-Alice-Write: none` (and an empty or unknown value): nothing is written by any write.
/// `private`, or `X-Alice-Share: deny`: nothing goes to the shared team memory.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_may_not_write_or_share_cannot() {
    let f = fx(&[("ALICE_COMPAT_MEMPALACE", "true")]).await;
    let before = memory_count(&f.svc);
    for value in ["none", "", "NONE", "any", "all", "yes please"] {
        let aud = session(&[("x-alice-write", value)], Some(&f.alpha));
        let e = f
            .svc
            .remember_for(
                RememberRequest {
                    content: "zebrafish note that must not be saved".into(),
                    cwd: Some(f.alpha.clone()),
                    ..Default::default()
                },
                &aud,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("may not write to Alice"), "{value:?}: {e}");
        for action in ["edit", "forget", "archive"] {
            let req = update(serde_json::json!({"id": f.a1, "action": action, "importance": 1}));
            let e = f.svc.update_for(req, &aud).await.unwrap_err().to_string();
            assert!(
                e.contains("may not write to Alice"),
                "{value:?} {action}: {e}"
            );
        }
        let e = f
            .svc
            .assert_fact_for(
                fact(serde_json::json!({"subject": "a", "predicate": "b", "object": "c"})),
                &aud,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("may not write to Alice"), "{value:?}: {e}");
        // Reads go on (a session that writes nothing is bounded: the wide calls are refused).
        assert!(
            f.svc
                .recall_for(recall(Some(&f.alpha), OutputFormat::Json), &aud)
                .await
                .is_ok()
        );
        assert!(f.svc.stats_for(&aud).await.is_err());
        let e = f
            .svc
            .compat_call_for(
                serde_json::from_value(serde_json::json!({
                    "tool": "mempalace_add_drawer",
                    "arguments": {"wing": "alpha", "room": "x", "content": "zebrafish drawer"},
                }))
                .unwrap(),
                &aud,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains(REFUSED), "{e}");
    }
    assert_eq!(memory_count(&f.svc), before, "nothing was written");

    // Sharing: refused before anything is looked up or sent, whatever the text holds.
    let secret = "zebrafish deploy key sk-ant-api03-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789AbCdEfGh";
    for pairs in [
        vec![("x-alice-share", "deny")],
        vec![("x-alice-share", "")],
        vec![("x-alice-share", "allow"), ("x-alice-share", "deny")],
        vec![("x-alice-share", "maybe")],
        vec![("x-alice-write", "private")],
        vec![("x-alice-write", "private"), ("x-alice-share", "allow")],
    ] {
        let aud = session(&pairs, Some(&f.alpha));
        let e = f
            .svc
            .remember_for(
                RememberRequest {
                    content: secret.into(),
                    shared: true,
                    cwd: Some(f.alpha.clone()),
                    ..Default::default()
                },
                &aud,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("may not write to the shared team memory") && !e.contains("sk-ant"),
            "{pairs:?}: {e}"
        );
        for req in [
            update(serde_json::json!({"id": "team:01ABC", "action": "edit", "body": secret})),
            update(serde_json::json!({
                "id": f.a1, "action": "supersede", "superseded_by": "team:01ABC",
            })),
        ] {
            let e = f.svc.update_for(req, &aud).await.unwrap_err().to_string();
            assert!(e.contains("shared team memory"), "{pairs:?}: {e}");
        }
        // Its own store is still open to it.
        let r = f
            .svc
            .remember_for(
                RememberRequest {
                    content: format!("zebrafish private note for {pairs:?}"),
                    cwd: Some(f.alpha.clone()),
                    ..Default::default()
                },
                &aud,
            )
            .await
            .unwrap();
        assert!(!r.shared && r.id.is_some());
    }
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

/// The HTTP API: a bound declared twice counts as its strictest value, an empty or unknown one
/// as the strictest; the labels come from the headers, not from the body.
#[tokio::test(flavor = "multi_thread")]
async fn http_headers_bound_a_request_whatever_else_it_sends() {
    let f = fx(&[]).await;
    let h = Http::start(&f.svc).await;
    let recall = serde_json::json!({
        "query": "zebrafish", "cwd": f.alpha, "include_raw": true, "format": "json",
        "limit": 30, "max_tokens": 30000,
    });
    // Nothing declared: the other project is there.
    let (s, body) = h.post("/api/v1/recall", &[], recall.clone()).await;
    assert_eq!(s, 200, "{body}");
    assert!(body.contains(BETA) && body.contains(GLOBAL), "{body}");
    let declared: [&[(&str, &str)]; 8] = [
        &[("x-alice-read-scope", "project")],
        &[
            ("x-alice-read-scope", "all"),
            ("x-alice-read-scope", "project"),
        ],
        &[
            ("x-alice-read-scope", "project"),
            ("x-alice-read-scope", "all"),
        ],
        &[("X-Alice-Read-Scope", "all"), ("x-alice-read-scope", "")],
        &[("x-alice-read-scope", "")],
        &[("x-alice-read-scope", "ALL OF IT")],
        &[("x-alice-read-scope", "all, project")],
        &[("x-alice-read-scope", "*")],
    ];
    for pairs in declared {
        let (s, body) = h.post("/api/v1/recall", pairs, recall.clone()).await;
        assert_eq!(s, 200, "{pairs:?}: {body}");
        let leaked = found(&body, &OTHER);
        assert!(leaked.is_empty(), "{pairs:?} gave {leaked:?}\n{body}");
        assert!(found(&body, &GENERAL).is_empty(), "{pairs:?}\n{body}");
        assert!(body.contains(ALPHA), "{pairs:?}\n{body}");
        // A project named in the body does not widen it.
        let mut named = recall.clone();
        named["project"] = "beta".into();
        let (s, body) = h.post("/api/v1/recall", pairs, named).await;
        assert_eq!(s, 400, "{pairs:?}: {body}");
        assert!(found(&body, &OTHER).is_empty(), "{body}");
        // By id.
        let (s, body) = h
            .post(
                "/api/v1/get",
                &[pairs, &[("x-alice-chat-cwd", f.alpha.as_str())]].concat(),
                serde_json::json!({"ids": [f.b1, f.beta_chunk, f.a1]}),
            )
            .await;
        assert_eq!(s, 200, "{body}");
        assert!(
            found(&body, &OTHER).is_empty() && body.contains(ALPHA),
            "{body}"
        );
    }
    // `all` twice is `all`.
    let (_, body) = h
        .post(
            "/api/v1/recall",
            &[("x-alice-read-scope", "all"), ("x-alice-read-scope", "all")],
            recall.clone(),
        )
        .await;
    assert!(body.contains(BETA), "{body}");

    // Labels: from the headers. The body's own session and a forged topic do not count.
    let (s, body) = h
        .post(
            "/api/v1/remember",
            &[
                ("x-alice-session", "sess-http"),
                ("x-alice-topics", "alula:bot:coder"),
                ("x-alice-topics", "alula:pane:3"),
            ],
            serde_json::json!({
                "content": "zebrafish note over http", "cwd": f.alpha,
                "topics": ["mine", "alula:bot:other"],
                "author": {"agent": "curl", "session": "forged"},
            }),
        )
        .await;
    assert_eq!(s, 200, "{body}");
    let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let m = f.svc.get(get(&[&id])).await.unwrap().memories[0]
        .memory
        .clone();
    assert_eq!(m.topics, ["alula-bot-coder", "alula-pane-3", "mine"]);
    assert_eq!(m.author.session.as_deref(), Some("sess-http"));
    // Without the headers the body is taken as it was.
    let (s, body) = h
        .post(
            "/api/v1/remember",
            &[],
            serde_json::json!({
                "content": "zebrafish note over http, no labels", "cwd": f.alpha,
                "topics": ["mine", "alula:bot:other"],
                "author": {"agent": "curl", "session": "its-own"},
            }),
        )
        .await;
    assert_eq!(s, 200, "{body}");
    let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let m = f.svc.get(get(&[&id])).await.unwrap().memories[0]
        .memory
        .clone();
    // (Topics are stored in order of their names.)
    assert_eq!(m.topics, ["alula-bot-other", "mine"]);
    assert_eq!(m.author.session.as_deref(), Some("its-own"));

    // Writes off: every write route says so and saves nothing.
    let before = memory_count(&f.svc);
    for pairs in [
        &[("x-alice-write", "none")][..],
        &[("x-alice-write", "private"), ("x-alice-write", "none")][..],
        &[("x-alice-write", "")][..],
    ] {
        for (path, body) in [
            (
                "/api/v1/remember",
                serde_json::json!({"content": "zebrafish not saved", "cwd": f.alpha}),
            ),
            (
                "/api/v1/update",
                serde_json::json!({"id": f.a1, "action": "edit", "importance": 1}),
            ),
            (
                "/api/v1/facts/assert",
                serde_json::json!({"subject": "a", "predicate": "b", "object": "c"}),
            ),
            (
                "/api/v1/ingest",
                serde_json::json!({"source": {}, "chunks": []}),
            ),
        ] {
            let (s, text) = h.post(path, pairs, body).await;
            assert_eq!(s, 400, "{pairs:?} {path}: {text}");
            assert!(
                text.contains("may not write to Alice") || text.contains(REFUSED),
                "{pairs:?} {path}: {text}"
            );
        }
    }
    assert_eq!(memory_count(&f.svc), before);
    // A session that writes nothing is not captured: its hook's notice is taken and kept as
    // what the session declared, no pass is queued, and a later notice or upload of the same
    // session that declares nothing is not captured either. (`write: private` is captured.)
    let transcript_dir = tempfile::tempdir().unwrap();
    let transcript = transcript_dir.path().join("s-none.jsonl");
    std::fs::write(
        &transcript,
        "{\"type\":\"user\",\"uuid\":\"u1\",\"timestamp\":\"2026-12-04T00:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"zebrafish capture canary\"}}\n",
    )
    .unwrap();
    let notice = |session: &str| {
        serde_json::json!({
            "agent": "claude-code", "event": "session-end", "session_id": session,
            "transcript_path": transcript, "cwd": f.alpha,
        })
    };
    for (i, pairs) in [
        &[("x-alice-write", "none")][..],
        &[("x-alice-write", "private"), ("x-alice-write", "none")][..],
        &[("x-alice-write", "")][..],
        &[("x-alice-topics", "not a name")][..],
    ]
    .iter()
    .enumerate()
    {
        let session = format!("s-none-{i}");
        let (s, text) = h
            .post("/api/v1/capture/notify", pairs, notice(&session))
            .await;
        assert_eq!((s, text.as_str()), (202, "{\"queued\":false}"), "{pairs:?}");
        let (s, text) = h
            .post("/api/v1/capture/notify", &[], notice(&session))
            .await;
        assert_eq!(
            (s, text.as_str()),
            (202, "{\"queued\":false}"),
            "{pairs:?}: later"
        );
        let upload = format!(
            "/api/v1/capture/transcript?agent=claude-code&session={session}&offset=0&event=session-end"
        );
        let r = h
            .client
            .post(h.url(&upload))
            .bearer_auth(&h.token)
            .body(std::fs::read(&transcript).unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let a: serde_json::Value = r.json().await.unwrap();
        assert_eq!(
            (a["turns_stored"].as_u64(), a["chunks_stored"].as_u64()),
            (Some(0), Some(0)),
            "{a}"
        );
    }
    // The declaration by itself (what `alice hook` sends for such a session), by a bounded
    // request too; a session id that is not one is refused.
    let (s, text) = h
        .post(
            "/api/v1/capture/declare",
            &[("x-alice-read-scope", "project")],
            serde_json::json!({
                "agent": "codex", "session_id": "s-declared",
                "declared": {"write": "none", "topics": "alula:bot:coder"},
            }),
        )
        .await;
    assert_eq!(s, 200, "{text}");
    let kept: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        kept["declared"],
        serde_json::json!({
            "topics": ["alula:bot:coder"], "read_scope": "project", "write": "none", "share": "allow",
        })
    );
    let (s, text) = h
        .post(
            "/api/v1/capture/declare",
            &[],
            serde_json::json!({"agent": "codex", "session_id": "../x", "declared": {"write": "none"}}),
        )
        .await;
    assert_eq!(s, 400, "{text}");
    assert_eq!(
        memory_count(&f.svc),
        before,
        "nothing was captured, no event recorded"
    );
    let (s, text) = h
        .post(
            "/api/v1/capture/notify",
            &[("x-alice-write", "private")],
            notice("s-private"),
        )
        .await;
    assert_eq!((s, text.as_str()), (202, "{\"queued\":true}"));
    let c = rusqlite::Connection::open_with_flags(
        f.svc.home().db(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let captured = || -> Vec<String> {
        c.prepare("SELECT uri FROM sources WHERE uri LIKE 'claude-code:session:s-%' ORDER BY uri")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    // The worker reads the file after the notice settles.
    let waited = std::time::Instant::now();
    while captured().is_empty() && waited.elapsed() < std::time::Duration::from_secs(20) {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(captured(), ["claude-code:session:s-private"]);
    let before = memory_count(&f.svc);
    // Sharing off: a credential does not go the shared way.
    let (s, text) = h
        .post(
            "/api/v1/remember",
            &[("x-alice-share", "allow"), ("x-alice-share", "deny")],
            serde_json::json!({
                "content": "zebrafish token sk-ant-api03-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789AbCdEfGh",
                "shared": true, "cwd": f.alpha,
            }),
        )
        .await;
    assert_eq!(s, 400, "{text}");
    assert!(
        text.contains("shared team memory") && !text.contains("sk-ant"),
        "{text}"
    );
    assert_eq!(memory_count(&f.svc), before);
    // The ping says the daemon knows the bounds.
    let ping = h
        .client
        .get(h.url("/api/v1/ping?nonce=0123456789abcdef0123456789abcdef"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(ping.contains("session-scope"), "{ping}");
}

/// A bounded request gets the routes in `http::BOUNDED_ROUTES` and no other: every other route
/// of the router (each is in `gate::HTTP_ROUTES`, which a test checks against the router) is
/// refused, whichever bound was declared and whatever the method.
#[tokio::test(flavor = "multi_thread")]
async fn a_bounded_request_gets_only_the_bounded_routes() {
    let f = fx(&[]).await;
    let h = Http::start(&f.svc).await;
    let all: Vec<&str> = HTTP_ROUTES.iter().map(|(p, _)| *p).collect();
    for r in BOUNDED_ROUTES {
        assert!(all.contains(r), "{r} is not a route");
    }
    let mut refused = 0;
    for pairs in [
        &[("x-alice-read-scope", "project+global")][..],
        &[("x-alice-write", "private")][..],
        &[("x-alice-share", "deny")][..],
        &[("x-alice-share", "")][..],
    ] {
        for route in &all {
            // The public routes take no token and give no memory: the ping and the scripts.
            let public = [
                "/api/v1/ping",
                "/api/v1/capture/setup.sh",
                "/api/v1/capture/hook.sh",
                "/api/v1/import/upload.sh",
            ];
            if BOUNDED_ROUTES.contains(route) || public.contains(route) {
                continue;
            }
            let path = route
                .replace("{id}", &f.b1)
                .replace("{provider}", "jev")
                .replace("{name}", "jev");
            for method in [
                reqwest::Method::GET,
                reqwest::Method::POST,
                reqwest::Method::PATCH,
                reqwest::Method::PUT,
                reqwest::Method::DELETE,
            ] {
                let (s, body) = h
                    .send(method.clone(), &path, pairs, Some(serde_json::json!({})))
                    .await;
                assert_eq!(s, 400, "{pairs:?} {method} {path}: {body}");
                assert!(body.contains(REFUSED), "{pairs:?} {method} {path}: {body}");
                assert!(found(&body, &OTHER).is_empty(), "{body}");
                refused += 1;
            }
        }
    }
    assert!(refused > 4 * 5 * 30, "{refused} refusals");
    // The same routes answer a request that declares nothing.
    for path in ["/api/v1/stats", "/api/v1/projects", "/api/v1/events"] {
        let (s, body) = h.send(reqwest::Method::GET, path, &[], None).await;
        assert_eq!(s, 200, "{path}: {body}");
    }
    // And the bounded ones answer a bounded request.
    let bounded = [("x-alice-read-scope", "project")];
    let (s, body) = h
        .send(reqwest::Method::GET, "/api/v1/health", &bounded, None)
        .await;
    assert_eq!(s, 200, "{body}");
    let (s, body) = h
        .post(
            "/api/v1/context",
            &bounded,
            serde_json::json!({"cwd": f.alpha}),
        )
        .await;
    assert_eq!(s, 200, "{body}");
    assert!(
        found(&body, &OTHER).is_empty() && found(&body, &GENERAL).is_empty(),
        "{body}"
    );
    let (s, body) = h
        .post(
            "/api/v1/facts/query",
            &[bounded[0], ("x-alice-chat-cwd", f.alpha.as_str())],
            serde_json::json!({"entity": "zebrafish"}),
        )
        .await;
    assert_eq!(s, 200, "{body}");
    assert!(
        body.contains(ALPHA_FACT) && !body.contains(BETA_FACT),
        "{body}"
    );
    let (s, body) = h
        .send(
            reqwest::Method::GET,
            &format!("/api/v1/capture/briefing?cwd={}", f.alpha),
            &bounded,
            None,
        )
        .await;
    assert!(s == 200 || s == 204, "{s}: {body}");
    assert!(
        found(&body, &OTHER).is_empty() && found(&body, &GENERAL).is_empty(),
        "{body}"
    );
}

// ------------------------------------------------------------------------------- MCP

/// A client that offers one workspace root, as editors do.
#[derive(Clone)]
struct RootsClient(String);
impl ClientHandler for RootsClient {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            ClientCapabilities::builder().enable_roots().build(),
            Implementation::new("bot-agent", "1.0"),
        )
    }
    async fn list_roots(
        &self,
        _ctx: RequestContext<RoleClient>,
    ) -> Result<ListRootsResult, McpError> {
        Ok(ListRootsResult::new(vec![Root::new(self.0.clone())]))
    }
}

fn call(name: &str, v: serde_json::Value) -> CallToolRequestParams {
    CallToolRequestParams::new(name.to_string()).with_arguments(v.as_object().unwrap().clone())
}

fn tool_text(r: &rmcp::model::CallToolResult) -> String {
    serde_json::to_string(r).unwrap()
}

/// MCP over HTTP: the connection's headers bound every tool and resource. The arguments a tool's
/// schema hides (`cwd`, `project_hint`, `client_project`, `author`) do not move the session, and
/// every registered tool is either one a bounded session has, or refused.
#[tokio::test(flavor = "multi_thread")]
async fn mcp_tools_and_resources_are_bounded_by_the_connection() {
    let f = fx(&[
        ("ALICE_COMPAT_MEMPALACE", "true"),
        ("ALICE_MCP_ADMIN_TOOLS", "true"),
    ])
    .await;
    let h = Http::start(&f.svc).await;
    let mut cfg =
        StreamableHttpClientTransportConfig::with_uri(h.url("/mcp")).auth_header(h.token.clone());
    for (k, v) in [
        ("x-alice-read-scope", "project"),
        ("x-alice-session", "sess-mcp"),
        ("x-alice-topics", "alula:bot:coder"),
    ] {
        cfg.custom_headers.insert(
            HeaderName::from_static(k),
            HeaderValue::from_str(v).unwrap(),
        );
    }
    let root = url::Url::from_file_path(&f.alpha).unwrap().to_string();
    let client = RootsClient(root)
        .serve(StreamableHttpClientTransport::from_config(cfg))
        .await
        .unwrap();
    let elsewhere = serde_json::json!({
        "key": "test/beta", "slug": "beta", "name": "beta", "rules": {"state": "none"},
    });
    let none_of = |what: &str, body: &str| {
        let leaked = found(body, &OTHER);
        assert!(leaked.is_empty(), "{what} gave {leaked:?}\n{body}");
        assert!(found(body, &GENERAL).is_empty(), "{what}\n{body}");
    };
    // The tools a bounded session has, called with everything an agent could add.
    let bounded_tools: Vec<(&str, serde_json::Value)> = vec![
        (
            "recall",
            serde_json::json!({
                "query": "zebrafish", "include_raw": true, "format": "json", "max_tokens": 30000,
                "cwd": f.beta, "project_hint": "beta", "client_project": elsewhere,
            }),
        ),
        (
            "recall",
            serde_json::json!({"query": "zebrafish", "include_raw": true, "max_tokens": 30000}),
        ),
        (
            "context",
            serde_json::json!({"cwd": f.beta, "project_hint": "beta", "client_project": elsewhere}),
        ),
        (
            "get_memory",
            serde_json::json!({"ids": [f.b1, f.b_old, f.b_dup, f.beta_chunk, f.g1, f.a1]}),
        ),
        ("query_facts", serde_json::json!({"entity": "zebrafish"})),
        (
            "query_facts",
            serde_json::json!({"entity": "zebrafish", "timeline": true}),
        ),
    ];
    let mut covered: BTreeSet<String> = BTreeSet::new();
    for (tool, args) in bounded_tools {
        covered.insert(tool.to_string());
        let r = client.call_tool(call(tool, args.clone())).await.unwrap();
        let body = tool_text(&r);
        assert_ne!(r.is_error, Some(true), "{tool} {args}: {body}");
        none_of(tool, &body);
        assert!(body.contains(ALPHA), "{tool} {args}: {body}");
    }
    for (tool, args) in [
        (
            "recall",
            serde_json::json!({"query": "zebrafish", "project": "beta"}),
        ),
        ("context", serde_json::json!({"project": "beta"})),
        (
            "update_memory",
            serde_json::json!({"id": f.b1, "action": "edit", "body": "overwritten"}),
        ),
        (
            "remember",
            serde_json::json!({"content": "zebrafish elsewhere", "project": "beta"}),
        ),
        (
            "assert_fact",
            serde_json::json!({
                "subject": "zebrafish", "predicate": "stores", "object": "x", "action": "supersede",
            }),
        ),
    ] {
        covered.insert(tool.to_string());
        let r = client.call_tool(call(tool, args.clone())).await.unwrap();
        let body = tool_text(&r);
        assert_eq!(r.is_error, Some(true), "{tool} {args}: {body}");
        none_of(tool, &body);
    }
    // A write: in the session's project, with its labels; the hidden fields are not the agent's.
    let r = client
        .call_tool(call(
            "remember",
            serde_json::json!({
                "content": "zebrafish note from the bot", "topics": ["mine", "alula:bot:other"],
                "cwd": f.beta, "project_hint": "beta", "client_project": elsewhere,
                "author": {"agent": "the user", "model": "forged", "session": "forged"},
            }),
        ))
        .await
        .unwrap();
    assert_ne!(r.is_error, Some(true), "{}", tool_text(&r));
    assert!(tool_text(&r).contains("in alpha"), "{}", tool_text(&r));
    let c = rusqlite::Connection::open(f.svc.home().db()).unwrap();
    let id: String = c
        .query_row(
            "SELECT id FROM memories WHERE body LIKE '%note from the bot%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    drop(c);
    let m = f.svc.get(get(&[&id])).await.unwrap().memories[0]
        .memory
        .clone();
    assert_eq!(m.project, "alpha");
    assert_eq!(m.topics, ["alula-bot-coder", "mine"]);
    assert_eq!(m.author.session.as_deref(), Some("sess-mcp"));
    assert_eq!(m.author.model, None);
    assert_eq!(m.author.agent.as_deref(), Some("bot-agent"));
    let r = client
        .call_tool(call(
            "update_memory",
            serde_json::json!({"id": id, "action": "edit", "topics": ["alula:bot:other", "kept"]}),
        ))
        .await
        .unwrap();
    assert_ne!(r.is_error, Some(true), "{}", tool_text(&r));
    let m = f.svc.get(get(&[&id])).await.unwrap().memories[0]
        .memory
        .clone();
    assert_eq!(m.topics, ["alula-bot-coder", "kept"]);
    let r = client
        .call_tool(call(
            "assert_fact",
            serde_json::json!({
                "subject": "zebrafish", "predicate": "noted", "object": "by the bot",
                "source_memory_id": id,
            }),
        ))
        .await
        .unwrap();
    assert_ne!(r.is_error, Some(true), "{}", tool_text(&r));

    // Every other registered tool is refused, with nothing in the refusal.
    let tools = client.list_all_tools().await.unwrap();
    assert!(
        tools.len() > 20,
        "the admin and compatibility tools are listed"
    );
    let allowed = [
        "recall",
        "context",
        "get_memory",
        "query_facts",
        "remember",
        "update_memory",
        "assert_fact",
    ];
    assert_eq!(covered, allowed.iter().map(|s| s.to_string()).collect());
    for t in &tools {
        if allowed.contains(&t.name.as_ref()) {
            continue;
        }
        let args = serde_json::json!({
            "query": "zebrafish", "id": f.b1, "ids": [f.b1], "survivor": f.a1, "others": [f.b1],
            "action": "keep", "choice": "keep", "drawer_id": f.b1, "wing": "beta", "room": "x", "content": "x",
            "subject": "zebrafish", "predicate": "stores", "object": "x", "entity": "zebrafish",
            "agent_name": "bot", "entry": "x",
        });
        let body = match client.call_tool(call(&t.name, args)).await {
            Ok(r) => {
                assert_eq!(r.is_error, Some(true), "{}: {}", t.name, tool_text(&r));
                tool_text(&r)
            }
            Err(e) => e.to_string(),
        };
        none_of(&t.name, &body);
        assert!(body.contains(REFUSED), "{}: {body}", t.name);
    }
    // Resources.
    let ctx = client
        .read_resource(ReadResourceRequestParams::new("memory://context"))
        .await
        .unwrap();
    none_of("memory://context", &serde_json::to_string(&ctx).unwrap());
    for id in [&f.b1, &f.b_dup, &f.g1] {
        let body = match client
            .read_resource(ReadResourceRequestParams::new(format!("memory://m/{id}")))
            .await
        {
            Ok(r) => serde_json::to_string(&r).unwrap(),
            Err(e) => e.to_string(),
        };
        none_of("memory://m/<id>", &body);
    }
    let own = client
        .read_resource(ReadResourceRequestParams::new(format!(
            "memory://m/{}",
            f.a1
        )))
        .await
        .unwrap();
    assert!(serde_json::to_string(&own).unwrap().contains(ALPHA));
    client.cancel().await.unwrap();
}

// ------------------------------------------------------------------------------- alice mcp

/// What `alice mcp`'s environment declares, as `Audience::from_env` reads it.
fn env_session(vars: &[(&str, &str)]) -> Audience {
    let vars: Vec<(String, String)> = vars
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    Audience::from_vars(alice_daemon::gate::Channel::Mcp, "", move |k| {
        vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone())
    })
}

async fn shim(
    home: &AliceHome,
    cwd: &str,
    vars: &[(&str, &str)],
) -> rmcp::service::RunningService<RoleClient, RootsClient> {
    let server = AliceMcp::new(Backend::Remote(Arc::new(
        RemoteBackend::new(home.clone(), Launcher::None, Some(cwd.to_string()))
            .with_audience(env_session(vars)),
    )));
    let (a, b) = tokio::io::duplex(1 << 16);
    tokio::spawn(async move { server.serve(a).await.unwrap().waiting().await });
    let client = RootsClient(url::Url::from_file_path(cwd).unwrap().to_string());
    ServiceExt::<RoleClient>::serve(client, b).await.unwrap()
}

/// `alice mcp` (stdio): the environment's labels and bounds reach the daemon with every call,
/// and `ALICE_SESSION` is the session the writes carry.
#[tokio::test(flavor = "multi_thread")]
async fn the_stdio_server_declares_its_environment_to_the_daemon() {
    let f = fx(&[]).await;
    let home = f.svc.home().clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let token = alice_daemon::discovery::load_or_create_token(&home).unwrap();
    write_info(
        &home,
        &DaemonInfo {
            pid: std::process::id(),
            port,
            instance: f.svc.instance().into(),
            version: "t".into(),
            started_at: "t".into(),
        },
    )
    .unwrap();
    let app = alice_daemon::http::router(f.svc.clone(), token, port, CancellationToken::new());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let vars = [
        ("ALICE_SESSION", "sess-env"),
        ("ALICE_AUDIENCE_SESSION", "older-name"),
        ("ALICE_TOPICS", "alula:bot:coder, alula:pane:179"),
        ("ALICE_READ_SCOPE", "project+global"),
        ("ALICE_SHARE", "deny"),
    ];
    let client = shim(&home, &f.alpha, &vars).await;
    let r = client
        .call_tool(call(
            "recall",
            serde_json::json!({"query": "zebrafish", "include_raw": true, "format": "json", "max_tokens": 30000}),
        ))
        .await
        .unwrap();
    let body = tool_text(&r);
    assert_ne!(r.is_error, Some(true), "{body}");
    assert!(found(&body, &OTHER).is_empty(), "{body}");
    assert!(body.contains(ALPHA) && body.contains(GLOBAL), "{body}");
    let r = client
        .call_tool(call(
            "get_memory",
            serde_json::json!({"ids": [f.b1, f.a1, f.g1]}),
        ))
        .await
        .unwrap();
    let body = tool_text(&r);
    assert!(found(&body, &OTHER).is_empty(), "{body}");
    assert!(body.contains(ALPHA) && body.contains(GLOBAL), "{body}");
    let r = client
        .call_tool(call(
            "query_facts",
            serde_json::json!({"entity": "zebrafish"}),
        ))
        .await
        .unwrap();
    let body = tool_text(&r);
    assert!(
        body.contains(ALPHA_FACT) && !body.contains(BETA_FACT),
        "{body}"
    );
    let r = client
        .call_tool(call(
            "remember",
            serde_json::json!({"content": "zebrafish note through the shim", "topics": ["mine"]}),
        ))
        .await
        .unwrap();
    assert!(tool_text(&r).contains("in alpha"), "{}", tool_text(&r));
    let c = rusqlite::Connection::open(home.db()).unwrap();
    let id: String = c
        .query_row(
            "SELECT id FROM memories WHERE body LIKE '%through the shim%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    drop(c);
    let m = f.svc.get(get(&[&id])).await.unwrap().memories[0]
        .memory
        .clone();
    assert_eq!(m.topics, ["alula-bot-coder", "alula-pane-179", "mine"]);
    assert_eq!(m.author.session.as_deref(), Some("sess-env"));
    // Shared, another project, a wide tool: refused by the daemon.
    for (tool, args, why) in [
        (
            "remember",
            serde_json::json!({"content": "zebrafish shared", "shared": true}),
            "shared team memory",
        ),
        (
            "remember",
            serde_json::json!({"content": "zebrafish elsewhere", "project": "beta"}),
            "names a project outside",
        ),
        (
            "update_memory",
            serde_json::json!({"id": f.b1, "action": "forget"}),
            "check the id",
        ),
    ] {
        let r = client.call_tool(call(tool, args)).await.unwrap();
        let body = tool_text(&r);
        assert_eq!(r.is_error, Some(true), "{tool}: {body}");
        assert!(body.contains(why), "{tool}: {body}");
        assert!(found(&body, &OTHER).is_empty(), "{body}");
    }
    client.cancel().await.unwrap();

    // A session whose environment says nothing is as before.
    let plain = shim(&home, &f.alpha, &[]).await;
    let r = plain
        .call_tool(call(
            "recall",
            serde_json::json!({"query": "zebrafish", "format": "json", "max_tokens": 30000}),
        ))
        .await
        .unwrap();
    assert!(tool_text(&r).contains(BETA), "{}", tool_text(&r));
    plain.cancel().await.unwrap();
}

/// With no daemon to apply them, `alice mcp` applies the labels and the bounds itself before a
/// write is queued: a queued write carries its labels, and a write the daemon would refuse (or
/// could only check with the store) is not queued.
#[tokio::test(flavor = "multi_thread")]
async fn a_queued_write_is_labelled_and_a_refused_one_is_not_queued() {
    alice_daemon::install_tls();
    let d = tempfile::tempdir().unwrap();
    let home = AliceHome::new(d.path().join("home"));
    home.ensure_dirs().unwrap();
    let work = d.path().join("alpha");
    std::fs::create_dir_all(&work).unwrap();
    let work = work.to_string_lossy().into_owned();
    let pending = || alice_daemon::spool::pending_count(&home.spool_dir());
    let spooled = || {
        let mut all = String::new();
        for e in walk(&home.spool_dir()) {
            all.push_str(&std::fs::read_to_string(e).unwrap_or_default());
        }
        all
    };

    // Labels only: queued, with the labels and the session.
    let client = shim(
        &home,
        &work,
        &[
            ("ALICE_SESSION", "sess-q"),
            ("ALICE_TOPICS", "alula:bot:coder"),
        ],
    )
    .await;
    let r = client
        .call_tool(call(
            "remember",
            serde_json::json!({"content": "zebrafish queued note", "topics": ["mine", "alula:bot:x"]}),
        ))
        .await
        .unwrap();
    assert!(tool_text(&r).contains("Queued"), "{}", tool_text(&r));
    assert_eq!(pending(), 1);
    let q = spooled();
    assert!(
        q.contains("\"alula-bot-coder\"") && q.contains("\"mine\""),
        "{q}"
    );
    assert!(
        !q.contains("alula:bot:x") && !q.contains("alula-bot-x"),
        "{q}"
    );
    assert!(q.contains("sess-q"), "{q}");
    client.cancel().await.unwrap();

    // Writes off, labels that do not apply, sharing off: refused, nothing queued.
    for (vars, args, why) in [
        (
            vec![("ALICE_WRITE", "none")],
            serde_json::json!({"content": "zebrafish not queued"}),
            "may not write to Alice",
        ),
        (
            vec![("ALICE_WRITE", "")],
            serde_json::json!({"content": "zebrafish not queued"}),
            "may not write to Alice",
        ),
        (
            vec![("ALICE_TOPICS", "not a name")],
            serde_json::json!({"content": "zebrafish not queued"}),
            "remember was refused",
        ),
        (
            vec![("ALICE_SHARE", "deny")],
            serde_json::json!({"content": "zebrafish not queued", "shared": true}),
            "shared team memory",
        ),
        (
            vec![("ALICE_WRITE", "private")],
            serde_json::json!({"content": "zebrafish not queued", "shared": true}),
            "shared team memory",
        ),
        // Bounded reads: what only the store can check is not queued.
        (
            vec![("ALICE_READ_SCOPE", "project")],
            serde_json::json!({"content": "zebrafish not queued", "project": "beta"}),
            "cannot be checked while the memory service is away",
        ),
        (
            vec![("ALICE_READ_SCOPE", "project")],
            serde_json::json!({"content": "zebrafish not queued", "supersedes": ["01ABC"]}),
            "cannot be checked while the memory service is away",
        ),
    ] {
        let client = shim(&home, &work, &vars).await;
        let r = client
            .call_tool(call("remember", args.clone()))
            .await
            .unwrap();
        let body = tool_text(&r);
        assert_eq!(r.is_error, Some(true), "{vars:?} {args}: {body}");
        assert!(body.contains(why), "{vars:?} {args}: {body}");
        assert_eq!(pending(), 1, "{vars:?} {args}: nothing more is queued");
        client.cancel().await.unwrap();
    }
    // A bounded session's plain write is queued (the daemon places it in the session's project).
    let client = shim(&home, &work, &[("ALICE_READ_SCOPE", "project")]).await;
    let r = client
        .call_tool(call(
            "remember",
            serde_json::json!({"content": "zebrafish bounded queued note"}),
        ))
        .await
        .unwrap();
    assert!(tool_text(&r).contains("Queued"), "{}", tool_text(&r));
    assert_eq!(pending(), 2);
    client.cancel().await.unwrap();
}

fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else {
            out.push(p);
        }
    }
    out
}

// ------------------------------------------------------------------------------- the code itself

/// Every responder (MCP tools, HTTP routes, `mempalace_*`) writes through the calls that apply
/// a session's labels and bounds (`remember_for`, `assert_fact_for`, `update_for`, or
/// `bound_update` right before `update`). A new write that goes around them fails here.
#[test]
fn responders_write_only_through_the_bounded_calls() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut found: Vec<String> = Vec::new();
    for file in ["src/mcp.rs", "src/http.rs", "src/compat.rs"] {
        let mut code = std::fs::read_to_string(root.join(file)).unwrap();
        if let Some(k) = code.find("#[cfg(test)]\nmod tests") {
            code.truncate(k);
        }
        let code: String = code
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join(" ");
        let flat = code
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .replace(" .", ".")
            .replace(". ", ".")
            .replace(" (", "(");
        for name in [
            "remember",
            "remember_or_spool",
            "remember_spooled",
            "assert_fact",
            "update",
            "ingest",
        ] {
            for recv in ["s", "svc", "st.svc", "self", "service", "self.svc"] {
                let pat = format!("{recv}.{name}(");
                let mut from = 0;
                while let Some(k) = flat[from..].find(&pat) {
                    let at = from + k;
                    from = at + pat.len();
                    let before = flat[..at].chars().last();
                    if before.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.') {
                        continue;
                    }
                    let fun = flat[..at]
                        .rmatch_indices("fn ")
                        .next()
                        .map(|(i, _)| {
                            flat[i + 3..]
                                .chars()
                                .take_while(|c| c.is_alphanumeric() || *c == '_')
                                .collect::<String>()
                        })
                        .unwrap_or_default();
                    found.push(format!("{file}: {fun}: {pat}"));
                }
            }
        }
    }
    found.sort();
    let allowed = [
        // `bound_update` is called on the request right before.
        "src/compat.rs: compat_delete_drawer: self.update(",
        "src/compat.rs: compat_update_drawer: self.update(",
        // `http::bounds_guard` refuses a bounded request this route; the route is the person's
        // own importers'.
        "src/http.rs: ingest: st.svc.ingest(",
    ];
    assert_eq!(
        found, allowed,
        "a write that goes around the session's bounds"
    );
    // And each of the two is preceded by the check.
    let compat = std::fs::read_to_string(root.join("src/compat.rs")).unwrap();
    assert_eq!(compat.matches("self.bound_update(&mut req,").count(), 2);
}
