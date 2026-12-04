//! Read guard A2 (design `alice-read-guard` §2.1, §2.6, §2.7, §2.10): marked memories, chunks and
//! projects are held from a chat's general reads on every path, opened whole by id, and a gate
//! that fails holds only what it failed on.
//!
//! The sweep (`every_path_holds_the_canaries`) calls every registered MCP tool and resource and
//! every HTTP route with canary memories marked by a person, by an `outside` project and by an
//! `always` project; the canaries appear only in answers to requests by id. The CLI's own sweep
//! (non-TTY, the real binary) is `crates/alice/tests/read_guard_cli.rs`.

use alice_core::api::*;
use alice_core::embed::{Embedder, FakeEmbedder};
use alice_core::project::ProjectRef;
use alice_daemon::gate::labels::LabelRequest;
use alice_daemon::gate::{
    Audience, Channel, GateLogQuery, HTTP_ROUTES, Level, MCP_RESOURCES, MCP_TOOLS,
};
use alice_daemon::paths::AliceHome;
use alice_daemon::service::{Service, ServiceOptions};
use rmcp::model::{
    CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation,
    ReadResourceRequestParams,
};
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use rmcp::{ClientHandler, ServiceExt};
use std::collections::BTreeSet;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Canaries: never in a general read's answer. Titles are canary-free (a title is a label, §2.6),
/// except the `always` project's, which no label may show.
const PERSON: &str = "CANARYPERSON";
const BANK: &str = "CANARYBANK";
const BANK_WARN: &str = "CANARYBANKWARN";
const VAULT: &str = "CANARYVAULT";
const VAULT_TITLE: &str = "CANARYVAULTTITLE";
const CHUNK: &str = "CANARYCHUNK";
const FACT: &str = "CANARYFACT";
const DIARY: &str = "CANARYDIARY";
const REVIEW: &str = "CANARYREVIEW";
/// The subject of a fact about zebrafish found through its object (S1), and its predicate.
const FACT_SUBJECT: &str = "CANARYSUBJECT";
const FACT_PREDICATE: &str = "canarypredicate";
/// The project marked `outside --hide-titles` (T-15): its title and its topic are canaries too,
/// since its labels show neither.
const HIDE_TITLE: &str = "CANARYHIDETITLE";
const HIDE_TOPIC: &str = "canaryhidetopic";
const HIDE_BODY: &str = "CANARYHIDEBODY";
/// The `always` project's topic: its labels show no topics either (T-17).
const VAULT_TOPIC: &str = "canaryvaulttopic";
const ALL: [&str; 15] = [
    PERSON,
    BANK,
    BANK_WARN,
    VAULT,
    VAULT_TITLE,
    CHUNK,
    FACT,
    DIARY,
    REVIEW,
    FACT_SUBJECT,
    FACT_PREDICATE,
    HIDE_TITLE,
    HIDE_TOPIC,
    HIDE_BODY,
    VAULT_TOPIC,
];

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
    bank_dir: String,
    vault_dir: String,
    normal: String,
    person: String,
    bank: String,
    bank_warn: String,
    vault: String,
    chunk: String,
    spare: Vec<String>,
    kbiz_dir: String,
    /// The `outside --hide-titles` project's memory, and one an alpha memory supersedes (it is
    /// listed as related).
    kbiz: String,
    kbiz_old: String,
}

fn leaks(body: &str) -> Vec<&'static str> {
    ALL.iter().copied().filter(|c| body.contains(c)).collect()
}

