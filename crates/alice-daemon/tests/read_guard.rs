//! Read guard A1 (design `alice-read-guard` §2.9, §2.10, §2.12): related memories through a
//! shared entity are fenced to the chat's projects, and every read an agent's chat makes is
//! logged (ids, projects, sizes; never content) without changing or delaying the answer.

use alice_core::api::*;
use alice_core::embed::{Embedder, FakeEmbedder};
use alice_core::project::ProjectRef;
use alice_daemon::gate::{Audience, Channel, GateLogQuery, GateRow, HTTP_ROUTES};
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
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// A working directory's project is the directory's name (no git needed).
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

/// `hit` (in `alpha`) shares the entity `config` with `same` (alpha), `cross` (beta) and
/// `glob` (global), and is linked to `linked` (beta).
struct Fx {
    d: tempfile::TempDir,
    svc: Arc<Service>,
    alpha: String,
    hit: String,
    same: String,
    cross: String,
    glob: String,
    linked: String,
}

async fn fx(env: &[(&str, &str)]) -> Fx {
    let d = tempfile::tempdir().unwrap();
    let svc = Service::start(
        AliceHome::new(d.path().join("home")),
        &|| Ok(Arc::new(FakeEmbedder::new(384)) as Arc<dyn Embedder>),
        ServiceOptions {
            detect_project: detect,
            settings_env: Some(
                env.iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            ),
            ..ServiceOptions::default()
        },
    )
    .unwrap();
    let dir = |name: &str| {
        let p = d.path().join(name);
        std::fs::create_dir_all(&p).unwrap();
        p.to_string_lossy().into_owned()
    };
    let (alpha, beta) = (dir("alpha"), dir("beta"));
    let add = |content: &str, cwd: Option<&String>, project: Option<&str>| {
        let svc = svc.clone();
        let req = RememberRequest {
            content: content.into(),
            kind: Some(alice_core::model::Kind::Fact),
            cwd: cwd.cloned(),
            project: project.map(str::to_string),
            ..Default::default()
        };
        async move { svc.remember(req).await.unwrap().id.unwrap() }
    };
    let hit = add(
        "the zebrafish loader reads its file at start",
        Some(&alpha),
        None,
    )
    .await;
    let same = add("a restart is needed after an edit", Some(&alpha), None).await;
    let cross = add("etcd holds the service settings", Some(&beta), None).await;
    let glob = add("prefer toml for settings files", None, Some("global")).await;
    let linked = add("beta copied the loader from alpha", Some(&beta), None).await;
    let c = rusqlite::Connection::open(svc.home().db()).unwrap();
    c.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
    c.execute(
        "INSERT INTO entities (id, name, created_at) VALUES ('EGATE', 'config', '2026-10-13T00:00:00.000Z')",
        [],
    )
    .unwrap();
    for id in [&hit, &same, &cross, &glob] {
        c.execute(
            "INSERT INTO mentions (memory_id, entity_id) VALUES (?1, 'EGATE')",
            [id],
        )
        .unwrap();
    }
    c.execute(
        "INSERT INTO links (from_id, to_id, type, created_by, created_at) VALUES (?1, ?2, 'relates_to', 'test', '2026-10-13T00:00:00.000Z')",
        [&hit, &linked],
    )
    .unwrap();
    // Background embedding changes how a hit matched ("words", then "vector+words"): the
    // answers compared below are taken once it is done.
    for _ in 0..500 {
        let h = svc.health().await.unwrap();
        if h.embed_backlog == 0 && h.judge_backlog == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    Fx {
        d,
        svc,
        alpha,
        hit,
        same,
        cross,
        glob,
        linked,
    }
}

fn aud(session: &str) -> Audience {
    Audience {
        channel: Channel::Mcp,
        client: Some("test-agent".into()),
        cli: Some("claude".into()),
        provider: Some("default".into()),
        session: Some(session.into()),
        pane: Some("%3".into()),
        ..Audience::default()
    }
}

impl Fx {
    fn recall_req(&self, cwd: Option<&str>, project: Option<&str>) -> RecallRequest {
        RecallRequest {
            query: "zebrafish".into(),
            cwd: cwd.map(str::to_string),
            project: project.map(str::to_string),
            ..Default::default()
        }
    }

    async fn rows(&self, session: &str) -> Vec<GateRow> {
        self.svc
            .gate_log(GateLogQuery {
                session: Some(session.into()),
                ..Default::default()
            })
            .await
            .unwrap()
    }

    /// The related ids of a recall's text (`related:` lines).
    fn related_in(text: &str) -> Vec<String> {
        let Some(rel) = text.split("related:\n").nth(1) else {
            return Vec::new();
        };
        rel.lines()
            .take_while(|l| l.starts_with("- "))
            .map(|l| l[2..].split(' ').next().unwrap().to_string())
            .collect()
    }
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

/// From `alpha`: the shared entity brings `alpha` and `global` memories, the deliberate link is
/// kept, `beta`'s memory is left out; the log has the hit (P3), each related line (P5, full) and
/// the one left out (P5, dropped), with the audience and no content.
#[tokio::test(flavor = "multi_thread")]
async fn recall_fences_entity_related_and_logs_what_it_gave() {
    let f = fx(&[]).await;
    let alpha = f.alpha.clone();
    let r = f
        .svc
        .recall_for(f.recall_req(Some(&alpha), None), &aud("s-fence"))
        .await
        .unwrap();
    let text = r.text.clone().unwrap();
    assert!(text.contains(&f.hit), "{text}");
    assert_eq!(
        sorted(Fx::related_in(&text)),
        sorted(vec![f.same.clone(), f.glob.clone(), f.linked.clone()]),
        "{text}"
    );
    assert!(!text.contains(&f.cross), "{text}");
    // The logged answer is the unlogged one.
    let plain = f
        .svc
        .recall(f.recall_req(Some(&alpha), None))
        .await
        .unwrap();
    assert_eq!(plain.text.unwrap(), text);

    let rows = f.rows("s-fence").await;
    let find = |id: &str| rows.iter().find(|r| r.item_id.as_deref() == Some(id));
    let hit = find(&f.hit).expect("the hit is logged");
    assert_eq!((hit.path.as_str(), hit.outcome.as_str()), ("P3", "full"));
    assert_eq!(hit.item_project.as_deref(), Some("alpha"));
    assert_eq!(hit.chat_project.as_deref(), Some("alpha"));
    assert!(hit.bytes > 0);
    for (id, project) in [(&f.same, "alpha"), (&f.glob, "global"), (&f.linked, "beta")] {
        let r = find(id).unwrap_or_else(|| panic!("related {id} logged: {rows:?}"));
        assert_eq!((r.path.as_str(), r.outcome.as_str()), ("P5", "full"));
        assert_eq!(r.item_project.as_deref(), Some(project));
        assert!(r.bytes > 0);
    }
    let dropped = find(&f.cross).expect("the fenced one is logged");
    assert_eq!(
        (
            dropped.path.as_str(),
            dropped.outcome.as_str(),
            dropped.bytes
        ),
        ("P5", "dropped", 0)
    );
    assert_eq!(dropped.item_project.as_deref(), Some("beta"));
    for r in &rows {
        assert_eq!(r.channel, "mcp");
        assert_eq!(r.client.as_deref(), Some("test-agent"));
        assert_eq!(r.cli.as_deref(), Some("claude"));
        assert_eq!(r.provider.as_deref(), Some("default"));
        assert_eq!(r.pane.as_deref(), Some("%3"));
        assert_eq!(r.category, None);
    }
    assert_eq!(rows.len(), 5, "{rows:?}");
    // No content and no query anywhere in the log.
    let c = rusqlite::Connection::open(f.svc.home().db()).unwrap();
    let all: String = c
        .query_row(
            "SELECT group_concat(coalesce(client,'') || coalesce(item_id,'') || coalesce(chat_project,'') || coalesce(item_project,''), '|') FROM gate_log",
            [],
            |r| r.get(0),
        )
        .unwrap();
    for word in ["zebrafish", "loader", "etcd", "toml"] {
        assert!(!all.contains(word), "{word} in {all}");
    }

    // JSON: the same fence.
    let r = f
        .svc
        .recall_for(
            RecallRequest {
                format: OutputFormat::Json,
                ..f.recall_req(Some(&alpha), None)
            },
            &aud("s-json"),
        )
        .await
        .unwrap();
    assert_eq!(
        sorted(r.related.iter().map(|x| x.id.clone()).collect()),
        sorted(vec![f.same.clone(), f.glob.clone(), f.linked.clone()])
    );
    let rows = f.rows("s-json").await;
    assert_eq!(rows.len(), 5, "{rows:?}");
}

/// From `global` the result's own project is near; with a named project only that one is.
#[tokio::test(flavor = "multi_thread")]
async fn recall_from_global_and_with_a_named_project() {
    let f = fx(&[]).await;
    // No working directory: the chat is in `global`.
    let r = f
        .svc
        .recall_for(f.recall_req(None, None), &aud("s-global"))
        .await
        .unwrap();
    let text = r.text.clone().unwrap();
    assert_eq!(r.project.as_deref(), Some("global"));
    assert_eq!(
        sorted(Fx::related_in(&text)),
        sorted(vec![f.same.clone(), f.glob.clone(), f.linked.clone()]),
        "{text}"
    );
    let rows = f.rows("s-global").await;
    assert!(
        rows.iter()
            .all(|r| r.chat_project.as_deref() == Some("global"))
    );
    assert!(
        rows.iter()
            .any(|r| r.item_id.as_deref() == Some(&f.cross) && r.outcome == "dropped")
    );
    // `project: alpha`: `global`'s memory is left out too; the link stays.
    let r = f
        .svc
        .recall_for(f.recall_req(None, Some("alpha")), &aud("s-named"))
        .await
        .unwrap();
    let text = r.text.clone().unwrap();
    assert_eq!(
        sorted(Fx::related_in(&text)),
        sorted(vec![f.same.clone(), f.linked.clone()]),
        "{text}"
    );
    let dropped: Vec<String> = f
        .rows("s-named")
        .await
        .into_iter()
        .filter(|r| r.outcome == "dropped")
        .filter_map(|r| r.item_id)
        .collect();
    assert_eq!(
        sorted(dropped),
        sorted(vec![f.cross.clone(), f.glob.clone()])
    );
}

/// `gate.related = "all"` and `gate.log = false` (the rollback switches, set from the
/// environment with no file edited): the related list of before A1, and nothing logged.
#[tokio::test(flavor = "multi_thread")]
async fn the_rollback_switches_give_the_unfenced_list_and_no_log() {
    let f = fx(&[("ALICE_GATE_RELATED", "all"), ("ALICE_GATE_LOG", "false")]).await;
    let alpha = f.alpha.clone();
    let r = f
        .svc
        .recall_for(f.recall_req(Some(&alpha), None), &aud("s-all"))
        .await
        .unwrap();
    let text = r.text.clone().unwrap();
    assert_eq!(
        sorted(Fx::related_in(&text)),
        sorted(vec![
            f.same.clone(),
            f.cross.clone(),
            f.glob.clone(),
            f.linked.clone()
        ]),
        "{text}"
    );
    f.svc
        .context_for(ContextRequest::default(), &aud("s-all"))
        .await
        .unwrap();
    assert!(f.rows("s-all").await.is_empty());
    assert_eq!(f.svc.gate_log_status().written, 0);
}

/// A log write that fails (the table is gone) changes no answer; it is counted, and `alice
/// doctor` warns.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_log_write_leaves_the_answer_identical() {
    let f = fx(&[]).await;
    let alpha = f.alpha.clone();
    let before = f
        .svc
        .recall_for(f.recall_req(Some(&alpha), None), &aud("s-ok"))
        .await
        .unwrap();
    let ctx_before = f
        .svc
        .context_for(
            ContextRequest {
                cwd: Some(alpha.clone()),
                ..Default::default()
            },
            &aud("s-ok"),
        )
        .await
        .unwrap();
    f.svc.flush_gate_log().await.unwrap();
    assert!(f.svc.gate_log_status().written > 0);
    assert!(alice_daemon::doctor::gate_log_check(&f.svc.gate_log_status()).is_none());

    let c = rusqlite::Connection::open(f.svc.home().db()).unwrap();
    c.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
    c.execute("DROP TABLE gate_log", []).unwrap();
    let after = f
        .svc
        .recall_for(f.recall_req(Some(&alpha), None), &aud("s-fail"))
        .await
        .unwrap();
    let ctx_after = f
        .svc
        .context_for(
            ContextRequest {
                cwd: Some(alpha.clone()),
                ..Default::default()
            },
            &aud("s-fail"),
        )
        .await
        .unwrap();
    assert_eq!(after.text, before.text, "byte-identical recall");
    assert_eq!(ctx_after.text, ctx_before.text, "byte-identical context");
    f.svc.flush_gate_log().await.unwrap();
    let st = f.svc.gate_log_status();
    assert!(st.failed > 0, "{st:?}");
    assert!(
        st.last_error.as_deref().unwrap().contains("gate_log"),
        "{st:?}"
    );
    let check = alice_daemon::doctor::gate_log_check(&st).expect("a warning");
    let checks = alice_daemon::doctor::daemon_checks(&f.svc).await.unwrap();
    let warn = checks
        .iter()
        .find(|c| c.name == check.name)
        .expect("doctor reports the read log");
    assert_eq!(warn.status, alice_daemon::doctor::CheckStatus::Warn);
    // Writes go on (the writer is not stuck on the read log).
    f.svc
        .remember(RememberRequest {
            content: "written after the read log failed".into(),
            ..Default::default()
        })
        .await
        .unwrap();
}

/// Alice's own reads (the plain service calls, the team link) are not logged; `alice gate log`
/// filters by session, client and date.
#[tokio::test(flavor = "multi_thread")]
async fn internal_reads_are_not_logged_and_the_log_filters() {
    let f = fx(&[]).await;
    let alpha = f.alpha.clone();
    f.svc
        .recall(f.recall_req(Some(&alpha), None))
        .await
        .unwrap();
    f.svc.context(ContextRequest::default()).await.unwrap();
    f.svc.flush_gate_log().await.unwrap();
    assert!(
        f.svc
            .gate_log(GateLogQuery::default())
            .await
            .unwrap()
            .is_empty()
    );
    let mut other = aud("s-b");
    other.client = Some("codex".into());
    f.svc
        .recall_for(f.recall_req(Some(&alpha), None), &aud("s-a"))
        .await
        .unwrap();
    f.svc
        .recall_for(f.recall_req(Some(&alpha), None), &other)
        .await
        .unwrap();
    let by_client = f
        .svc
        .gate_log(GateLogQuery {
            client: Some("codex".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(!by_client.is_empty());
    assert!(
        by_client
            .iter()
            .all(|r| r.session.as_deref() == Some("s-b"))
    );
    let all = f.svc.gate_log(GateLogQuery::default()).await.unwrap();
    assert_eq!(all.len(), by_client.len() * 2);
    let future = f
        .svc
        .gate_log(GateLogQuery {
            since: Some("2999-01-01".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(future.is_empty());
    let limited = f
        .svc
        .gate_log(GateLogQuery {
            limit: Some(2),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(limited.len(), 2);
    drop(f.d);
}

struct Srv {
    f: Fx,
    port: u16,
    token: String,
    http: reqwest::Client,
}

impl Srv {
    async fn start() -> Srv {
        alice_daemon::install_tls();
        // `mempalace_*` (P10) answers only when it is on.
        let f = fx(&[("ALICE_COMPAT_MEMPALACE", "true")]).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "t".repeat(64);
        let app = alice_daemon::http::router(
            f.svc.clone(),
            token.clone(),
            port,
            CancellationToken::new(),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Srv {
            f,
            port,
            token,
            http: reqwest::Client::new(),
        }
    }

    fn req(&self, m: reqwest::Method, p: &str, session: &str) -> reqwest::RequestBuilder {
        self.http
            .request(m, format!("http://127.0.0.1:{}{p}", self.port))
            .bearer_auth(&self.token)
            .header("x-alice-session", session)
    }
}

/// Every HTTP route that gives stored content writes its row, with the path code
/// `gate::HTTP_ROUTES` names, the channel the caller declares (`http`, P13, when none) and
/// the declared audience.
#[tokio::test(flavor = "multi_thread")]
async fn every_logged_route_writes_its_row() {
    let s = Srv::start().await;
    let f = &s.f;
    let post = reqwest::Method::POST;
    let get = reqwest::Method::GET;
    let calls: Vec<(&str, reqwest::RequestBuilder)> = vec![
        (
            "/api/v1/recall",
            s.req(post.clone(), "/api/v1/recall", "r-recall")
                .json(&serde_json::json!({"query": "zebrafish", "cwd": f.alpha})),
        ),
        (
            "/api/v1/context",
            s.req(post.clone(), "/api/v1/context", "r-context")
                .json(&serde_json::json!({"cwd": f.alpha})),
        ),
        (
            "/api/v1/capture/briefing",
            s.req(
                get.clone(),
                &format!(
                    "/api/v1/capture/briefing?source=startup&cwd={}",
                    url::form_urlencoded::byte_serialize(f.alpha.as_bytes()).collect::<String>()
                ),
                "r-briefing",
            )
            .header("x-alice-channel", "hook"),
        ),
        (
            "/api/v1/get",
            s.req(post.clone(), "/api/v1/get", "r-get")
                .json(&serde_json::json!({"ids": [f.hit]})),
        ),
        (
            "/api/v1/facts/query",
            s.req(post.clone(), "/api/v1/facts/query", "r-facts")
                .json(&serde_json::json!({"entity": "config"})),
        ),
        (
            "/api/v1/update",
            s.req(post.clone(), "/api/v1/update", "r-update")
                .json(&serde_json::json!({"id": f.same, "action": "edit", "importance": 4})),
        ),
        (
            "/api/v1/reviews",
            s.req(get.clone(), "/api/v1/reviews", "r-reviews"),
        ),
        (
            "/api/v1/stats",
            s.req(get.clone(), "/api/v1/stats", "r-stats"),
        ),
        (
            "/api/v1/projects",
            s.req(get.clone(), "/api/v1/projects", "r-projects"),
        ),
        (
            "/api/v1/projects/links",
            s.req(get.clone(), "/api/v1/projects/links", "r-plinks"),
        ),
        (
            "/api/v1/entities",
            s.req(get.clone(), "/api/v1/entities", "r-entities"),
        ),
        (
            "/api/v1/graph",
            s.req(
                get.clone(),
                &format!("/api/v1/graph?node={}", f.hit),
                "r-graph",
            ),
        ),
        (
            "/api/v1/team/memories",
            s.req(get.clone(), "/api/v1/team/memories", "r-team"),
        ),
        (
            "/api/v1/compat/call",
            s.req(post.clone(), "/api/v1/compat/call", "r-compat")
                .json(&serde_json::json!({"tool": "mempalace_status", "arguments": {}})),
        ),
        (
            "/api/v1/events",
            s.req(get.clone(), "/api/v1/events", "r-events")
                .header("x-alice-channel", "cli"),
        ),
        (
            "/api/v1/memories",
            s.req(get.clone(), "/api/v1/memories?status=all", "r-list"),
        ),
        (
            "/api/v1/memories/export",
            s.req(
                get.clone(),
                "/api/v1/memories/export?format=markdown",
                "r-export",
            ),
        ),
    ];
    let mut covered = std::collections::BTreeSet::new();
    for (route, rb) in calls {
        let r = rb.send().await.unwrap();
        assert!(r.status().is_success(), "{route}: {}", r.status());
        let _ = r.bytes().await.unwrap();
        covered.insert(route);
    }
    // The event stream: a change sent while it is open is logged as it goes.
    let mut stream = s
        .req(get.clone(), "/api/v1/events/stream", "r-stream")
        .send()
        .await
        .unwrap();
    f.svc
        .remember(RememberRequest {
            content: "a change for the stream".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut buf = String::new();
    while !buf.contains("\"type\":\"event\"") {
        let chunk = tokio::time::timeout(std::time::Duration::from_secs(5), stream.chunk())
            .await
            .expect("an event within 5 s")
            .unwrap()
            .expect("open");
        buf.push_str(&String::from_utf8_lossy(&chunk));
    }
    drop(stream);
    covered.insert("/api/v1/events/stream");

    let expect = |route: &str| -> (String, &'static str) {
        let path = HTTP_ROUTES
            .iter()
            .find(|(r, _)| *r == route)
            .and_then(|(_, p)| *p)
            .unwrap();
        let channel = match route {
            "/api/v1/capture/briefing" => Channel::Hook,
            "/api/v1/events" => Channel::Cli,
            _ => Channel::Http,
        };
        (path.code(channel).to_string(), channel.as_str())
    };
    for (route, session) in [
        ("/api/v1/recall", "r-recall"),
        ("/api/v1/context", "r-context"),
        ("/api/v1/capture/briefing", "r-briefing"),
        ("/api/v1/get", "r-get"),
        ("/api/v1/facts/query", "r-facts"),
        ("/api/v1/update", "r-update"),
        ("/api/v1/reviews", "r-reviews"),
        ("/api/v1/stats", "r-stats"),
        ("/api/v1/projects", "r-projects"),
        ("/api/v1/projects/links", "r-plinks"),
        ("/api/v1/entities", "r-entities"),
        ("/api/v1/graph", "r-graph"),
        ("/api/v1/team/memories", "r-team"),
        ("/api/v1/compat/call", "r-compat"),
        ("/api/v1/events", "r-events"),
        ("/api/v1/events/stream", "r-stream"),
        ("/api/v1/memories", "r-list"),
        ("/api/v1/memories/export", "r-export"),
    ] {
        let rows = f.rows(session).await;
        let (code, channel) = expect(route);
        assert!(!rows.is_empty(), "{route}: no row");
        assert!(
            rows.iter().any(|r| r.path == code && r.channel == channel),
            "{route}: want {code} on {channel}, got {rows:?}"
        );
    }
    // P3 for recall's memory, P13 for history asked over plain HTTP, P12 over the CLI.
    assert_eq!(expect("/api/v1/events").0, "P12");
    assert_eq!(expect("/api/v1/events/stream").0, "P13");
    // Every logged route was called, except a review item and its resolution, which need a
    // review to exist (their handlers record through the same `record_json` as the list; the
    // A2 sweep calls both with a real one).
    for (route, path) in HTTP_ROUTES {
        if path.is_some()
            && *route != "/api/v1/reviews/{id}"
            && *route != "/api/v1/reviews/{id}/resolve"
        {
            assert!(covered.contains(route), "{route} not exercised");
        }
    }
}

#[derive(Clone)]
struct Agent;
impl ClientHandler for Agent {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("guard-agent", "1.0"),
        )
    }
}

/// Over MCP, the tool's rows carry the client's own name and the declared headers; a resource
/// read is on the `resource` channel (P11).
#[tokio::test(flavor = "multi_thread")]
async fn mcp_tools_and_resources_are_logged() {
    let s = Srv::start().await;
    let cfg =
        StreamableHttpClientTransportConfig::with_uri(format!("http://127.0.0.1:{}/mcp", s.port))
            .auth_header(s.token.clone())
            .custom_headers(
                [
                    (
                        axum::http::HeaderName::from_static("x-alice-session"),
                        axum::http::HeaderValue::from_static("m-1"),
                    ),
                    (
                        axum::http::HeaderName::from_static("x-alice-cli"),
                        axum::http::HeaderValue::from_static("codex"),
                    ),
                ]
                .into_iter()
                .collect(),
            );
    let client = Agent
        .serve(StreamableHttpClientTransport::from_config(cfg))
        .await
        .unwrap();
    let mut args = serde_json::Map::new();
    args.insert("query".into(), "zebrafish".into());
    client
        .call_tool(CallToolRequestParams::new("recall").with_arguments(args))
        .await
        .unwrap();
    let mut args = serde_json::Map::new();
    args.insert("ids".into(), serde_json::json!([s.f.hit]));
    client
        .call_tool(CallToolRequestParams::new("get_memory").with_arguments(args))
        .await
        .unwrap();
    client
        .read_resource(ReadResourceRequestParams::new(format!(
            "memory://m/{}",
            s.f.hit
        )))
        .await
        .unwrap();
    client
        .read_resource(ReadResourceRequestParams::new("memory://context"))
        .await
        .unwrap();
    let rows = s.f.rows("m-1").await;
    assert!(
        rows.iter().all(
            |r| r.client.as_deref() == Some("guard-agent") && r.cli.as_deref() == Some("codex")
        )
    );
    let has =
        |path: &str, channel: &str| rows.iter().any(|r| r.path == path && r.channel == channel);
    assert!(has("P3", "mcp"), "{rows:?}");
    assert!(has("P6", "mcp"), "{rows:?}");
    assert!(has("P6", "resource"), "{rows:?}");
    assert!(has("P1", "resource"), "{rows:?}");
    client.cancel().await.unwrap();
}

/// Review T-5, nit 7: when the read log's table cannot be made at open (a full disk; here a
/// view holds its name), the daemon still starts and answers, the log is off, and `alice
/// doctor` says why.
#[tokio::test(flavor = "multi_thread")]
async fn the_daemon_starts_and_answers_when_the_log_table_cannot_be_made() {
    let d = tempfile::tempdir().unwrap();
    let home = AliceHome::new(d.path().join("home"));
    std::fs::create_dir_all(home.root()).unwrap();
    {
        let c = alice_core::store::open_writer(&home.db()).unwrap();
        c.execute_batch("DROP TABLE gate_log; CREATE VIEW gate_log AS SELECT 1 AS seq;")
            .unwrap();
    }
    let svc = Service::start(
        home,
        &|| Ok(Arc::new(FakeEmbedder::new(384)) as Arc<dyn Embedder>),
        ServiceOptions::default(),
    )
    .unwrap();
    svc.remember(RememberRequest {
        content: "the daemon still answers".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    let r = svc
        .recall_for(
            RecallRequest {
                query: "daemon answers".into(),
                ..Default::default()
            },
            &aud("s-off"),
        )
        .await
        .unwrap();
    assert!(r.text.clone().unwrap().contains("still answers"));
    let st = svc.gate_log_status();
    assert!(st.off.as_deref().unwrap().contains("gate_log"), "{st:?}");
    assert_eq!(st.written + st.failed, 0, "nothing was tried");
    let checks = alice_daemon::doctor::daemon_checks(&svc).await.unwrap();
    let c = checks
        .iter()
        .find(|c| c.name == "read log")
        .expect("doctor says so");
    assert!(c.detail.starts_with("off:"), "{}", c.detail);
}