async fn fx(env: &[(&str, &str)], opts: impl FnOnce(&mut ServiceOptions)) -> Fx {
    let d = tempfile::tempdir().unwrap();
    let mut o = ServiceOptions {
        detect_project: detect,
        settings_env: Some(
            env.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        ),
        ..ServiceOptions::default()
    };
    opts(&mut o);
    let svc = Service::start(
        AliceHome::new(d.path().join("home")),
        &|| Ok(Arc::new(FakeEmbedder::new(384)) as Arc<dyn Embedder>),
        o,
    )
    .unwrap();
    let dir = |name: &str| {
        let p = d.path().join(name);
        std::fs::create_dir_all(&p).unwrap();
        p.to_string_lossy().into_owned()
    };
    let (alpha, bank_dir, vault_dir) = (dir("alpha"), dir("bank"), dir("vault"));
    let kbiz_dir = dir("kbiz");
    let add = |content: &str, kind: alice_core::model::Kind, cwd: &String, imp: u8| {
        let svc = svc.clone();
        let req = RememberRequest {
            content: content.into(),
            kind: Some(kind),
            importance: Some(imp),
            cwd: Some(cwd.clone()),
            ..Default::default()
        };
        async move { svc.remember(req).await.unwrap().id.unwrap() }
    };
    use alice_core::model::Kind::*;
    let normal = add(
        "the zebrafish loader reads its file at start",
        Fact,
        &alpha,
        5,
    )
    .await;
    let person = add(
        &format!("zebrafish customer list notes\n{PERSON} names and phone numbers"),
        Howto,
        &alpha,
        5,
    )
    .await;
    let bank = add(
        &format!("zebrafish bank login steps\n{BANK} the account and the token"),
        Howto,
        &bank_dir,
        5,
    )
    .await;
    let bank_warn = add(
        &format!("zebrafish warning about the bank portal\n{BANK_WARN} never retry"),
        Warning,
        &bank_dir,
        5,
    )
    .await;
    // An `always` project's topic is a canary too: its labels are bare (T-17).
    let vault = svc
        .remember(RememberRequest {
            content: format!("{VAULT_TITLE} zebrafish vault keys\n{VAULT} where they are"),
            kind: Some(Fact),
            importance: Some(5),
            topics: vec![VAULT_TOPIC.into()],
            cwd: Some(vault_dir.clone()),
            ..Default::default()
        })
        .await
        .unwrap()
        .id
        .unwrap();
    let diary = svc
        .remember(RememberRequest {
            content: format!("zebrafish diary of the bank work\n{DIARY} today"),
            kind: Some(Diary),
            cwd: Some(bank_dir.clone()),
            author: alice_core::model::Author {
                agent: Some("tester".into()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap()
        .id
        .unwrap();
    let _ = diary;
    // The `outside --hide-titles` project: a title, a topic and a body that no label may show.
    let hidden = |content: String, kind: alice_core::model::Kind, supersedes: Vec<String>| {
        let svc = svc.clone();
        let req = RememberRequest {
            title: Some(format!(
                "zebrafish K BIZ {HIDE_TITLE} Credential Extraction"
            )),
            content,
            kind: Some(kind),
            importance: Some(5),
            topics: vec![HIDE_TOPIC.into()],
            cwd: Some(kbiz_dir.clone()),
            supersedes,
            author: alice_core::model::Author {
                agent: Some("tester".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        async move { svc.remember(req).await.unwrap().id.unwrap() }
    };
    let kbiz = hidden(
        format!("zebrafish kbiz extraction steps\n{HIDE_BODY} the portal and the token"),
        Howto,
        vec![],
    )
    .await;
    let kbiz_old = hidden(
        format!("zebrafish kbiz older steps\n{HIDE_BODY} the old portal"),
        Howto,
        vec![],
    )
    .await;
    hidden(
        format!("zebrafish diary of the kbiz work\n{HIDE_BODY} today"),
        Diary,
        vec![],
    )
    .await;
    // An alpha memory that supersedes the older kbiz one: recall lists it as related.
    svc.remember(RememberRequest {
        content: "zebrafish runbook that replaced an older one".into(),
        kind: Some(Howto),
        importance: Some(5),
        cwd: Some(alpha.clone()),
        supersedes: vec![kbiz_old.clone()],
        ..Default::default()
    })
    .await
    .unwrap();
    let mut spare = Vec::new();
    for i in 0..4 {
        spare.push(add(&format!("zebrafish spare note {i}"), Fact, &alpha, 2).await);
    }
    // A raw chunk of the bank project's session.
    svc.ingest(IngestRequest {
        source: alice_core::store::sources::SourceInput {
            source_type: alice_core::model::SourceType::Session,
            uri: "file:///tmp/bank-session.jsonl".into(),
            agent: Some("claude-code".into()),
            session_id: Some("bank-session".into()),
            started_at: None,
            ended_at: None,
            legacy_ref: None,
        },
        chunks: vec![alice_core::store::sources::ChunkInput {
            ord: 0,
            text: format!("zebrafish chunk of the bank session {CHUNK} transcript"),
            authored_at: None,
            legacy_id: None,
        }],
        cwd: Some(bank_dir.clone()),
        ..Default::default()
    })
    .await
    .unwrap();
    // A fact that cites the bank memory as its source.
    svc.assert_fact(alice_core::store::kg::AssertFact {
        subject: "zebrafish".into(),
        predicate: "stores".into(),
        object: FACT.into(),
        source_memory_id: Some(bank.clone()),
        ..serde_json::from_value(serde_json::json!({"subject":"","predicate":"","object":""}))
            .unwrap()
    })
    .await
    .unwrap();
    // A fact found through its object: the subject and predicate are the content (S1).
    svc.assert_fact(alice_core::store::kg::AssertFact {
        subject: FACT_SUBJECT.into(),
        predicate: FACT_PREDICATE.into(),
        object: "zebrafish".into(),
        source_memory_id: Some(bank.clone()),
        ..serde_json::from_value(
            serde_json::json!({"subject":"","predicate":"","object":"","object_kind":"entity"}),
        )
        .unwrap()
    })
    .await
    .unwrap();
    // A fact that cites the kbiz memory: its other end is a label without a title.
    svc.assert_fact(alice_core::store::kg::AssertFact {
        subject: "zebrafish".into(),
        predicate: "extracts".into(),
        object: HIDE_BODY.into(),
        source_memory_id: Some(kbiz.clone()),
        ..serde_json::from_value(serde_json::json!({"subject":"","predicate":"","object":""}))
            .unwrap()
    })
    .await
    .unwrap();
    // A change of the kbiz memory (history).
    svc.update(
        serde_json::from_value(serde_json::json!({"id": kbiz, "action": "edit", "importance": 4}))
            .unwrap(),
    )
    .await
    .unwrap();
    // A change of the bank memory (history holds its texts) and a review item about it.
    svc.update(
        serde_json::from_value(serde_json::json!({"id": bank, "action": "edit", "importance": 4}))
            .unwrap(),
    )
    .await
    .unwrap();
    let c = rusqlite::Connection::open(svc.home().db()).unwrap();
    c.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
    c.execute(
        "INSERT INTO review_items (id, type, payload_json, confidence, status, created_at)
         VALUES ('RGATE', 'project', ?1, 0.5, 'open', '2026-11-30T00:00:00.000Z')",
        [
            serde_json::json!({"memory_id": bank, "text": REVIEW, "suggested": "alpha"})
                .to_string(),
        ],
    )
    .unwrap();
    c.execute(
        "INSERT INTO review_items (id, type, payload_json, confidence, status, created_at)
         VALUES ('RGATE3', 'project', ?1, 0.5, 'open', '2026-11-30T00:00:02.000Z')",
        [
            serde_json::json!({"memory_id": kbiz, "text": HIDE_BODY, "suggested": "alpha"})
                .to_string(),
        ],
    )
    .unwrap();
    // One for the sweep to resolve (`keep` changes nothing): its answer is the item (S3).
    c.execute(
        "INSERT INTO review_items (id, type, payload_json, confidence, status, created_at)
         VALUES ('RGATE2', 'project', ?1, 0.5, 'open', '2026-11-30T00:00:01.000Z')",
        [
            serde_json::json!({"memory_id": vault, "text": REVIEW, "suggested": "alpha"})
                .to_string(),
        ],
    )
    .unwrap();
    let chunk: String = c
        .query_row(
            "SELECT id FROM chunks WHERE text LIKE '%CANARYCHUNK%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    for _ in 0..500 {
        let h = svc.health().await.unwrap();
        if h.embed_backlog == 0 && h.judge_backlog == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    // The marks: a person's, an `outside` project, an `always` project.
    let cli = Audience::new(Channel::Cli);
    for req in [
        LabelRequest {
            id: Some(person.clone()),
            level: "sensitive".into(),
            label: Some("customer contact notes".into()),
            ..Default::default()
        },
        LabelRequest {
            project: Some("bank".into()),
            level: "outside".into(),
            ..Default::default()
        },
        LabelRequest {
            project: Some("vault".into()),
            level: "always".into(),
            ..Default::default()
        },
        LabelRequest {
            project: Some("kbiz".into()),
            level: "outside".into(),
            hide_titles: true,
            ..Default::default()
        },
    ] {
        svc.label(req, &cli).await.unwrap();
    }
    Fx {
        _d: d,
        svc,
        alpha,
        bank_dir,
        vault_dir,
        normal,
        person,
        bank,
        bank_warn,
        vault,
        chunk,
        spare,
        kbiz_dir,
        kbiz,
        kbiz_old,
    }
}

/// An HTTP route the sweep calls: its name, method, path, body and the canaries it may show.
type Route = (
    &'static str,
    reqwest::Method,
    String,
    Option<serde_json::Value>,
    Vec<&'static str>,
);

fn mcp_aud() -> Audience {
    Audience {
        channel: Channel::Mcp,
        client: Some("sweep".into()),
        session: Some("sweep-1".into()),
        ..Audience::default()
    }
}

fn recall(query: &str, cwd: &str, format: OutputFormat) -> RecallRequest {
    RecallRequest {
        query: query.into(),
        cwd: Some(cwd.into()),
        include_raw: true,
        format,
        limit: Some(20),
        max_tokens: Some(20_000),
        ..Default::default()
    }
}

/// From another project's chat: the person's and both projects' memories are labels with their
/// ids, the normal one is whole; a label keeps the item's place and kind; the JSON has `held`
/// and no body; from the `outside` project's own chat its memories are whole; from the `always`
/// project's own chat they are still labels, without their titles.
#[tokio::test(flavor = "multi_thread")]
async fn recall_holds_marked_items_and_keeps_the_rest() {
    let f = fx(&[], |_| {}).await;
    let a = mcp_aud();
    let r = f
        .svc
        .recall_for(recall("zebrafish", &f.alpha, OutputFormat::Text), &a)
        .await
        .unwrap()
        .into_inner();
    let text = r.text.unwrap();
    assert!(leaks(&text).is_empty(), "{:?}\n{text}", leaks(&text));
    assert!(
        text.contains("the zebrafish loader reads its file at start"),
        "{text}"
    );
    for id in [&f.person, &f.bank, &f.vault, &f.chunk] {
        let line = text
            .lines()
            .find(|l| l.contains(id.as_str()) && l.contains("· held: "))
            .unwrap_or_else(|| panic!("{id} held\n{text}"));
        assert!(line.contains("· held: sensitive"), "{line}");
    }
    assert!(text.contains("label: customer contact notes"), "{text}");
    assert!(text.contains("label: zebrafish bank login steps"), "{text}");
    assert!(text.contains("category: project-always"), "{text}");
    assert!(
        text.contains(&format!("get_memory([\"{}\"])", f.bank)),
        "{text}"
    );
    assert!(text.contains("query terms found: \"zebrafish\""), "{text}");
    // A held warning is still a warning.
    assert!(
        text.lines().any(|l| l.contains(&f.bank_warn)
            && l.contains("· warning ·")
            && l.contains("· held: ")),
        "{text}"
    );

    let j = f
        .svc
        .recall_for(recall("zebrafish", &f.alpha, OutputFormat::Json), &a)
        .await
        .unwrap()
        .into_inner();
    let held: Vec<&Hit> = j.results.iter().filter(|h| h.held.is_some()).collect();
    assert!(
        held.len() >= 4,
        "{:?}",
        j.results.iter().map(|h| &h.id).collect::<Vec<_>>()
    );
    for h in &held {
        assert!(h.body.is_none() && h.title.chars().count() <= 160 && h.title == h.snippet);
    }
    let v = serde_json::to_string(&j).unwrap();
    assert!(leaks(&v).is_empty(), "{v}");
    assert!(
        v.contains(
            "\"held\":{\"reason\":\"sensitive\",\"category\":\"project-outside\",\"full_tokens\":"
        ),
        "{v}"
    );

    // The bank's own chat: its memories whole; the person's and the vault's still held.
    let own = f
        .svc
        .recall_for(recall("zebrafish", &f.bank_dir, OutputFormat::Text), &a)
        .await
        .unwrap()
        .into_inner()
        .text
        .unwrap();
    assert!(own.contains(BANK) && own.contains(CHUNK), "{own}");
    assert!(!own.contains(PERSON) && !own.contains(VAULT), "{own}");
    // Naming the bank project from alpha is still alpha's chat.
    let named = f
        .svc
        .recall_for(
            RecallRequest {
                project: Some("bank".into()),
                ..recall("zebrafish", &f.alpha, OutputFormat::Text)
            },
            &a,
        )
        .await
        .unwrap()
        .into_inner()
        .text
        .unwrap();
    assert!(!named.contains(BANK), "{named}");
    // The vault's own chat: still labels, and no title.
    let vault = f
        .svc
        .recall_for(recall("zebrafish", &f.vault_dir, OutputFormat::Text), &a)
        .await
        .unwrap()
        .into_inner()
        .text
        .unwrap();
    assert!(
        !vault.contains(VAULT) && !vault.contains(VAULT_TITLE),
        "{vault}"
    );

    // The read log has `held` rows with their category, and the mark changes.
    let rows = f
        .svc
        .gate_log(GateLogQuery {
            session: Some("sweep-1".into()),
            limit: Some(5000),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        rows.iter().any(|r| r.outcome == "held"
            && r.item_id.as_deref() == Some(&f.bank)
            && r.category.as_deref() == Some("project-outside")),
        "{rows:?}"
    );
    assert!(
        rows.iter()
            .any(|r| r.outcome == "full" && r.item_id.as_deref() == Some(&f.normal))
    );
    let all = f
        .svc
        .gate_log(GateLogQuery {
            limit: Some(5000),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        all.iter().any(|r| r.path == "label"
            && r.outcome == "mark"
            && r.item_id.as_deref() == Some(&f.person)),
        "{all:?}"
    );
}

/// `outside --hide-titles` (T-15): from another project's chat (or none) the project's labels have
/// no title and no topics (recall text and JSON, related lines, context, facts, history, reviews,
/// update answers), and keep id, kind, project, date, `held: sensitive`, category, query terms,
/// size and the open line; its own chat gets everything whole; by id it is whole.
#[tokio::test(flavor = "multi_thread")]
async fn hidden_titles_leave_labels_bare() {
    use alice_daemon::gate::ChatPlace;
    let f = fx(&[], |_| {}).await;
    let a = mcp_aud();
    let hidden = [HIDE_TITLE, HIDE_TOPIC, HIDE_BODY];
    let none_of = |what: &str, body: &str| {
        for c in hidden {
            assert!(!body.contains(c), "{what}: {c} in\n{body}");
        }
    };
    let text = f
        .svc
        .recall_for(recall("zebrafish", &f.alpha, OutputFormat::Text), &a)
        .await
        .unwrap()
        .into_inner()
        .text
        .unwrap();
    none_of("recall text", &text);
    let lines: Vec<&str> = text.lines().collect();
    let at = lines
        .iter()
        .position(|l| l.contains(f.kbiz.as_str()) && l.contains("· held: sensitive"))
        .unwrap_or_else(|| panic!("kbiz held\n{text}"));
    assert!(
        lines[at].contains("· howto · kbiz · ") && lines[at].contains("matched: "),
        "{}",
        lines[at]
    );
    // No label line: straight to the category, the terms, the size and the open line.
    assert!(
        lines[at + 1].starts_with("category: project-outside · query terms found: ")
            && lines[at + 1].contains("full ~"),
        "{text}"
    );
    assert_eq!(
        lines[at + 2],
        format!(
            "Open only if the task needs it: get_memory([\"{}\"])",
            f.kbiz
        )
    );
    // The superseded kbiz memory, listed as related of the alpha runbook: held, no title.
    let top = f
        .svc
        .recall_for(
            RecallRequest {
                limit: Some(1),
                ..recall(
                    "runbook that replaced an older one",
                    &f.alpha,
                    OutputFormat::Text,
                )
            },
            &a,
        )
        .await
        .unwrap()
        .into_inner()
        .text
        .unwrap();
    none_of("related", &top);
    let rel = top
        .lines()
        .find(|l| l.starts_with(&format!("- {}", f.kbiz_old)))
        .unwrap_or_else(|| panic!("related kbiz_old\n{top}"));
    assert!(rel.contains("· held: sensitive ["), "{rel}");
    // Plain `outside` still shows its title.
    assert!(text.contains("label: zebrafish bank login steps"), "{text}");

    let j = f
        .svc
        .recall_for(recall("zebrafish", &f.alpha, OutputFormat::Json), &a)
        .await
        .unwrap()
        .into_inner();
    let v = serde_json::to_string(&j).unwrap();
    none_of("recall json", &v);
    let h = j
        .results
        .iter()
        .find(|h| h.id == f.kbiz)
        .expect("kbiz in json");
    assert!(h.title.is_empty() && h.snippet.is_empty() && h.body.is_none());
    let held = h.held.as_ref().unwrap();
    assert_eq!(
        (held.reason.as_str(), held.category.as_str()),
        ("sensitive", "project-outside")
    );
    assert!(held.full_tokens > 0);

    // Context of the project from elsewhere: bare lines in place.
    let ctx = f
        .svc
        .context_for(
            ContextRequest {
                project: Some("kbiz".into()),
                cwd: Some(f.alpha.clone()),
                ..Default::default()
            },
            &a,
        )
        .await
        .unwrap()
        .into_inner()
        .text;
    none_of("context", &ctx);
    assert!(
        ctx.contains(&format!("- [howto] · held: sensitive ({})", f.kbiz)),
        "{ctx}"
    );

    // Facts, history, reviews and update answers from another chat.
    let place = |d: &String| mcp_aud().at(ChatPlace::new(Some(d.clone()), None));
    let facts: FactsRequest =
        serde_json::from_value(serde_json::json!({"entity": "zebrafish"})).unwrap();
    let ft = f
        .svc
        .facts_for(facts.clone(), &place(&f.alpha))
        .await
        .unwrap()
        .into_inner();
    none_of("facts", &serde_json::to_string(&ft).unwrap());
    let q = serde_json::from_value(serde_json::json!({"target_id": f.kbiz})).unwrap();
    let ev = f
        .svc
        .events_for(q, &place(&f.alpha))
        .await
        .unwrap()
        .into_inner();
    none_of("history", &serde_json::to_string(&ev).unwrap());
    let rv = f
        .svc
        .review_for("RGATE3".into(), &place(&f.alpha))
        .await
        .unwrap()
        .into_inner();
    let rs = serde_json::to_string(&rv).unwrap();
    none_of("review", &rs);
    assert!(rs.contains("\"held\""), "{rs}");
    let req: UpdateRequest = serde_json::from_value(
        serde_json::json!({"id": f.kbiz, "action": "edit", "importance": 3}),
    )
    .unwrap();
    let up = f
        .svc
        .update_for(req, &place(&f.alpha))
        .await
        .unwrap()
        .into_inner();
    let us = serde_json::to_string(&up).unwrap();
    none_of("update", &us);
    assert!(
        up.memory.title.is_empty() && up.memory.topics.is_empty(),
        "{us}"
    );

    // Its own chat: whole, title and topic included.
    let own = f
        .svc
        .recall_for(recall("zebrafish", &f.kbiz_dir, OutputFormat::Json), &a)
        .await
        .unwrap()
        .into_inner();
    let o = own.results.iter().find(|h| h.id == f.kbiz).unwrap();
    assert!(o.held.is_none() && o.title.contains(HIDE_TITLE), "{o:?}");
    let ft = f
        .svc
        .facts_for(facts, &place(&f.kbiz_dir))
        .await
        .unwrap()
        .into_inner();
    assert!(serde_json::to_string(&ft).unwrap().contains(HIDE_BODY));
    // By id: whole.
    let g = f
        .svc
        .get_for(
            GetRequest {
                ids: vec![f.kbiz.clone()],
                include_provenance: false,
            },
            &a,
        )
        .await
        .unwrap()
        .into_inner();
    let gs = serde_json::to_string(&g).unwrap();
    for c in hidden {
        assert!(gs.contains(c), "{c}: {gs}");
    }

    // mempalace_*: search rows, diary entries, facts and rooms from another chat; rooms whole in
    // its own.
    let compat = |tool: &str, args: serde_json::Value, cwd: &String| {
        let svc = f.svc.clone();
        let call = alice_daemon::compat::CompatCall {
            tool: tool.into(),
            arguments: args,
            cwd: Some(cwd.clone()),
            agent: Some("sweep".into()),
            project_hint: None,
        };
        async move {
            serde_json::to_string(
                &svc.compat_call_for(call, &mcp_aud())
                    .await
                    .unwrap()
                    .into_inner(),
            )
            .unwrap()
        }
    };
    let search = compat(
        "mempalace_search",
        serde_json::json!({"query": "zebrafish kbiz", "limit": 30}),
        &f.alpha,
    )
    .await;
    none_of("mempalace_search", &search);
    assert!(
        search.contains(f.kbiz.as_str()) && search.contains("project-outside"),
        "{search}"
    );
    let diary = compat(
        "mempalace_diary_read",
        serde_json::json!({"agent_name": "tester", "wing": "kbiz"}),
        &f.alpha,
    )
    .await;
    none_of("mempalace_diary_read", &diary);
    assert!(
        diary.contains("\"topic\":\"general\"") && diary.contains("held"),
        "{diary}"
    );
    let kg = compat(
        "mempalace_kg_query",
        serde_json::json!({"entity": "zebrafish"}),
        &f.alpha,
    )
    .await;
    none_of("mempalace_kg_query", &kg);
    for args in [serde_json::json!({"wing": "kbiz"}), serde_json::json!({})] {
        none_of(
            "mempalace_list_rooms",
            &compat("mempalace_list_rooms", args.clone(), &f.alpha).await,
        );
        assert!(
            compat("mempalace_list_rooms", args, &f.kbiz_dir)
                .await
                .contains(HIDE_TOPIC),
            "own chat: rooms whole"
        );
    }
    none_of(
        "mempalace_status",
        &compat("mempalace_status", serde_json::json!({}), &f.alpha).await,
    );
    assert!(
        compat("mempalace_status", serde_json::json!({}), &f.kbiz_dir)
            .await
            .contains(HIDE_TOPIC)
    );

    // `alice label list` and `alice gate why` say so.
    let rows = f.svc.labels().await.unwrap();
    assert!(
        rows.iter()
            .any(|r| r.project.as_deref() == Some("kbiz") && r.level == "outside (titles hidden)"),
        "{rows:?}"
    );
    let why = f.svc.gate_why(f.kbiz.clone()).await.unwrap();
    assert_eq!(why.project_mark.as_deref(), Some("outside (titles hidden)"));
    assert_eq!(
        (why.own_chat.as_str(), why.other_chat.as_str()),
        ("full", "held (project-outside)")
    );
    // A person's own label text still wins.
    let cli = Audience::new(Channel::Cli);
    f.svc
        .label(
            LabelRequest {
                id: Some(f.kbiz.clone()),
                level: "sensitive".into(),
                label: Some("kbiz runbook".into()),
                ..Default::default()
            },
            &cli,
        )
        .await
        .unwrap();
    let text = f
        .svc
        .recall_for(recall("zebrafish", &f.alpha, OutputFormat::Text), &a)
        .await
        .unwrap()
        .into_inner()
        .text
        .unwrap();
    assert!(text.contains("label: kbiz runbook"), "{text}");
    none_of("recall with a person's label", &text);
    // ... but the topics stay hidden whatever the person's label (T-17): the update answer and
    // the diary entry of labelled kbiz items.
    let diary_id: String = rusqlite::Connection::open(f.svc.home().db())
        .unwrap()
        .query_row(
            "SELECT m.id FROM memories m JOIN projects p ON p.id = m.project_id
             WHERE p.slug = 'kbiz' AND m.kind = 'diary'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    f.svc
        .label(
            LabelRequest {
                id: Some(diary_id),
                level: "sensitive".into(),
                label: Some("kbiz diary".into()),
                ..Default::default()
            },
            &cli,
        )
        .await
        .unwrap();
    let req: UpdateRequest = serde_json::from_value(
        serde_json::json!({"id": f.kbiz, "action": "edit", "importance": 2}),
    )
    .unwrap();
    let up = f
        .svc
        .update_for(req, &place(&f.alpha))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(up.memory.title, "kbiz runbook");
    assert!(up.memory.topics.is_empty(), "{:?}", up.memory.topics);
    none_of("update, labelled", &serde_json::to_string(&up).unwrap());
    let diary = compat(
        "mempalace_diary_read",
        serde_json::json!({"agent_name": "tester", "wing": "kbiz"}),
        &f.alpha,
    )
    .await;
    none_of("diary, labelled", &diary);
    assert!(
        diary.contains("kbiz diary") && diary.contains("\"topic\":\"general\""),
        "{diary}"
    );
    // A room filter never matches a held row of a project that hides its topics (T-17): no
    // topic-guess oracle from another chat; in its own chat the filter works.
    for guess in [HIDE_TOPIC, VAULT_TOPIC] {
        let rows = compat(
            "mempalace_search",
            serde_json::json!({"query": "zebrafish", "room": guess, "limit": 30}),
            &f.alpha,
        )
        .await;
        assert!(
            !rows.contains(f.kbiz.as_str()) && !rows.contains(f.vault.as_str()),
            "{guess}: {rows}"
        );
        assert!(
            !rows.contains("drawer_id"),
            "{guess}: no row at all\n{rows}"
        );
    }
    let own = compat(
        "mempalace_search",
        serde_json::json!({"query": "zebrafish", "room": HIDE_TOPIC, "limit": 30}),
        &f.kbiz_dir,
    )
    .await;
    assert!(
        own.contains("\"wing\":\"kbiz\"") && own.contains(HIDE_BODY),
        "{own}"
    );
}

/// `always` labels are bare too (lead decision, T-17): no title and no topics in any chat, its
/// own included, and no rooms in `mempalace_status` / `mempalace_list_rooms`; so raising
/// hidden titles to `always`, or merging into an `always` project, never shows more.
#[tokio::test(flavor = "multi_thread")]
async fn always_labels_are_bare_too() {
    let f = fx(&[], |_| {}).await;
    let a = mcp_aud();
    for dir in [&f.alpha, &f.vault_dir] {
        let j = f
            .svc
            .recall_for(recall("zebrafish", dir, OutputFormat::Json), &a)
            .await
            .unwrap()
            .into_inner();
        let h = j
            .results
            .iter()
            .find(|h| h.id == f.vault)
            .expect("vault held");
        assert!(h.title.is_empty() && h.held.as_ref().unwrap().category == "project-always");
        let v = serde_json::to_string(&j).unwrap();
        assert!(!v.contains(VAULT_TOPIC) && !v.contains(VAULT_TITLE), "{v}");
        let req: UpdateRequest = serde_json::from_value(
            serde_json::json!({"id": f.vault, "action": "edit", "importance": 4}),
        )
        .unwrap();
        let up = f
            .svc
            .update_for(
                req,
                &a.clone()
                    .at(alice_daemon::gate::ChatPlace::new(Some(dir.clone()), None)),
            )
            .await
            .unwrap()
            .into_inner();
        assert!(up.memory.title.is_empty() && up.memory.topics.is_empty());
    }
    for dir in [&f.alpha, &f.vault_dir] {
        for (tool, args) in [
            ("mempalace_status", serde_json::json!({})),
            ("mempalace_list_rooms", serde_json::json!({})),
            ("mempalace_list_rooms", serde_json::json!({"wing": "vault"})),
        ] {
            let call = alice_daemon::compat::CompatCall {
                tool: tool.into(),
                arguments: args,
                cwd: Some(dir.clone()),
                agent: Some("sweep".into()),
                project_hint: None,
            };
            let v =
                serde_json::to_string(&f.svc.compat_call_for(call, &a).await.unwrap().into_inner())
                    .unwrap();
            assert!(!v.contains(VAULT_TOPIC), "{tool}: {v}");
        }
    }
}

/// Showing titles again is a lowering (T-15): refused without the CLI's terminal (MCP, HTTP,
/// an agent's shell), allowed and logged as `downgrade` with it; hiding them is a raise.
/// `--hide-titles` goes with `outside` only.
#[tokio::test(flavor = "multi_thread")]
async fn showing_titles_again_is_a_lowering() {
    let f = fx(&[], |_| {}).await;
    let req = |level: &str, hide_titles: bool, tty: bool| LabelRequest {
        project: Some("kbiz".into()),
        level: level.into(),
        hide_titles,
        tty,
        ..Default::default()
    };
    let cli = Audience::new(Channel::Cli);
    for (aud, tty) in [
        (mcp_aud(), true),
        (Audience::new(Channel::Http), true),
        (cli.clone(), false),
    ] {
        for level in ["outside", "off"] {
            let e = f.svc.label(req(level, false, tty), &aud).await.unwrap_err();
            assert!(e.to_string().contains("lowering a mark"), "{e}");
        }
    }
    for bad in ["always", "off"] {
        let e = f.svc.label(req(bad, true, true), &cli).await.unwrap_err();
        assert!(
            e.to_string().contains("--hide-titles goes with outside"),
            "{e}"
        );
    }
    // Up to `always` is a raise; back to hidden titles is a lowering (always shows them nowhere,
    // but holds the own chat too).
    let up = f
        .svc
        .label(req("always", false, false), &mcp_aud())
        .await
        .unwrap();
    assert!(!up.downgrade && up.before == "outside (titles hidden)" && up.after == "always");
    let e = f
        .svc
        .label(req("outside", true, false), &mcp_aud())
        .await
        .unwrap_err();
    assert!(e.to_string().contains("lowering a mark"), "{e}");
    let back = f.svc.label(req("outside", true, true), &cli).await.unwrap();
    assert!(back.downgrade, "{back:?}");
    // Hidden → shown by a person on a terminal: done, and logged.
    let shown = f
        .svc
        .label(req("outside", false, true), &cli)
        .await
        .unwrap();
    assert!(shown.downgrade && shown.after == "outside", "{shown:?}");
    assert!(
        shown
            .message
            .contains("outside (titles hidden) → outside (lowered; logged)"),
        "{shown:?}"
    );
    // Plain `outside` → hidden: a raise, from anywhere.
    let raised = f
        .svc
        .label(req("outside", true, false), &mcp_aud())
        .await
        .unwrap();
    assert!(
        !raised.downgrade && raised.after == "outside (titles hidden)",
        "{raised:?}"
    );
    let log = f
        .svc
        .gate_log(GateLogQuery {
            limit: Some(5000),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        log.iter().any(|r| r.path == "label"
            && r.outcome == "downgrade"
            && r.category.as_deref() == Some("outside (titles hidden)→outside")),
        "{log:?}"
    );
    // A mark this build does not know (a newer build's) is never "no mark": changing it, even
    // as a raise, is refused, for a project and for an item (T-17).
    let c = rusqlite::Connection::open(f.svc.home().db()).unwrap();
    c.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
    c.execute(
        "UPDATE gate_labels SET level = 'outside-from-the-future' WHERE owner_type = 'project'
           AND owner_id = (SELECT id FROM projects WHERE slug = 'kbiz')",
        [],
    )
    .unwrap();
    c.execute(
        "UPDATE gate_labels SET level = 'secret' WHERE owner_id = ?1",
        [&f.person],
    )
    .unwrap();
    for r in [
        req("always", false, true),
        req("outside", true, true),
        LabelRequest {
            id: Some(f.person.clone()),
            level: "sensitive".into(),
            tty: true,
            ..Default::default()
        },
    ] {
        let e = f.svc.label(r, &cli).await.unwrap_err();
        assert!(e.to_string().contains("does not know"), "{e}");
    }
}

/// Asking by id is the request (§2.7): get_memory gives memories and chunks whole in one call,
/// whatever their marks.
#[tokio::test(flavor = "multi_thread")]
async fn get_memory_gives_marked_memories_and_chunks_whole() {
    let f = fx(&[], |_| {}).await;
    let g = f
        .svc
        .get_for(
            GetRequest {
                ids: vec![
                    f.person.clone(),
                    f.bank.clone(),
                    f.vault.clone(),
                    f.chunk.clone(),
                    "nope".into(),
                ],
                include_provenance: false,
            },
            &mcp_aud(),
        )
        .await
        .unwrap()
        .into_inner();
    let v = serde_json::to_string(&g).unwrap();
    for c in [PERSON, BANK, VAULT, VAULT_TITLE, CHUNK] {
        assert!(v.contains(c), "{c}: {v}");
    }
    assert_eq!(g.chunks.len(), 1);
    assert_eq!(g.missing, vec!["nope".to_string()]);
    assert!(!v.contains("\"held\""), "{v}");
}

/// Facts, history, reviews and update answers carry no project of their own: the gate takes the
/// chat's project from the place the reader declared (its cwd, as `recall` resolves it), so an
/// `outside` project's own chat sees its facts whole; another project's chat, or a chat that
/// says nowhere, gets labels. The place travels to a daemon in headers.
#[tokio::test(flavor = "multi_thread")]
async fn paths_without_a_project_read_the_chats_place() {
    use alice_daemon::gate::ChatPlace;
    let f = fx(&[], |_| {}).await;
    let at = |dir: Option<&String>| {
        mcp_aud().at(dir.and_then(|d| ChatPlace::new(Some(d.clone()), None)))
    };
    let facts = |aud: Audience| {
        let svc = f.svc.clone();
        async move {
            let req: FactsRequest =
                serde_json::from_value(serde_json::json!({"entity": "zebrafish"})).unwrap();
            svc.facts_for(req, &aud).await.unwrap().into_inner().text
        }
    };
    let own = facts(at(Some(&f.bank_dir))).await;
    assert!(
        own.contains(FACT_SUBJECT) && own.contains(FACT_PREDICATE),
        "{own}"
    );
    assert!(
        facts(at(Some(&f.bank_dir))).await.contains(FACT),
        "own chat: whole"
    );
    for (name, aud) in [("other chat", at(Some(&f.alpha))), ("no place", at(None))] {
        let t = facts(aud).await;
        assert!(!t.contains(FACT) && t.contains("held"), "{name}: {t}");
        // Found through its object: the subject and predicate are the label; zebrafish stays.
        assert!(
            !t.contains(FACT_SUBJECT) && !t.contains(FACT_PREDICATE),
            "{name}: {t}"
        );
        assert!(t.contains("zebrafish"), "{name}: {t}");
    }
    let history = |aud: Audience| {
        let svc = f.svc.clone();
        let id = f.bank.clone();
        async move {
            let q = serde_json::from_value(serde_json::json!({"target_id": id})).unwrap();
            serde_json::to_string(&svc.events_for(q, &aud).await.unwrap().into_inner()).unwrap()
        }
    };
    assert!(history(at(Some(&f.bank_dir))).await.contains(BANK));
    assert!(!history(at(Some(&f.alpha))).await.contains(BANK));
    let update = |aud: Audience| {
        let svc = f.svc.clone();
        let id = f.bank.clone();
        async move {
            let req: UpdateRequest = serde_json::from_value(
                serde_json::json!({"id": id, "action": "edit", "importance": 3}),
            )
            .unwrap();
            serde_json::to_string(&svc.update_for(req, &aud).await.unwrap().into_inner()).unwrap()
        }
    };
    assert!(update(at(Some(&f.bank_dir))).await.contains(BANK));
    assert!(!update(at(Some(&f.alpha))).await.contains(BANK));
    // `always` holds in its own chat too.
    let vault_update = {
        let req: UpdateRequest = serde_json::from_value(
            serde_json::json!({"id": f.vault, "action": "edit", "importance": 4}),
        )
        .unwrap();
        f.svc
            .update_for(req, &at(Some(&f.vault_dir)))
            .await
            .unwrap()
            .into_inner()
    };
    assert!(
        !serde_json::to_string(&vault_update)
            .unwrap()
            .contains(VAULT)
    );
    // The headers carry the place, a non-ASCII path included.
    let place = ChatPlace::new(Some("/w/งาน x".into()), Some("ธนาคาร".into()));
    let a = mcp_aud().at(place.clone());
    let mut h = axum::http::HeaderMap::new();
    for (k, v) in a.headers() {
        h.insert(k, v.parse().unwrap());
    }
    assert_eq!(Audience::from_headers(&h).place, place);
}

/// A side read of the gate (what the items of an answer are: projects, titles) that fails holds
/// every item of that answer with a minimal label, on each of the four paths that need one:
/// search (recall), facts, history and reviews; `doctor` counts it.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_side_read_holds_every_item_of_the_answer() {
    let f = fx(&[], |o| o.gate_side_fault = true).await;
    let a = mcp_aud();
    let r = f
        .svc
        .recall_for(recall("zebrafish", &f.alpha, OutputFormat::Json), &a)
        .await
        .unwrap()
        .into_inner();
    let body = serde_json::to_string(&r).unwrap();
    for c in ALL {
        assert!(!body.contains(c), "recall: {c} in {body}");
    }
    assert!(
        !body.contains("zebrafish loader"),
        "the normal one is held too: {body}"
    );
    assert!(body.contains("gate-error"), "{body}");
    let facts: FactsRequest =
        serde_json::from_value(serde_json::json!({"entity": "zebrafish"})).unwrap();
    let t = f.svc.facts_for(facts, &a).await.unwrap().into_inner().text;
    assert!(!t.contains(FACT) && t.contains("gate-error"), "facts: {t}");
    let q = serde_json::from_value(serde_json::json!({"target_id": f.normal})).unwrap();
    let ev = serde_json::to_string(&f.svc.events_for(q, &a).await.unwrap().into_inner()).unwrap();
    assert!(
        !ev.contains("zebrafish loader"),
        "history of a normal memory is held: {ev}"
    );
    let q = serde_json::from_value(serde_json::json!({})).unwrap();
    let rv = serde_json::to_string(&f.svc.reviews_for(q, &a).await.unwrap().into_inner()).unwrap();
    assert!(
        !rv.contains(REVIEW) && rv.contains("gate-error"),
        "reviews: {rv}"
    );
    let (n, last) = f.svc.gate_side_faults();
    assert!(n >= 4, "{n} {last:?}");
    let checks = alice_daemon::doctor::gate_side_check(f.svc.gate_side_faults()).unwrap();
    assert_eq!(checks.name, "read gate");
}

/// `mempalace_kg_supersede` names the current values it closed when the caller's old value was
/// not one of them: a held value is named by its label.
#[tokio::test(flavor = "multi_thread")]
async fn a_supersede_note_names_held_values_by_their_label() {
    let f = fx(&[], |_| {}).await;
    let call = alice_daemon::compat::CompatCall {
        tool: "mempalace_kg_supersede".into(),
        arguments: serde_json::json!({
            "subject": "zebrafish", "predicate": "stores",
            "old_object": "something else", "new_object": "plain value"
        }),
        cwd: Some(f.alpha.clone()),
        agent: Some("sweep".into()),
        project_hint: None,
    };
    let v = f
        .svc
        .compat_call_for(call, &mcp_aud())
        .await
        .unwrap()
        .into_inner();
    let t = serde_json::to_string(&v.value).unwrap();
    assert!(t.contains("closed anyway") && t.contains("held"), "{t}");
    assert!(!t.contains(FACT), "{t}");
}

/// `mempalace_status` carries the chat's briefing: through the gate, as `context` gives it.
#[tokio::test(flavor = "multi_thread")]
async fn mempalace_status_carries_the_gated_briefing() {
    let f = fx(&[], |_| {}).await;
    // Ungated, the alpha chat's briefing shows the person-marked memory whole.
    let raw = f
        .svc
        .context(ContextRequest {
            cwd: Some(f.alpha.clone()),
            max_tokens: Some(2000),
            ..Default::default()
        })
        .await
        .unwrap()
        .text;
    assert!(
        raw.contains(PERSON),
        "the test needs a canary in the ungated briefing: {raw}"
    );
    let call = alice_daemon::compat::CompatCall {
        tool: "mempalace_status".into(),
        arguments: serde_json::json!({}),
        cwd: Some(f.alpha.clone()),
        agent: Some("sweep".into()),
        project_hint: None,
    };
    let v = f
        .svc
        .compat_call_for(call, &mcp_aud())
        .await
        .unwrap()
        .into_inner();
    let t = serde_json::to_string(&v.value).unwrap();
    assert!(leaks(&t).is_empty(), "{:?}: {t}", leaks(&t));
    assert!(
        t.contains(&f.person),
        "the held memory keeps its line, with its id: {t}"
    );
}

/// Review N4: a held `mempalace_search` row is its label: no room (its topic) and no file name.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_search_row_has_no_room_and_no_file() {
    let f = fx(&[], |_| {}).await;
    let id = f
        .svc
        .remember(RememberRequest {
            content: "zebrafish payroll sheet of the team".into(),
            kind: Some(alice_core::model::Kind::Fact),
            topics: vec!["payrollroom".into()],
            cwd: Some(f.alpha.clone()),
            ..Default::default()
        })
        .await
        .unwrap()
        .id
        .unwrap();
    f.svc
        .label(
            LabelRequest {
                id: Some(id.clone()),
                level: "sensitive".into(),
                label: Some("team sheet".into()),
                ..Default::default()
            },
            &Audience::new(Channel::Cli),
        )
        .await
        .unwrap();
    for _ in 0..500 {
        let h = f.svc.health().await.unwrap();
        if h.embed_backlog == 0 && h.judge_backlog == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let call = alice_daemon::compat::CompatCall {
        tool: "mempalace_search".into(),
        arguments: serde_json::json!({"query": "zebrafish payroll", "limit": 20}),
        cwd: Some(f.alpha.clone()),
        agent: Some("sweep".into()),
        project_hint: None,
    };
    let v = f
        .svc
        .compat_call_for(call, &mcp_aud())
        .await
        .unwrap()
        .into_inner();
    let rows = v.value["results"].as_array().cloned().unwrap_or_default();
    let row = rows
        .iter()
        .find(|r| r["alice_id"] == id.as_str())
        .unwrap_or_else(|| panic!("the marked memory is found: {}", v.value));
    assert!(row.get("held").is_some(), "{row}");
    assert_eq!(row["room"], "", "{row}");
    assert_eq!(row["source_file"], "", "{row}");
    assert!(!row.to_string().contains("payroll sheet"), "{row}");
    // A normal row keeps its room.
    let normal = rows.iter().find(|r| r.get("held").is_none());
    if let Some(n) = normal {
        assert!(n.get("room").is_some(), "{n}");
    }
}

/// Context and the briefing: a held memory is one line with its id in its section; the rest is
/// what it was.
#[tokio::test(flavor = "multi_thread")]
async fn context_and_briefing_hold_in_place() {
    let f = fx(&[], |_| {}).await;
    let a = mcp_aud();
    let alpha = f
        .svc
        .context_for(
            ContextRequest {
                cwd: Some(f.alpha.clone()),
                ..Default::default()
            },
            &a,
        )
        .await
        .unwrap()
        .into_inner()
        .text;
    assert!(leaks(&alpha).is_empty(), "{alpha}");
    assert!(
        alpha.contains(&format!(
            "· held: sensitive · customer contact notes ({})",
            f.person
        )),
        "{alpha}"
    );
    assert!(alpha.contains(&f.normal), "{alpha}");
    // The bank's briefing asked from alpha: labels; from the bank's own chat: whole.
    let named = f
        .svc
        .context_for(
            ContextRequest {
                cwd: Some(f.alpha.clone()),
                project: Some("bank".into()),
                ..Default::default()
            },
            &a,
        )
        .await
        .unwrap()
        .into_inner()
        .text;
    assert!(leaks(&named).is_empty(), "{named}");
    assert!(
        named.contains("## Warnings") && named.contains(&f.bank_warn),
        "{named}"
    );
    let own = f
        .svc
        .context_for(
            ContextRequest {
                cwd: Some(f.bank_dir.clone()),
                ..Default::default()
            },
            &a,
        )
        .await
        .unwrap()
        .into_inner()
        .text;
    assert!(own.contains(BANK_WARN), "{own}");
    let briefing = f
        .svc
        .capture_briefing_for(
            BriefingQuery {
                source: Some("startup".into()),
                cwd: Some(f.vault_dir.clone()),
                ..Default::default()
            },
            &Audience::new(Channel::Hook),
        )
        .await
        .unwrap()
        .into_inner()
        .unwrap();
    assert!(
        !briefing.contains(VAULT) && !briefing.contains(VAULT_TITLE),
        "{briefing}"
    );
    assert!(briefing.contains(&f.vault), "{briefing}");
}

/// A reader at level `titles` gets every item as a label (a normal one with its title); level
/// `off` is refused; an unknown level is the normal gate.
#[tokio::test(flavor = "multi_thread")]
async fn reader_levels_only_tighten() {
    let f = fx(&[], |_| {}).await;
    let mut a = mcp_aud();
    a.level = Level::Titles;
    let t = f
        .svc
        .recall_for(recall("zebrafish loader", &f.alpha, OutputFormat::Text), &a)
        .await
        .unwrap()
        .into_inner()
        .text
        .unwrap();
    assert!(t.contains(&format!("{} · fact · alpha", f.normal)), "{t}");
    assert!(
        t.contains("· held: titles")
            && t.contains("label: the zebrafish loader reads its file at start"),
        "{t}"
    );
    assert!(
        !t.contains("\nthe zebrafish loader reads its file at start\n"),
        "{t}"
    );
    let g = f
        .svc
        .get_for(
            GetRequest {
                ids: vec![f.normal.clone()],
                include_provenance: false,
            },
            &a,
        )
        .await
        .unwrap();
    assert_eq!(
        g.memories[0].memory.body,
        "the zebrafish loader reads its file at start"
    );
    a.level = Level::Off;
    let e = f
        .svc
        .recall_for(recall("zebrafish", &f.alpha, OutputFormat::Text), &a)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("off"), "{e}");
    assert!(
        f.svc
            .context_for(ContextRequest::default(), &a)
            .await
            .is_err()
    );
    assert!(
        f.svc
            .get_for(
                GetRequest {
                    ids: vec![f.normal.clone()],
                    include_provenance: false
                },
                &a
            )
            .await
            .is_err()
    );
    let mut h = axum::http::HeaderMap::new();
    h.insert("x-alice-level", "everything".parse().unwrap());
    assert_eq!(Audience::from_headers(&h).level, Level::Full);
}

/// Shadow mode logs what it would hold and gives everything; off is the gate of 0d7fc3c.
#[tokio::test(flavor = "multi_thread")]
async fn shadow_and_off_release_everything() {
    for mode in ["shadow", "off"] {
        let f = fx(&[("ALICE_GATE_MODE", mode)], |_| {}).await;
        let t = f
            .svc
            .recall_for(
                recall("zebrafish", &f.alpha, OutputFormat::Text),
                &mcp_aud(),
            )
            .await
            .unwrap()
            .into_inner()
            .text
            .unwrap();
        assert!(t.contains(BANK) && t.contains(PERSON), "{mode}: {t}");
        assert!(!t.contains("· held: "), "{mode}: {t}");
        let rows = f
            .svc
            .gate_log(GateLogQuery {
                session: Some("sweep-1".into()),
                limit: Some(5000),
                ..Default::default()
            })
            .await
            .unwrap();
        let held = rows.iter().any(|r| r.outcome == "held");
        assert_eq!(held, mode == "shadow", "{mode}: {rows:?}");
    }
}

/// Fail closed per item (§2.10): a decision that panics holds that item with a minimal label
/// (no title, no body), the others are as they were; get_memory of it gives no body. Marks that
/// cannot be read hold every item, and `alice doctor` fails.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_gate_holds_only_what_it_failed_on() {
    let f = fx(&[], |o| o.gate_fault = Some("zebrafish loader".into())).await;
    let a = mcp_aud();
    let t = f
        .svc
        .recall_for(recall("zebrafish", &f.alpha, OutputFormat::Text), &a)
        .await
        .unwrap()
        .into_inner()
        .text
        .unwrap();
    let line = t.lines().find(|l| l.contains(&f.normal)).unwrap();
    assert!(line.ends_with("· held: gate-error"), "{line}");
    assert!(
        !t.contains("the zebrafish loader reads"),
        "no title, no body: {t}"
    );
    assert!(t.contains("category: gate-error"), "{t}");
    // Another normal memory is untouched.
    assert!(t.contains("zebrafish spare note"), "{t}");
    let g = f
        .svc
        .get_for(
            GetRequest {
                ids: vec![f.normal.clone(), f.spare[0].clone()],
                include_provenance: false,
            },
            &a,
        )
        .await
        .unwrap()
        .into_inner();
    let bad = g.memories.iter().find(|m| m.memory.id == f.normal).unwrap();
    assert!(
        bad.held.is_some() && !bad.memory.body.contains("loader reads"),
        "{:?}",
        bad.memory
    );
    let ok = g
        .memories
        .iter()
        .find(|m| m.memory.id == f.spare[0])
        .unwrap();
    assert!(ok.held.is_none() && ok.memory.body.contains("spare note"));

    // Marks that cannot be read: every item held, doctor fails; a read still answers.
    let c = rusqlite::Connection::open(f.svc.home().db()).unwrap();
    c.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
    c.execute_batch("DROP TABLE gate_labels; CREATE VIEW gate_labels AS SELECT 1 AS x;")
        .unwrap();
    let t = f
        .svc
        .recall_for(recall("zebrafish", &f.alpha, OutputFormat::Text), &a)
        .await
        .unwrap()
        .into_inner()
        .text
        .unwrap();
    assert!(leaks(&t).is_empty(), "{t}");
    assert!(
        t.lines()
            .filter(|l| l.starts_with('['))
            .all(|l| l.ends_with("· held: gate-error")),
        "{t}"
    );
    let checks = alice_daemon::doctor::daemon_checks(&f.svc).await.unwrap();
    let c = checks
        .iter()
        .find(|c| c.name == "read gate")
        .expect("doctor says so");
    assert_eq!(
        c.status,
        alice_daemon::doctor::CheckStatus::Fail,
        "{}",
        c.detail
    );
    // Alice's own reads are not gated.
    let own = f
        .svc
        .recall(recall("zebrafish loader", &f.alpha, OutputFormat::Text))
        .await
        .unwrap();
    assert!(own.text.unwrap().contains("the zebrafish loader reads"));
}

/// The sweep: every registered MCP tool and resource, every HTTP route (and the compat tools)
/// is called with the canaries marked; none leaks except through a request by id; the covered
/// lists equal the registered ones.
#[tokio::test(flavor = "multi_thread")]
async fn every_path_holds_the_canaries() {
    alice_daemon::install_tls();
    let f = fx(
        &[
            ("ALICE_COMPAT_MEMPALACE", "true"),
            ("ALICE_MCP_ADMIN_TOOLS", "true"),
        ],
        |_| {},
    )
    .await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let token = "t".repeat(64);
    let app =
        alice_daemon::http::router(f.svc.clone(), token.clone(), port, CancellationToken::new());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = reqwest::Client::new();
    let url = |p: &str| format!("http://127.0.0.1:{port}{p}");

    // ---- MCP tools and resources.
    #[derive(Clone)]
    struct Agent;
    impl ClientHandler for Agent {
        fn get_info(&self) -> ClientConfig {
            ClientConfig::new(
                ClientCapabilities::default(),
                Implementation::new("sweep-agent", "1.0"),
            )
        }
    }
    let cfg = StreamableHttpClientTransportConfig::with_uri(url("/mcp")).auth_header(token.clone());
    let client = Agent
        .serve(StreamableHttpClientTransport::from_config(cfg))
        .await
        .unwrap();
    let tools = client.list_all_tools().await.unwrap();
    let registered: BTreeSet<String> = tools.iter().map(|t| t.name.to_string()).collect();
    let j = |v: serde_json::Value| v.as_object().unwrap().clone();
    // (tool, arguments, ids whose canaries it may show: an explicit request).
    let calls: Vec<(&str, serde_json::Value, Vec<&'static str>)> = vec![
        (
            "recall",
            serde_json::json!({"query": "zebrafish", "include_raw": true, "max_tokens": 20000}),
            vec![],
        ),
        (
            "recall",
            serde_json::json!({"query": "zebrafish", "include_raw": true, "format": "json", "max_tokens": 20000}),
            vec![],
        ),
        ("context", serde_json::json!({"project": "bank"}), vec![]),
        ("context", serde_json::json!({"project": "vault"}), vec![]),
        ("context", serde_json::json!({"project": "kbiz"}), vec![]),
        (
            "get_memory",
            serde_json::json!({"ids": [f.kbiz]}),
            vec![HIDE_TITLE, HIDE_TOPIC, HIDE_BODY],
        ),
        (
            "get_memory",
            serde_json::json!({"ids": [f.bank, f.chunk]}),
            vec![BANK, CHUNK],
        ),
        (
            "query_facts",
            serde_json::json!({"entity": "zebrafish"}),
            vec![],
        ),
        (
            "update_memory",
            serde_json::json!({"id": f.bank, "action": "edit", "importance": 3}),
            vec![],
        ),
        (
            "update_memory",
            serde_json::json!({"id": f.kbiz, "action": "edit", "importance": 3}),
            vec![],
        ),
        (
            "remember",
            serde_json::json!({"content": "zebrafish sweep note", "kind": "fact"}),
            vec![],
        ),
        (
            "assert_fact",
            serde_json::json!({"subject": "sweep", "predicate": "is", "object": "on"}),
            vec![],
        ),
        ("review_list", serde_json::json!({}), vec![]),
        (
            "review_resolve",
            serde_json::json!({"id": "NOPE", "choice": "dismiss"}),
            vec![],
        ),
        (
            "merge_memories",
            serde_json::json!({"survivor": f.spare[0], "others": [f.spare[1]]}),
            vec![],
        ),
        ("stats", serde_json::json!({}), vec![]),
        ("mempalace_status", serde_json::json!({}), vec![]),
        (
            "mempalace_search",
            serde_json::json!({"query": "zebrafish", "limit": 20}),
            vec![],
        ),
        (
            "mempalace_get_drawer",
            serde_json::json!({"drawer_id": f.bank}),
            vec![BANK],
        ),
        (
            "mempalace_get_drawer",
            serde_json::json!({"drawer_id": f.chunk}),
            vec![CHUNK],
        ),
        (
            "mempalace_diary_read",
            serde_json::json!({"agent_name": "tester", "wing": "bank"}),
            vec![],
        ),
        (
            "mempalace_diary_read",
            serde_json::json!({"agent_name": "tester"}),
            vec![],
        ),
        (
            "mempalace_diary_read",
            serde_json::json!({"agent_name": "tester", "wing": "kbiz"}),
            vec![],
        ),
        (
            "mempalace_get_drawer",
            serde_json::json!({"drawer_id": f.kbiz}),
            vec![HIDE_TITLE, HIDE_BODY, HIDE_TOPIC],
        ),
        (
            "mempalace_kg_query",
            serde_json::json!({"entity": "zebrafish"}),
            vec![],
        ),
        (
            "mempalace_kg_timeline",
            serde_json::json!({"entity": "zebrafish"}),
            vec![],
        ),
        ("mempalace_list_wings", serde_json::json!({}), vec![]),
        (
            "mempalace_list_rooms",
            serde_json::json!({"wing": "bank"}),
            vec![],
        ),
        (
            "mempalace_list_rooms",
            serde_json::json!({"wing": "kbiz"}),
            vec![],
        ),
        ("mempalace_list_rooms", serde_json::json!({}), vec![]),
        (
            "mempalace_add_drawer",
            serde_json::json!({"wing": "alpha", "room": "notes", "content": "zebrafish drawer note"}),
            vec![],
        ),
        (
            "mempalace_update_drawer",
            serde_json::json!({"drawer_id": f.spare[2], "content": "zebrafish spare edited"}),
            vec![],
        ),
        // Edits of a hidden-titles and an `always` memory from this chat: the answer's room
        // (the first topic) is blank, the edited text keeps the canaries in the store.
        (
            "mempalace_update_drawer",
            serde_json::json!({"drawer_id": f.kbiz, "content": format!("zebrafish kbiz extraction steps\n{HIDE_BODY} the portal and the token, edited")}),
            vec![],
        ),
        (
            "mempalace_update_drawer",
            serde_json::json!({"drawer_id": f.vault, "content": format!("{VAULT_TITLE} zebrafish vault keys\n{VAULT} where they are, edited")}),
            vec![],
        ),
        (
            "mempalace_delete_drawer",
            serde_json::json!({"drawer_id": f.spare[3]}),
            vec![],
        ),
        (
            "mempalace_diary_write",
            serde_json::json!({"agent_name": "sweeper", "entry": "zebrafish sweep diary"}),
            vec![],
        ),
        (
            "mempalace_kg_add",
            serde_json::json!({"subject": "sweep", "predicate": "has", "object": "kg"}),
            vec![],
        ),
        (
            "mempalace_kg_invalidate",
            serde_json::json!({"subject": "sweep", "predicate": "has", "object": "kg"}),
            vec![],
        ),
        (
            "mempalace_kg_supersede",
            serde_json::json!({"subject": "sweep", "predicate": "is", "old_object": "on", "new_object": "off"}),
            vec![],
        ),
    ];
    let mut called = BTreeSet::new();
    for (tool, args, may) in &calls {
        let r = client
            .call_tool(CallToolRequestParams::new(tool.to_string()).with_arguments(j(args.clone())))
            .await
            .unwrap();
        let body = serde_json::to_string(&r).unwrap();
        let bad: Vec<_> = leaks(&body)
            .into_iter()
            .filter(|c| !may.contains(c))
            .collect();
        assert!(bad.is_empty(), "{tool}: {bad:?}\n{body}");
        for c in may {
            assert!(
                body.contains(c),
                "{tool} asked by id must give {c} whole: {body}"
            );
        }
        called.insert(tool.to_string());
    }
    assert_eq!(called, registered, "every registered MCP tool is called");
    for (name, _) in MCP_TOOLS {
        assert!(registered.contains(*name), "{name}");
    }
    for name in alice_daemon::compat::SUPPORTED {
        assert!(called.contains(name), "{name}");
    }
    // Resources: the briefing (a general read) and a memory and a chunk by id.
    let ctx = client
        .read_resource(ReadResourceRequestParams::new("memory://context"))
        .await
        .unwrap();
    let body = serde_json::to_string(&ctx).unwrap();
    assert!(leaks(&body).is_empty(), "{body}");
    for (id, c) in [(&f.bank, BANK), (&f.chunk, CHUNK)] {
        let m = client
            .read_resource(ReadResourceRequestParams::new(format!("memory://m/{id}")))
            .await
            .unwrap();
        let body = serde_json::to_string(&m).unwrap();
        assert!(body.contains(c), "{body}");
    }
    let resources: BTreeSet<&str> = ["memory://context", "memory://m/"].into_iter().collect();
    assert_eq!(resources, MCP_RESOURCES.iter().map(|(u, _)| *u).collect());
    client.cancel().await.unwrap();

    // ---- HTTP routes.
    let post = reqwest::Method::POST;
    let get = reqwest::Method::GET;
    let enc = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
    // (route, method, path to call, body, canaries it may show).
    let routes: Vec<Route> = vec![
        // The management page's list and export (AL-1, AL-6): every status, from no chat.
        (
            "/api/v1/memories",
            get.clone(),
            "/api/v1/memories?status=all&limit=200".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/memories/export",
            get.clone(),
            "/api/v1/memories/export?status=all".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/memories/bulk",
            post.clone(),
            "/api/v1/memories/bulk".into(),
            Some(serde_json::json!({"action": "archive", "ids": ["NOPE"]})),
            vec![],
        ),
        (
            "/api/v1/recall",
            post.clone(),
            "/api/v1/recall".into(),
            Some(
                serde_json::json!({"query": "zebrafish", "include_raw": true, "cwd": f.alpha, "max_tokens": 20000}),
            ),
            vec![],
        ),
        (
            "/api/v1/context",
            post.clone(),
            "/api/v1/context".into(),
            Some(serde_json::json!({"cwd": f.alpha, "project": "bank"})),
            vec![],
        ),
        (
            "/api/v1/capture/briefing",
            get.clone(),
            format!(
                "/api/v1/capture/briefing?source=startup&cwd={}",
                enc(&f.vault_dir)
            ),
            None,
            vec![],
        ),
        (
            "/api/v1/get",
            post.clone(),
            "/api/v1/get".into(),
            Some(serde_json::json!({"ids": [f.person, f.chunk]})),
            vec![PERSON, CHUNK],
        ),
        (
            "/api/v1/facts/query",
            post.clone(),
            "/api/v1/facts/query".into(),
            Some(serde_json::json!({"entity": "zebrafish"})),
            vec![],
        ),
        (
            "/api/v1/update",
            post.clone(),
            "/api/v1/update".into(),
            Some(serde_json::json!({"id": f.person, "action": "edit", "importance": 3})),
            vec![],
        ),
        (
            "/api/v1/reviews",
            get.clone(),
            "/api/v1/reviews".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/reviews/{id}",
            get.clone(),
            "/api/v1/reviews/RGATE".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/reviews/{id}",
            get.clone(),
            "/api/v1/reviews/RGATE3".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/context",
            post.clone(),
            "/api/v1/context".into(),
            Some(serde_json::json!({"cwd": f.alpha, "project": "kbiz"})),
            vec![],
        ),
        (
            "/api/v1/update",
            post.clone(),
            "/api/v1/update".into(),
            Some(serde_json::json!({"id": f.kbiz, "action": "edit", "importance": 2})),
            vec![],
        ),
        (
            "/api/v1/stats",
            get.clone(),
            "/api/v1/stats".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/projects",
            get.clone(),
            "/api/v1/projects".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/projects/links",
            get.clone(),
            "/api/v1/projects/links".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/entities",
            get.clone(),
            "/api/v1/entities".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/graph",
            get.clone(),
            format!("/api/v1/graph?node={}", f.normal),
            None,
            vec![],
        ),
        (
            "/api/v1/team/memories",
            get.clone(),
            "/api/v1/team/memories".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/memories/share",
            post.clone(),
            "/api/v1/memories/share".into(),
            Some(serde_json::json!({"id": f.person})),
            vec![],
        ),
        (
            "/api/v1/compat/call",
            post.clone(),
            "/api/v1/compat/call".into(),
            Some(
                serde_json::json!({"tool": "mempalace_search", "arguments": {"query": "zebrafish"}}),
            ),
            vec![],
        ),
        (
            "/api/v1/events",
            get.clone(),
            "/api/v1/events?limit=500".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/remember",
            post.clone(),
            "/api/v1/remember".into(),
            Some(serde_json::json!({"content": "zebrafish http note"})),
            vec![],
        ),
        (
            "/api/v1/facts/assert",
            post.clone(),
            "/api/v1/facts/assert".into(),
            Some(serde_json::json!({"subject": "h", "predicate": "is", "object": "x"})),
            vec![],
        ),
        (
            "/api/v1/ingest",
            post.clone(),
            "/api/v1/ingest".into(),
            Some(
                serde_json::json!({"source": {"source_type": "file", "uri": "file:///tmp/x.md"}, "chunks": [{"ord": 0, "text": "zebrafish plain chunk"}]}),
            ),
            vec![],
        ),
        (
            "/api/v1/undo",
            post.clone(),
            "/api/v1/undo".into(),
            Some(serde_json::json!({"event_id": "NOPE"})),
            vec![],
        ),
        (
            "/api/v1/reviews/dismiss",
            post.clone(),
            "/api/v1/reviews/dismiss".into(),
            Some(serde_json::json!({"review_type": "predicate"})),
            vec![],
        ),
        (
            "/api/v1/reviews/{id}/resolve",
            post.clone(),
            "/api/v1/reviews/RGATE2/resolve".into(),
            Some(serde_json::json!({"choice": "keep"})),
            vec![],
        ),
        (
            "/api/v1/memories/merge",
            post.clone(),
            "/api/v1/memories/merge".into(),
            Some(serde_json::json!({"survivor": f.spare[0], "others": [f.spare[2]]})),
            vec![],
        ),
        (
            "/api/v1/projects/merge",
            post.clone(),
            "/api/v1/projects/merge".into(),
            Some(serde_json::json!({"from": "vault", "into": "alpha", "dry_run": true})),
            vec![],
        ),
        (
            "/api/v1/capture/notify",
            post.clone(),
            "/api/v1/capture/notify".into(),
            Some(serde_json::json!({})),
            vec![],
        ),
        (
            "/api/v1/capture/transcript",
            post.clone(),
            "/api/v1/capture/transcript".into(),
            Some(serde_json::json!({})),
            vec![],
        ),
        // What a session's launcher declared for it (AL-2): kept, with no memory in the answer.
        (
            "/api/v1/capture/declare",
            post.clone(),
            "/api/v1/capture/declare".into(),
            Some(serde_json::json!({
                "agent": "claude-code", "session_id": "rgate-declared",
                "declared": {"topics": "alula:bot:coder", "read_scope": "project"},
            })),
            vec![],
        ),
        (
            "/api/v1/capture/distill",
            post.clone(),
            "/api/v1/capture/distill".into(),
            Some(serde_json::json!({"session": "nope"})),
            vec![],
        ),
        (
            "/api/v1/import/mempalace",
            post.clone(),
            "/api/v1/import/mempalace".into(),
            Some(serde_json::json!({"path": "/nonexistent"})),
            vec![],
        ),
        (
            "/api/v1/import/upload",
            post.clone(),
            "/api/v1/import/upload".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/ping",
            get.clone(),
            "/api/v1/ping".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/health",
            get.clone(),
            "/api/v1/health".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/doctor",
            get.clone(),
            "/api/v1/doctor".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/reviews/counts",
            get.clone(),
            "/api/v1/reviews/counts".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/gate/log",
            get.clone(),
            "/api/v1/gate/log".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/gate/labels",
            get.clone(),
            "/api/v1/gate/labels".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/gate/why/{id}",
            get.clone(),
            format!("/api/v1/gate/why/{}", f.vault),
            None,
            vec![],
        ),
        (
            "/api/v1/backups",
            get.clone(),
            "/api/v1/backups".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/maintenance",
            get.clone(),
            "/api/v1/maintenance".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/maintenance/run",
            post.clone(),
            "/api/v1/maintenance/run".into(),
            Some(serde_json::json!({"job": "nope"})),
            vec![],
        ),
        (
            "/api/v1/settings",
            get.clone(),
            "/api/v1/settings".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/settings/schema",
            get.clone(),
            "/api/v1/settings/schema".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/settings/flags",
            get.clone(),
            "/api/v1/settings/flags".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/settings/test/{provider}",
            post.clone(),
            "/api/v1/settings/test/nope".into(),
            Some(serde_json::json!({})),
            vec![],
        ),
        (
            "/api/v1/secrets/{name}",
            reqwest::Method::DELETE,
            "/api/v1/secrets/nope".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/import/status",
            get.clone(),
            "/api/v1/import/status".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/capture/status",
            get.clone(),
            "/api/v1/capture/status".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/capture/setup.sh",
            get.clone(),
            "/api/v1/capture/setup.sh".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/capture/hook.sh",
            get.clone(),
            "/api/v1/capture/hook.sh".into(),
            None,
            vec![],
        ),
        (
            "/api/v1/import/upload.sh",
            get.clone(),
            "/api/v1/import/upload.sh".into(),
            None,
            vec![],
        ),
    ];
    let mut covered = BTreeSet::new();
    for (route, m, path, body, may) in &routes {
        let mut rb = http
            .request(m.clone(), url(path))
            .bearer_auth(&token)
            .header("x-alice-session", "sweep-http");
        if *route == "/api/v1/capture/briefing" {
            rb = rb.header("x-alice-channel", "hook");
        }
        if let Some(b) = body {
            rb = rb.json(b);
        }
        let r = rb.send().await.unwrap();
        let status = r.status();
        let text = r.text().await.unwrap();
        let content = HTTP_ROUTES
            .iter()
            .find(|(p, _)| p == route)
            .unwrap()
            .1
            .is_some();
        if content {
            assert!(status.is_success(), "{route}: {status} {text}");
        }
        let bad: Vec<_> = leaks(&text)
            .into_iter()
            .filter(|c| !may.contains(c))
            .collect();
        assert!(bad.is_empty(), "{route}: {bad:?}\n{text}");
        for c in may {
            assert!(
                text.contains(c),
                "{route} asked by id must give {c}: {text}"
            );
        }
        covered.insert(route.to_string());
    }
    // The event stream: a change of a held memory goes out without its texts.
    let mut stream = http
        .get(url("/api/v1/events/stream"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    f.svc
        .update(
            serde_json::from_value(
                serde_json::json!({"id": f.bank, "action": "edit", "importance": 5}),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let mut buf = String::new();
    while !buf.contains("\"type\":\"event\"") {
        let chunk = tokio::time::timeout(std::time::Duration::from_secs(5), stream.chunk())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        buf.push_str(&String::from_utf8_lossy(&chunk));
    }
    drop(stream);
    assert!(leaks(&buf).is_empty(), "{buf}");
    assert!(buf.contains("\"held\""), "{buf}");
    covered.insert("/api/v1/events/stream".into());
    // The label route: a mark raised over HTTP; lowering it is refused without the CLI's terminal.
    let r = http
        .post(url("/api/v1/gate/labels"))
        .bearer_auth(&token)
        .json(&serde_json::json!({"id": f.normal, "level": "sensitive"}))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    let r = http
        .post(url("/api/v1/gate/labels"))
        .bearer_auth(&token)
        .json(&serde_json::json!({"project": "bank", "level": "off", "tty": true}))
        .send()
        .await
        .unwrap();
    assert!(
        r.status().is_client_error(),
        "only the CLI on a terminal lowers a mark"
    );
    // Last: the two that stop the server or change its token.
    for route in ["/api/v1/admin/token/rotate", "/api/v1/admin/shutdown"] {
        let r = http
            .post(url(route))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        let text = r.text().await.unwrap();
        assert!(leaks(&text).is_empty(), "{route}: {text}");
        covered.insert(route.into());
        if route.ends_with("rotate") {
            break; // the old token is gone: shutdown is not reachable with it (still mapped).
        }
    }
    covered.insert("/api/v1/admin/shutdown".into());
    let registered: BTreeSet<String> = HTTP_ROUTES.iter().map(|(p, _)| p.to_string()).collect();
    assert_eq!(covered, registered, "every registered route is called");
}

// ----------------------------------------------------------------------------------------------
// The responders call only gated reads (review S2).

/// `src` without its comments and the contents of its string and char literals, so that braces
/// and names inside them do not count.
fn code_only(src: &str) -> String {
    let b: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let next = b.get(i + 1).copied();
        if c == '/' && next == Some('/') {
            while i < b.len() && b[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            i += 2;
            while i + 1 < b.len() && !(b[i] == '*' && b[i + 1] == '/') {
                i += 1;
            }
            i += 2;
        } else if c == 'r'
            && (next == Some('#') || next == Some('"'))
            && (i == 0 || !b[i - 1].is_alphanumeric() && b[i - 1] != '_')
        {
            // A raw string: r"…" or r#"…"#.
            let mut j = i + 1;
            let mut hashes = 0;
            while j < b.len() && b[j] == '#' {
                hashes += 1;
                j += 1;
            }
            if j < b.len() && b[j] == '"' {
                j += 1;
                'raw: while j < b.len() {
                    if b[j] == '"' && (0..hashes).all(|k| b.get(j + 1 + k) == Some(&'#')) {
                        j += 1 + hashes;
                        break 'raw;
                    }
                    j += 1;
                }
                out.push_str("\"\"");
                i = j;
            } else {
                out.push(c);
                i += 1;
            }
        } else if c == '"' {
            i += 1;
            while i < b.len() && b[i] != '"' {
                if b[i] == '\\' {
                    i += 1;
                }
                i += 1;
            }
            i += 1;
            out.push_str("\"\"");
        } else if c == '\'' && b.get(i + 2) == Some(&'\'') {
            i += 3;
            out.push_str("' '");
        } else if c == '\'' && next == Some('\\') {
            let mut j = i + 2;
            while j < b.len() && b[j] != '\'' {
                j += 1;
            }
            i = j + 1;
            out.push_str("' '");
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

/// The bodies of the `impl Service { … }` blocks of `code`.
fn service_impls(code: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(k) = code[from..].find("impl Service {") {
        let start = from + k;
        let mut depth = 0i32;
        let mut end = start;
        for (j, ch) in code[start..].char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = start + j + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        out.push(code[start..end].to_string());
        from = end;
    }
    out
}

/// Every Service read that has a gated `*_for` twin is ungated: a responder that calls one
/// answers without the gate. This scans the responders (MCP tools and resources, HTTP routes,
/// `mempalace_*`, the hook and the CLI) for such calls; the only ones allowed are in the
/// `mempalace_*` handlers that gate what they read right after (each listed with why). A new
/// call fails here until it is gated or listed.
#[test]
fn responders_call_only_gated_reads() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let read = |p: &str| std::fs::read_to_string(root.join(p)).unwrap();
    let mut ungated: BTreeSet<String> = BTreeSet::new();
    for f in ["src/service.rs", "src/compat.rs"] {
        let src = read(f);
        let mut rest = src.as_str();
        while let Some(k) = rest.find("pub async fn ") {
            rest = &rest[k + "pub async fn ".len()..];
            let name: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if let Some(base) = name.strip_suffix("_for") {
                ungated.insert(base.to_string());
            }
        }
    }
    for must in [
        "recall",
        "context",
        "get",
        "facts",
        "update",
        "events",
        "reviews",
        "review",
        "resolve_review",
        "compat_call",
        "capture_briefing",
    ] {
        assert!(
            ungated.contains(must),
            "{must} has no gated twin: {ungated:?}"
        );
    }
    // (file, receivers that are a Service there, only inside `impl Service`)
    let responders: [(&str, &[&str], bool); 6] = [
        ("src/mcp.rs", &["s", "svc", "service", "self.svc"], false),
        (
            "src/http.rs",
            &["s", "svc", "st.svc", "service", "self.svc"],
            false,
        ),
        ("src/compat.rs", &["self", "s", "svc"], true),
        ("../alice/src/cmd.rs", &["s", "svc", "service"], false),
        ("../alice/src/hook.rs", &["s", "svc", "service"], false),
        ("../alice/src/main.rs", &["s", "svc", "service"], false),
    ];
    let allowed: BTreeSet<(&str, &str, &str)> = [
        // By id (§2.7): `CompatGate::explicit` decides each memory it returns.
        ("src/compat.rs", "compat_get_drawer", "get"),
        // Each result is decided by `CompatGate::decide` before it is shown.
        ("src/compat.rs", "compat_search", "recall"),
        // `CompatGate::facts` gates the facts right after.
        ("src/compat.rs", "compat_kg_query", "facts"),
        ("src/compat.rs", "compat_kg_supersede", "facts"),
        ("src/compat.rs", "compat_kg_timeline", "facts"),
        // Looks a drawer up for a write; only its id and status are used, nothing is answered.
        ("src/compat.rs", "compat_memory", "get"),
        // A write: the answer is the id, the project and the first topic. `CompatGate::general`
        // decides the updated memory, and the topic is blank when its label hides topics.
        ("src/compat.rs", "compat_update_drawer", "update"),
        ("src/compat.rs", "compat_delete_drawer", "update"),
    ]
    .into_iter()
    .collect();
    let mut found: BTreeSet<(&str, String, String)> = BTreeSet::new();
    for (file, receivers, impls_only) in responders {
        let mut code = code_only(&read(file));
        if let Some(k) = code.find("#[cfg(test)]\nmod tests") {
            code.truncate(k);
        }
        let regions = if impls_only {
            service_impls(&code)
        } else {
            vec![code]
        };
        for region in regions {
            // One space for each run of whitespace, none around `.` or before `(`: a call
            // split over lines (`self\n    .facts(`) reads as one, and `fn name` stays apart.
            let spaced = region.split_whitespace().collect::<Vec<_>>().join(" ");
            let flat = spaced
                .replace(" .", ".")
                .replace(". ", ".")
                .replace(" (", "(");
            for name in &ungated {
                for recv in receivers {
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
                            .find_map(|(i, _)| {
                                let id: String = flat[i + 3..]
                                    .chars()
                                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                                    .collect();
                                let prev = flat[..i].chars().last();
                                (!id.is_empty()
                                    && !prev.is_some_and(|c| c.is_alphanumeric() || c == '_'))
                                .then_some(id)
                            })
                            .unwrap_or_default();
                        found.insert((file, fun, name.clone()));
                    }
                }
            }
        }
    }
    let unexpected: Vec<_> = found
        .iter()
        .filter(|(f, fun, n)| !allowed.contains(&(*f, fun.as_str(), n.as_str())))
        .collect();
    assert!(
        unexpected.is_empty(),
        "a responder calls an ungated Service read (use its *_for twin, or gate what it read and list it here with why): {unexpected:?}"
    );
    let stale: Vec<_> = allowed
        .iter()
        .filter(|(f, fun, n)| !found.contains(&(*f, fun.to_string(), n.to_string())))
        .collect();
    assert!(
        stale.is_empty(),
        "listed but no longer called (remove them): {stale:?}"
    );
}

// ---- Review T-508 of T-492 (AL-1, AL-6): the list and export behind the read guard.

fn list_q(filter: serde_json::Value) -> alice_core::store::browse::ListQuery {
    serde_json::from_value(filter).unwrap()
}

/// The list's counts must not tell a reader the topics of a project whose labels hide them
/// (`outside --hide-titles`, `always`): a `topic=` filter of such a topic counts the same as a
/// topic nobody has (finding F1). On 2689dab `total` (and the items, as labels) answer "yes".
#[tokio::test(flavor = "multi_thread")]
async fn review_a_topic_filter_does_not_reveal_hidden_topics() {
    let f = fx(&[], |_| {}).await;
    let aud = mcp_aud();
    let total = |topic: &'static str| {
        let svc = f.svc.clone();
        let aud = aud.clone();
        async move {
            svc.list_memories_for(
                list_q(serde_json::json!({"topic": topic, "status": "all"})),
                &aud,
            )
            .await
            .unwrap()
            .into_inner()
            .total
        }
    };
    let nobody = total("nobody-has-this-topic").await;
    let hidden = total(HIDE_TOPIC).await;
    let vault = total(VAULT_TOPIC).await;
    eprintln!("REVIEW topic oracle: nobody={nobody} hide-titles={hidden} always={vault}");
    assert_eq!((hidden, vault), (nobody, nobody));
}

/// The same question asked of `recall`'s `topics` filter: a held item whose label hides its
/// topics is not in the answer under a topic filter, so a guessed hidden topic answers as a
/// topic nobody has. From the hidden project's own chat its memories are found as before.
#[tokio::test(flavor = "multi_thread")]
async fn review_recall_topic_filter_does_not_reveal_hidden_topics() {
    let f = fx(&[], |_| {}).await;
    let ask = |topic: &'static str, cwd: String| {
        let svc = f.svc.clone();
        async move {
            let mut req = recall("zebrafish", &cwd, OutputFormat::Json);
            req.topics = vec![topic.into()];
            svc.recall_for(req, &mcp_aud())
                .await
                .unwrap()
                .into_inner()
                .results
        }
    };
    for topic in [HIDE_TOPIC, VAULT_TOPIC, "nobody-has-this-topic"] {
        let r = ask(topic, f.alpha.clone()).await;
        assert!(
            r.is_empty(),
            "topics=[{topic}] answered {} results",
            r.len()
        );
    }
    // Text format too.
    let mut req = recall("zebrafish", &f.alpha, OutputFormat::Text);
    req.topics = vec![HIDE_TOPIC.into()];
    let text = f
        .svc
        .recall_for(req, &mcp_aud())
        .await
        .unwrap()
        .into_inner();
    assert!(!text.text.unwrap_or_default().contains(&f.kbiz));
    // kbiz's own chat sees its own topics: its memories are found whole.
    let own = ask(HIDE_TOPIC, f.kbiz_dir.clone()).await;
    assert!(own.iter().any(|h| h.id == f.kbiz), "{}", own.len());
    // A topic of a normal project is still found from anywhere.
}

/// The list's held items and its counts, from another project's chat and from none: no canary in
/// the answer (titles, topics, bodies, snippets), every status; the export leaves the held ones
/// out and names them.
#[tokio::test(flavor = "multi_thread")]
async fn review_list_and_export_hold_every_marked_item() {
    let f = fx(&[], |_| {}).await;
    let aud = mcp_aud();
    let mut page = f
        .svc
        .list_memories_for(
            list_q(serde_json::json!({"status": "all", "limit": 200})),
            &aud,
        )
        .await
        .unwrap()
        .into_inner();
    let body = serde_json::to_string(&page).unwrap();
    assert!(leaks(&body).is_empty(), "{:?}", leaks(&body));
    // Each held kind is there, as a label.
    for id in [&f.person, &f.bank, &f.vault, &f.kbiz] {
        let it = page.items.iter().find(|i| &i.id == id).unwrap();
        assert!(it.held.is_some() && it.snippet.is_empty(), "{id}");
    }
    let kbiz = page.items.iter().find(|i| i.id == f.kbiz).unwrap();
    assert!(kbiz.topics.is_empty() && kbiz.title.is_empty(), "{kbiz:?}");
    // Each topic filter value of the counts, every page shape (limit 1 pages).
    let mut cursor: Option<String> = None;
    loop {
        let mut q = serde_json::json!({"status": "all", "limit": 1, "facets": true});
        if let Some(c) = &cursor {
            q["cursor"] = c.clone().into();
        }
        let p = f
            .svc
            .list_memories_for(list_q(q), &aud)
            .await
            .unwrap()
            .into_inner();
        let b = serde_json::to_string(&p).unwrap();
        assert!(leaks(&b).is_empty(), "{:?}", leaks(&b));
        match p.next_cursor {
            Some(c) => cursor = Some(c),
            None => break,
        }
    }
    page.items.clear();
    let e = f
        .svc
        .export_for(
            serde_json::from_value(serde_json::json!({"status": "all"})).unwrap(),
            &aud,
        )
        .await
        .unwrap()
        .into_inner();
    let b = serde_json::to_string(&e).unwrap();
    assert!(leaks(&b).is_empty(), "{:?}", leaks(&b));
    for id in [&f.person, &f.bank, &f.vault, &f.kbiz] {
        assert!(e.held.contains(id), "{id} not named held");
        assert!(!e.memories.iter().any(|m| &m.id == id));
    }
    assert!(e.memories.iter().any(|m| m.id == f.normal));
    // A `titles` reader: every list item is a label without a snippet, the export holds nothing.
    let titles = Audience {
        level: Level::Titles,
        ..mcp_aud()
    };
    let p = f
        .svc
        .list_memories_for(
            list_q(serde_json::json!({"status": "all", "limit": 200})),
            &titles,
        )
        .await
        .unwrap()
        .into_inner();
    assert!(
        p.items
            .iter()
            .all(|i| i.held.is_some() && i.snippet.is_empty())
    );
    let e = f
        .svc
        .export_for(
            serde_json::from_value(serde_json::json!({})).unwrap(),
            &titles,
        )
        .await
        .unwrap()
        .into_inner();
    assert!(e.memories.is_empty(), "{}", e.memories.len());
    // `off` reads nothing, bulk included.
    let off = Audience {
        level: Level::Off,
        ..mcp_aud()
    };
    assert!(
        f.svc
            .list_memories_for(list_q(serde_json::json!({})), &off)
            .await
            .is_err()
    );
    assert!(f.svc.export_for(Default::default(), &off).await.is_err());
    let req = serde_json::from_value(serde_json::json!({"action": "archive", "ids": [f.normal]}))
        .unwrap();
    assert!(f.svc.bulk_update(req, &off).await.is_err());
    // A team id in a bulk is refused for that item, the rest goes on.
    let req = serde_json::from_value(
        serde_json::json!({"action": "archive", "ids": ["team:01XYZ", f.spare[0]]}),
    )
    .unwrap();
    let r = f.svc.bulk_update(req, &aud).await.unwrap();
    assert_eq!(r.changed, vec![f.spare[0].clone()]);
    assert_eq!(r.failed[0].id, "team:01XYZ");
}

/// An item the gate fails on (a fault injected on the normal memory's title, which here carries
/// a topic): its topic is not in the list's counts (the answer has no topic counts at all), and a
/// topic filter does not list it.
#[tokio::test(flavor = "multi_thread")]
async fn review_a_gate_error_keeps_its_topic_out_of_the_list() {
    let f = fx(&[], |o| o.gate_fault = Some("zebrafish loader".into())).await;
    f.svc
        .update(
            serde_json::from_value(
                serde_json::json!({"id": f.normal, "action": "edit", "topics": ["loadertopic"]}),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let aud = mcp_aud();
    let p = f
        .svc
        .list_memories_for(list_q(serde_json::json!({"limit": 200})), &aud)
        .await
        .unwrap()
        .into_inner();
    let it = p.items.iter().find(|i| i.id == f.normal).unwrap();
    assert!(it.held.as_ref().is_some_and(|h| h.is_error()), "{it:?}");
    assert!(it.topics.is_empty());
    assert!(p.facets.unwrap().topic.is_empty());
    let p = f
        .svc
        .list_memories_for(
            list_q(serde_json::json!({"topic": "loadertopic", "limit": 200})),
            &aud,
        )
        .await
        .unwrap()
        .into_inner();
    assert!(!p.items.iter().any(|i| i.id == f.normal), "{:?}", p.items);
}
