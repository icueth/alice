use alice_core::api::*;
use alice_core::embed::{Embedder, FakeEmbedder};
use alice_core::store::sources::{ChunkInput, SourceInput};
use alice_daemon::http::router;
use alice_daemon::paths::AliceHome;
use alice_daemon::service::{Service, ServiceOptions};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// A daemon's HTTP API on a free port with a throwaway home. This is the one definition of the
/// helpers: later tests (settings, reviews, doctor) use them by these names and add none.
struct Srv {
    _d: tempfile::TempDir,
    #[allow(dead_code)] // read by later tasks' tests
    home: AliceHome,
    #[allow(dead_code)]
    svc: Arc<Service>,
    port: u16,
    token: String,
    shutdown: CancellationToken,
    http: reqwest::Client,
}

#[allow(dead_code)] // not every helper is used by every task's tests
impl Srv {
    async fn start() -> Srv {
        Self::start_with(ServiceOptions::default()).await
    }
    /// `start()` with chosen service options (settings, transports, a short health tick).
    async fn start_with(mut opts: ServiceOptions) -> Srv {
        alice_daemon::install_tls();
        // No `ALICE_*` variable of the developer's shell reaches the settings under test.
        opts.settings_env.get_or_insert_with(Vec::new);
        let d = tempfile::tempdir().unwrap();
        let home = AliceHome::new(d.path().to_path_buf());
        let svc = Service::start(
            home.clone(),
            &|| Ok(Arc::new(FakeEmbedder::new(384)) as Arc<dyn Embedder>),
            opts,
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "t".repeat(64);
        let shutdown = CancellationToken::new();
        let app = router(svc.clone(), token.clone(), port, shutdown.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Srv {
            _d: d,
            home,
            svc,
            port,
            token,
            shutdown,
            http: reqwest::Client::new(),
        }
    }
    fn url(&self, p: &str) -> String {
        format!("http://127.0.0.1:{}{p}", self.port)
    }
    /// An authorised request with any method; the helpers below are shorthands.
    fn req(&self, method: reqwest::Method, p: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, self.url(p))
            .bearer_auth(&self.token)
    }
    async fn post<T: serde::Serialize>(&self, p: &str, body: &T) -> reqwest::Response {
        self.req(reqwest::Method::POST, p)
            .json(body)
            .send()
            .await
            .unwrap()
    }
    async fn get(&self, p: &str) -> reqwest::Response {
        self.req(reqwest::Method::GET, p).send().await.unwrap()
    }
    async fn patch<T: serde::Serialize>(&self, p: &str, body: &T) -> reqwest::Response {
        self.req(reqwest::Method::PATCH, p)
            .json(body)
            .send()
            .await
            .unwrap()
    }
    async fn put<T: serde::Serialize>(&self, p: &str, body: &T) -> reqwest::Response {
        self.req(reqwest::Method::PUT, p)
            .json(body)
            .send()
            .await
            .unwrap()
    }
    async fn delete(&self, p: &str) -> reqwest::Response {
        self.req(reqwest::Method::DELETE, p).send().await.unwrap()
    }
    /// GET that must succeed, decoded.
    async fn get_json<R: serde::de::DeserializeOwned>(&self, p: &str) -> R {
        ok_json(self.get(p).await).await
    }
    /// POST that must succeed, decoded.
    async fn post_json<R: serde::de::DeserializeOwned, T: serde::Serialize>(
        &self,
        p: &str,
        body: &T,
    ) -> R {
        ok_json(self.post(p, body).await).await
    }
}

/// The body of a 2xx response, decoded; any other status fails the test, showing the body.
async fn ok_json<R: serde::de::DeserializeOwned>(r: reqwest::Response) -> R {
    let status = r.status();
    let text = r.text().await.unwrap();
    assert!(status.is_success(), "{status}: {text}");
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"))
}

/// The next SSE message's JSON (its `data:` line) within 5 s; keep-alive comments are skipped.
async fn next_item(stream: &mut reqwest::Response, buf: &mut String) -> serde_json::Value {
    loop {
        if let Some(end) = buf.find("\n\n") {
            let msg: String = buf.drain(..end + 2).collect();
            if let Some(data) = msg.lines().find_map(|l| l.strip_prefix("data:")) {
                return serde_json::from_str(data.trim()).unwrap();
            }
            continue;
        }
        let chunk = tokio::time::timeout(std::time::Duration::from_secs(5), stream.chunk())
            .await
            .expect("an SSE message within 5 s")
            .unwrap()
            .expect("the stream is open");
        buf.push_str(&String::from_utf8_lossy(&chunk));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn events_list_undo_and_stream() {
    let s = Srv::start().await;
    let mut stream = s.get("/api/v1/events/stream").await;
    assert_eq!(stream.status(), 200);
    assert_eq!(
        stream.headers()["content-type"].to_str().unwrap(),
        "text/event-stream"
    );
    let mut buf = String::new();
    assert_eq!(
        next_item(&mut stream, &mut buf).await["type"],
        "health",
        "the stream opens with the health"
    );
    let r: RememberResponse = s
        .post_json(
            "/api/v1/remember",
            &serde_json::json!({"content": "stream me"}),
        )
        .await;
    let id = r.id.unwrap();
    let item = loop {
        let v = next_item(&mut stream, &mut buf).await;
        if v["type"] == "event" {
            break v;
        }
    };
    assert_eq!(item["event"]["target_id"], id.as_str(), "{item}");
    assert_eq!(item["event"]["actor"], "user", "{item}");
    let evs: Vec<EventRow> = s.get_json(&format!("/api/v1/events?target_id={id}")).await;
    assert_eq!(evs[0].action, "memory.create");
    let u: UndoResponse = s
        .post_json("/api/v1/undo", &serde_json::json!({"event_id": evs[0].id}))
        .await;
    assert!(u.undone, "{}", u.message);
    assert_eq!(u.reverted, vec![evs[0].id.clone()]);
    let again = s
        .post("/api/v1/undo", &serde_json::json!({"event_id": evs[0].id}))
        .await;
    assert_eq!(again.status(), 400);
    let again: serde_json::Value = again.json().await.unwrap();
    assert_eq!(again["kind"], "invalid");
    assert!(again["error"].as_str().unwrap().contains("already undone"));
    // The undo itself is pushed: what it reverted and its marker.
    let mut pushed = Vec::new();
    while pushed.len() < 2 {
        let v = next_item(&mut stream, &mut buf).await;
        if v["type"] == "event" {
            pushed.push(v["event"]["action"].as_str().unwrap().to_string());
        }
    }
    assert_eq!(pushed, ["undo:memory.create", "undo"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_stream_sends_health_again_only_when_it_changes() {
    let s = Srv::start_with(ServiceOptions {
        health_tick: std::time::Duration::from_millis(100),
        ..Default::default()
    })
    .await;
    let mut stream = s.get("/api/v1/events/stream").await;
    let mut buf = String::new();
    // The stream opens with the health; start-up may still flip `index_ready` once.
    let mut first = next_item(&mut stream, &mut buf).await;
    assert_eq!(first["type"], "health");
    while first["health"]["index_ready"] != true {
        first = next_item(&mut stream, &mut buf).await;
    }
    assert_eq!(first["health"]["memories"], 0);
    // Nothing changes now: several ticks pass without another health item.
    let quiet = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        next_item(&mut stream, &mut buf),
    )
    .await;
    assert!(quiet.is_err(), "unchanged health was sent again: {quiet:?}");
    let _: RememberResponse = s
        .post_json(
            "/api/v1/remember",
            &serde_json::json!({"content": "health moves"}),
        )
        .await;
    let changed = loop {
        let v = next_item(&mut stream, &mut buf).await;
        if v["type"] == "health" && v["health"]["memories"] == 1 {
            break v;
        }
    };
    assert_eq!(changed["health"]["memories"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn update_returns_its_event_id() {
    let s = Srv::start().await;
    let r: RememberResponse = s
        .post_json(
            "/api/v1/remember",
            &serde_json::json!({"content": "archive me"}),
        )
        .await;
    let id = r.id.unwrap();
    let full: MemoryFull = s
        .post_json(
            "/api/v1/update",
            &serde_json::json!({"id": id, "action": "archive"}),
        )
        .await;
    let ev = full.event_id.expect("update answers with its event id");
    let evs: Vec<EventRow> = s.get_json(&format!("/api/v1/events?target_id={id}")).await;
    assert_eq!(
        (evs[0].id.as_str(), evs[0].action.as_str()),
        (ev.as_str(), "memory.archive")
    );
    let get: serde_json::Value = s
        .post_json("/api/v1/get", &serde_json::json!({"ids": [id]}))
        .await;
    assert!(
        get["memories"][0].get("event_id").is_none(),
        "only update responses carry it"
    );
}

/// `move` over HTTP: the memory leaves its project for a placeholder that is created on the way,
/// recall in the new project finds it and the old one no longer does, and undo reverses both.
#[tokio::test(flavor = "multi_thread")]
async fn update_move_relocates_a_memory_and_undo_reverses_it() {
    let s = Srv::start().await;
    let r: RememberResponse = s
        .post_json(
            "/api/v1/remember",
            &serde_json::json!({"content": "zebrafish husbandry notes", "project": "global"}),
        )
        .await;
    let id = r.id.unwrap();
    let recall = |project: &'static str| {
        let s = &s;
        async move {
            let r: serde_json::Value = s
                .post_json(
                    "/api/v1/recall",
                    &serde_json::json!({"query": "zebrafish", "project": project, "format": "json"}),
                )
                .await;
            r["results"].as_array().map_or(0, Vec::len)
        }
    };
    let moved: MemoryFull = s
        .post_json(
            "/api/v1/update",
            &serde_json::json!({"id": id, "action": "move", "project": "Lab Notes"}),
        )
        .await;
    assert_eq!(moved.memory.project, "lab-notes");
    let ev = moved.event_id.expect("a move is undoable");
    assert_eq!(recall("lab-notes").await, 1);
    assert_eq!(recall("global").await, 0);
    let _: serde_json::Value = s
        .post_json("/api/v1/undo", &serde_json::json!({"event_id": ev}))
        .await;
    assert_eq!(recall("global").await, 1);
    let projects: serde_json::Value = s.get_json("/api/v1/projects").await;
    assert!(
        !projects.to_string().contains("lab-notes"),
        "the empty placeholder is gone: {projects}"
    );
    let bad = s
        .post(
            "/api/v1/update",
            &serde_json::json!({"id": id, "action": "move"}),
        )
        .await;
    assert_eq!(bad.status(), 400);
    assert!(bad.text().await.unwrap().contains("needs project"));
}

/// `update` refuses what its action would otherwise drop without a word: other fields given
/// with `move`, and `project` given with any other action. Nothing changes.
#[tokio::test(flavor = "multi_thread")]
async fn update_refuses_fields_its_action_does_not_use() {
    let s = Srv::start().await;
    let r: RememberResponse = s
        .post_json(
            "/api/v1/remember",
            &serde_json::json!({"content": "okapi field notes", "project": "global"}),
        )
        .await;
    let id = r.id.unwrap();
    for (body, said) in [
        (
            serde_json::json!({"id": id, "action": "move", "project": "zoo", "title": "renamed"}),
            "title",
        ),
        (
            serde_json::json!({"id": id, "action": "move", "project": "zoo", "body": "new text", "importance": 5}),
            "body, importance",
        ),
        (
            serde_json::json!({"id": id, "action": "archive", "project": "zoo"}),
            "project",
        ),
        (
            serde_json::json!({"id": id, "action": "edit", "body": "changed", "project": "zoo"}),
            "project",
        ),
    ] {
        let r = s.post("/api/v1/update", &body).await;
        assert_eq!(r.status(), 400, "{body}");
        let text = r.text().await.unwrap();
        assert!(
            text.contains(said) && text.contains("move"),
            "{body}: {text}"
        );
    }
    let got: GetResponse = s
        .post_json("/api/v1/get", &serde_json::json!({"ids": [id]}))
        .await;
    let m = &got.memories[0].memory;
    assert_eq!(
        (m.project.as_str(), m.title.as_str(), m.body.as_str()),
        ("global", "okapi field notes", "okapi field notes")
    );
    assert_ne!(m.status.as_str(), "archived");
    assert_eq!(slugs(&s), ["global"], "no project was made");
}

/// Undo never overwrites a later change: the answer is a review item, not an error.
#[tokio::test(flavor = "multi_thread")]
async fn undo_after_a_later_change_answers_with_a_review_item() {
    let s = Srv::start().await;
    let r: RememberResponse = s
        .post_json(
            "/api/v1/remember",
            &serde_json::json!({"content": "first text"}),
        )
        .await;
    let id = r.id.unwrap();
    let edit = |body: &'static str| serde_json::json!({"id": id, "action": "edit", "body": body});
    let first: MemoryFull = s.post_json("/api/v1/update", &edit("second text")).await;
    let _: MemoryFull = s.post_json("/api/v1/update", &edit("third text")).await;
    let u: UndoResponse = s
        .post_json(
            "/api/v1/undo",
            &serde_json::json!({"event_id": first.event_id.unwrap()}),
        )
        .await;
    assert!(!u.undone && u.reverted.is_empty(), "{u:?}");
    let review = u.review_id.expect("a review item asks");
    assert!(
        u.message.contains(&review) && u.message.contains(&id),
        "{}",
        u.message
    );
    let got: GetResponse = s
        .post_json("/api/v1/get", &serde_json::json!({"ids": [id]}))
        .await;
    assert_eq!(got.memories[0].memory.body, "third text");
    let missing = s
        .post(
            "/api/v1/undo",
            &serde_json::json!({"event_id": "01K7NOSUCHEVENT00000000000"}),
        )
        .await;
    assert_eq!(missing.status(), 404);
}

/// History filters by actor and pages with `before`; a bad query says how to write one.
#[tokio::test(flavor = "multi_thread")]
async fn events_filter_page_and_explain_bad_queries() {
    let s = Srv::start().await;
    let mut ids = Vec::new();
    for i in 0..3 {
        let r: RememberResponse = s
            .post_json(
                "/api/v1/remember",
                &serde_json::json!({"content": format!("note {i}"), "author": {"agent": "codex"}}),
            )
            .await;
        ids.push(r.id.unwrap());
    }
    let mine: Vec<EventRow> = s.get_json("/api/v1/events?actor=agent%3Acodex").await;
    assert_eq!(mine.len(), 3);
    let users: Vec<EventRow> = s.get_json("/api/v1/events?actor=user").await;
    assert!(users.is_empty());
    let page: Vec<EventRow> = s
        .get_json(&format!("/api/v1/events?limit=1&before={}", mine[0].id))
        .await;
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].id, mine[1].id);
    for bad in [
        "/api/v1/events?limit=many",
        "/api/v1/events?before=01K7NOSUCHEVENT00000000000",
    ] {
        let r = s.get(bad).await;
        assert_eq!(r.status(), 400, "{bad}");
        let e: serde_json::Value = r.json().await.unwrap();
        assert_eq!(e["kind"], "invalid", "{e}");
    }
    let e: serde_json::Value = s
        .get("/api/v1/events?limit=many")
        .await
        .json()
        .await
        .unwrap();
    assert!(
        e["error"].as_str().unwrap().contains("/api/v1/events?"),
        "{e}"
    );
}

/// The stream sits behind the same guard as every route, and ends when the daemon stops so
/// a graceful shutdown never waits for a UI that stays connected.
#[tokio::test(flavor = "multi_thread")]
async fn the_stream_is_guarded_and_ends_on_shutdown() {
    let s = Srv::start().await;
    let r = s
        .http
        .get(s.url("/api/v1/events/stream"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let r = s
        .req(reqwest::Method::GET, "/api/v1/events/stream")
        .header("Origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let mut stream = s.get("/api/v1/events/stream").await;
    let mut buf = String::new();
    assert_eq!(next_item(&mut stream, &mut buf).await["type"], "health");
    s.shutdown.cancel();
    let end = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match stream.chunk().await {
                Ok(Some(_)) => continue,
                other => return other.map(|_| ()),
            }
        }
    })
    .await;
    assert!(
        matches!(end, Ok(Ok(()))),
        "the stream ends on shutdown: {end:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ping_is_public_everything_else_needs_the_token() {
    let s = Srv::start().await;
    let ping: serde_json::Value = s
        .http
        .get(s.url("/api/v1/ping"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ping["service"], "alice");
    assert!(ping["instance"].as_str().unwrap().len() == 26);
    assert_eq!(
        s.http
            .get(s.url("/api/v1/health"))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        s.http
            .get(s.url("/api/v1/health"))
            .bearer_auth("wrong")
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        s.http
            .get(s.url("/api/v1/health"))
            .bearer_auth(&s.token)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn host_and_origin_are_checked() {
    let s = Srv::start().await;
    let r = s
        .http
        .get(s.url("/api/v1/health"))
        .bearer_auth(&s.token)
        .header("Host", "evil.example:80")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let r = s
        .http
        .get(s.url("/api/v1/ping"))
        .header("Host", "evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let r = s
        .http
        .get(s.url("/api/v1/health"))
        .bearer_auth(&s.token)
        .header("Origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let r = s
        .http
        .get(s.url("/api/v1/health"))
        .bearer_auth(&s.token)
        .header("Origin", format!("http://127.0.0.1:{}", s.port))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let r = s
        .http
        .get(s.url("/api/v1/health"))
        .bearer_auth(&s.token)
        .header("Host", format!("localhost:{}", s.port))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "localhost:<port> is an allowed Host");
}

#[tokio::test(flavor = "multi_thread")]
async fn remember_recall_and_errors_over_http() {
    let s = Srv::start().await;
    let r: RememberResponse = s
        .post(
            "/api/v1/remember",
            &RememberRequest {
                content: "HTTP round trip works".into(),
                ..Default::default()
            },
        )
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(r.status, RememberStatus::New);
    let recall: RecallResponse = s
        .post(
            "/api/v1/recall",
            &RecallRequest {
                query: "round trip".into(),
                format: OutputFormat::Json,
                ..Default::default()
            },
        )
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(recall.results[0].id, r.id.unwrap());
    let bad = s
        .post(
            "/api/v1/remember",
            &RememberRequest {
                content: " ".into(),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(bad.status(), 400);
    let body: serde_json::Value = bad.json().await.unwrap();
    assert_eq!(body["kind"], "invalid");
    assert!(body["error"].as_str().unwrap().contains("empty"));
    let missing = s
        .post(
            "/api/v1/update",
            &serde_json::json!({"id": "NOPE", "action": "archive"}),
        )
        .await;
    assert_eq!(missing.status(), 404);
    let body: serde_json::Value = missing.json().await.unwrap();
    assert_eq!(body["kind"], "not_found");
}

/// Every documented route answers with the token (and a typed body where one is expected).
#[tokio::test(flavor = "multi_thread")]
async fn every_route_is_served() {
    let s = Srv::start().await;
    let saved: RememberResponse = s
        .post(
            "/api/v1/remember",
            &RememberRequest {
                content: "routes are wired".into(),
                ..Default::default()
            },
        )
        .await
        .json()
        .await
        .unwrap();
    let id = saved.id.unwrap();
    let health: Health = s
        .http
        .get(s.url("/api/v1/health"))
        .bearer_auth(&s.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health.memories, 1);
    let projects: serde_json::Value = s
        .http
        .get(s.url("/api/v1/projects"))
        .bearer_auth(&s.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(projects[0]["slug"], "global");
    let ctx: ContextResponse = s
        .post("/api/v1/context", &ContextRequest::default())
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(ctx.project, "global");
    let got: GetResponse = s
        .post(
            "/api/v1/get",
            &GetRequest {
                ids: vec![id.clone()],
                include_provenance: false,
            },
        )
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(got.memories[0].memory.id, id);
    let updated = s
        .post(
            "/api/v1/update",
            &serde_json::json!({"id": id, "action": "archive"}),
        )
        .await;
    assert_eq!(updated.status(), 200);
    let asserted = s
        .post(
            "/api/v1/facts/assert",
            &serde_json::json!({"subject": "alice", "predicate": "uses", "object": "axum"}),
        )
        .await;
    assert_eq!(asserted.status(), 200);
    let facts: FactsResponse = s
        .post(
            "/api/v1/facts/query",
            &serde_json::json!({"entity": "alice"}),
        )
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(facts.facts.len(), 1);
    let ingested: serde_json::Value = s
        .post(
            "/api/v1/ingest",
            &IngestRequest {
                source: SourceInput {
                    uri: "session-1".into(),
                    ..Default::default()
                },
                chunks: vec![ChunkInput {
                    ord: 0,
                    text: "raw transcript line".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(ingested["inserted"], 1);
    // The import routes: idle at first, a refusal names the fix, a dry run answers 202.
    let idle: alice_core::import::ImportStatus = s.get_json("/api/v1/import/status").await;
    assert_eq!(idle.state, alice_core::import::ImportState::Idle);
    let refused = s
        .post("/api/v1/import/mempalace", &serde_json::json!({}))
        .await;
    assert_eq!(refused.status(), 400);
    let e: serde_json::Value = refused.json().await.unwrap();
    assert!(e["error"].as_str().unwrap().contains("--palace"), "{e}");
    let palace = tempfile::tempdir().unwrap();
    alice_core::import::fixture::build_sqlite_exact(
        palace.path(),
        &[alice_core::import::fixture::DrawerSpec {
            id: "d1".into(),
            text: "a note".into(),
            meta: alice_core::import::palace::DrawerMeta {
                wing: "w".into(),
                room: "knowledge".into(),
                ..Default::default()
            },
        }],
    );
    let started = s
        .post(
            "/api/v1/import/mempalace",
            &serde_json::json!({"palace": palace.path(), "dry_run": true}),
        )
        .await;
    assert_eq!(started.status(), 202);
    let first: alice_core::import::ImportStatus = started.json().await.unwrap();
    assert!(first.job_id.is_some());
    let mut last = first;
    for _ in 0..200 {
        last = s.get_json("/api/v1/import/status").await;
        if last.state != alice_core::import::ImportState::Running {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(
        last.state,
        alice_core::import::ImportState::Done,
        "{:?}",
        last.error
    );
    assert_eq!(last.report.unwrap().tiers.knowledge, 1);
}

/// Both import routes sit behind the same guard as every other route.
#[tokio::test(flavor = "multi_thread")]
async fn import_routes_need_the_token_host_and_origin_guards() {
    let s = Srv::start().await;
    for (method, path) in [
        (reqwest::Method::POST, "/api/v1/import/mempalace"),
        (reqwest::Method::GET, "/api/v1/import/status"),
    ] {
        let call = |token: Option<&str>, host: Option<&str>, origin: Option<&str>| {
            let mut r = s
                .http
                .request(method.clone(), s.url(path))
                .json(&serde_json::json!({}));
            if let Some(t) = token {
                r = r.bearer_auth(t);
            }
            if let Some(h) = host {
                r = r.header("Host", h);
            }
            if let Some(o) = origin {
                r = r.header("Origin", o);
            }
            r.send()
        };
        let no_token = call(None, None, None).await.unwrap();
        assert_eq!(no_token.status(), 401, "{path}");
        let bad_host = call(Some(&s.token), Some("evil.example:80"), None)
            .await
            .unwrap();
        assert_eq!(bad_host.status(), 403, "{path}");
        let bad_origin = call(Some(&s.token), None, Some("https://evil.example"))
            .await
            .unwrap();
        assert_eq!(bad_origin.status(), 403, "{path}");
    }
    assert_eq!(
        s.svc.import_status().state,
        alice_core::import::ImportState::Idle,
        "a refused call starts nothing"
    );
}

/// The compatibility route answers 409 with the way to turn it on while `compat.mempalace` is
/// off, serves once it is on, and sits behind the same guard as every other route.
#[tokio::test(flavor = "multi_thread")]
async fn the_compat_route_refuses_while_compat_is_off_and_is_guarded() {
    let s = Srv::start().await;
    let call = serde_json::json!({"tool": "mempalace_list_wings", "arguments": {}});
    let off = s.post("/api/v1/compat/call", &call).await;
    assert_eq!(off.status(), 409);
    let e: serde_json::Value = off.json().await.unwrap();
    assert!(
        e["error"].as_str().unwrap().contains("compat.mempalace"),
        "{e}"
    );

    let mut changes = serde_json::Map::new();
    changes.insert("compat.mempalace".into(), serde_json::json!(true));
    s.svc.patch_settings(changes).unwrap();
    let on = s.post("/api/v1/compat/call", &call).await;
    assert_eq!(on.status(), 200);
    let v: serde_json::Value = on.json().await.unwrap();
    assert!(v["value"]["wings"].is_object(), "{v}");
    // An unsupported tool and a bad argument are normal answers, not HTTP errors.
    let r: serde_json::Value = s
        .post_json(
            "/api/v1/compat/call",
            &serde_json::json!({"tool": "mempalace_search", "arguments": {}}),
        )
        .await;
    assert_eq!(r["value"]["error"], "missing required argument: query");

    let path = "/api/v1/compat/call";
    let send = |token: Option<&str>, host: Option<&str>, origin: Option<&str>| {
        let mut r = s.http.post(s.url(path)).json(&call);
        if let Some(t) = token {
            r = r.bearer_auth(t);
        }
        if let Some(h) = host {
            r = r.header("Host", h);
        }
        if let Some(o) = origin {
            r = r.header("Origin", o);
        }
        r.send()
    };
    assert_eq!(send(None, None, None).await.unwrap().status(), 401);
    assert_eq!(
        send(Some(&s.token), Some("evil.example:80"), None)
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        send(Some(&s.token), None, Some("https://evil.example"))
            .await
            .unwrap()
            .status(),
        403
    );
}

/// Bodies the API cannot parse get the same JSON error shape as every other error.
#[tokio::test(flavor = "multi_thread")]
async fn unparseable_bodies_get_actionable_json_errors() {
    let s = Srv::start().await;
    for (body, content_type) in [
        ("{", "application/json"),
        ("{\"kind\": \"decision\"}", "application/json"),
        ("{\"content\": \"x\"}", "text/plain"),
    ] {
        let r = s
            .http
            .post(s.url("/api/v1/remember"))
            .bearer_auth(&s.token)
            .header("content-type", content_type)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "{body}");
        let e: serde_json::Value = r.json().await.unwrap();
        assert_eq!(e["kind"], "invalid", "{e}");
        assert!(e["error"].as_str().unwrap().contains("JSON"), "{e}");
    }
}

/// Guard refusals are JSON too and say what to do next.
#[tokio::test(flavor = "multi_thread")]
async fn guard_refusals_explain_themselves() {
    let s = Srv::start().await;
    let r = s.http.get(s.url("/api/v1/health")).send().await.unwrap();
    assert_eq!(r.status(), 401);
    assert_eq!(r.headers()["www-authenticate"], "Bearer");
    let e: serde_json::Value = r.json().await.unwrap();
    assert_eq!(e["kind"], "unauthorized");
    assert!(e["error"].as_str().unwrap().contains("token"), "{e}");
    let r = s
        .http
        .get(s.url("/api/v1/ping"))
        .header("Origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let e: serde_json::Value = r.json().await.unwrap();
    assert_eq!(e["kind"], "forbidden");
}

/// Task 15b: the served hook script carries its version on its third line, the first 12 hex
/// digits of the SHA-256 of the compiled-in text, so it changes exactly when the script does.
/// Everything else is the file as committed.
#[tokio::test(flavor = "multi_thread")]
async fn the_served_hook_script_carries_the_version_of_its_text() {
    use sha2::Digest;
    let s = Srv::start().await;
    let file = include_str!("../scripts/capture/hook.sh");
    let unstamped = "\n# alice-capture-version: unstamped\n";
    assert_eq!(file.matches(unstamped).count(), 1);
    let version = hex::encode(sha2::Sha256::digest(file.as_bytes()))[..12].to_string();
    let r = s
        .http
        .get(s.url("/api/v1/capture/hook.sh"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body = r.text().await.unwrap();
    let head: Vec<&str> = body.lines().take(3).collect();
    assert_eq!(head[0], "#!/bin/sh");
    assert!(head[1].starts_with("# alice-capture-hook"), "{}", head[1]);
    assert_eq!(head[2], format!("# alice-capture-version: {version}"));
    assert_eq!(
        body.replacen(
            &format!("\n# alice-capture-version: {version}\n"),
            unstamped,
            1
        ),
        file
    );
    assert_eq!(body, alice_daemon::http::capture_hook_text());
    assert!(body.ends_with("\nmain \"$@\"\n"));
}

/// SP2 §5.4: the tenant's capture scripts are public, like the ping (one pasted command fetches
/// them before any token is known), static, and behind the Host and Origin guard.
#[tokio::test(flavor = "multi_thread")]
async fn the_public_scripts_need_no_token_and_hold_no_secret() {
    let s = Srv::start().await;
    for (path, expected) in [
        (
            "/api/v1/capture/setup.sh",
            include_str!("../scripts/capture/setup.sh"),
        ),
        (
            "/api/v1/capture/hook.sh",
            alice_daemon::http::capture_hook_text(),
        ),
    ] {
        let r = s.http.get(s.url(path)).send().await.unwrap();
        assert_eq!(r.status(), 200, "{path} needs no token");
        assert_eq!(
            r.headers()["content-type"],
            "text/plain; charset=utf-8",
            "{path}"
        );
        assert_eq!(r.headers()["cache-control"], "no-store", "{path}");
        let body = r.text().await.unwrap();
        assert!(body.starts_with("#!/bin/sh\n"), "{path}");
        assert_eq!(body, expected, "{path} is the compiled-in script");
        // With a token it is the same text.
        let r = s.get(path).await;
        assert_eq!(r.status(), 200);
        assert_eq!(r.text().await.unwrap(), expected);
        // The Host and Origin guard still applies.
        let r = s
            .http
            .get(s.url(path))
            .header("Host", "evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403, "{path}");
        let r = s
            .http
            .get(s.url(path))
            .header("Origin", "https://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403, "{path}");
        // No secret: not the daemon's token, and not the developer's key when it is set
        // (the check `grep -c -F -- "$TYPESAFE_API_KEY"` makes, without printing the key).
        assert!(!body.contains(&s.token), "{path}");
        if let Ok(key) = std::env::var("TYPESAFE_API_KEY")
            && !key.is_empty()
        {
            assert!(!body.contains(&key), "{path}");
        }
    }
    // Only GET.
    let r = s
        .http
        .post(s.url("/api/v1/capture/setup.sh"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 405);
}

#[tokio::test(flavor = "multi_thread")]
async fn admin_shutdown_needs_the_token_and_cancels() {
    let s = Srv::start().await;
    let r = s
        .http
        .post(s.url("/api/v1/admin/shutdown"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    assert!(!s.shutdown.is_cancelled());
    let r = s
        .http
        .post(s.url("/api/v1/admin/shutdown"))
        .bearer_auth(&s.token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 202);
    assert!(s.shutdown.is_cancelled());
}

/// Review focus #3: the ping proves the daemon knows the token (HMAC over the caller's nonce)
/// without revealing it, so a process replaying a recorded instance id cannot pass for it.
#[tokio::test(flavor = "multi_thread")]
async fn ping_proves_knowledge_of_the_token() {
    use alice_daemon::discovery::{ping_proof, verify_ping_proof};
    use alice_daemon::http::PingResponse;
    let s = Srv::start().await;
    let nonce = "00112233445566778899aabbccddeeff";
    let ping: PingResponse = s
        .http
        .get(s.url(&format!("/api/v1/ping?nonce={nonce}")))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let proof = ping.proof.expect("a nonce gets a proof");
    assert_eq!(proof, ping_proof(&s.token, nonce, &ping.instance));
    assert!(verify_ping_proof(&s.token, nonce, &ping.instance, &proof));
    assert_ne!(proof, ping_proof("wrong-token", nonce, &ping.instance));
    assert!(!verify_ping_proof(
        "wrong-token",
        nonce,
        &ping.instance,
        &proof
    ));
    assert!(!proof.contains(&s.token));
    // Relay: an impostor on a stale port forwards the client's nonce here and answers with
    // the stale instance id from daemon.json plus this daemon's proof. It must not verify.
    assert!(!verify_ping_proof(
        &s.token,
        nonce,
        "01K7STALESTALESTALESTALEST",
        &proof
    ));

    // Nonce length boundaries: 16 and 64 hex characters are accepted.
    for n in ["0123456789abcdef".to_string(), "ab".repeat(32)] {
        let p: PingResponse = s
            .http
            .get(s.url(&format!("/api/v1/ping?nonce={n}")))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            verify_ping_proof(&s.token, &n, &p.instance, &p.proof.unwrap()),
            "nonce of {} chars",
            n.len()
        );
    }
    // Two nonces are ambiguous: refused.
    let r = s
        .http
        .get(s.url(
            "/api/v1/ping?nonce=00112233445566778899aabbccddeeff&nonce=ffeeddccbbaa99887766554433221100",
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400, "duplicate nonce");
    let e: serde_json::Value = r.json().await.unwrap();
    assert_eq!(e["kind"], "invalid", "{e}");

    let plain: serde_json::Value = s
        .http
        .get(s.url("/api/v1/ping"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(plain.get("proof").is_none(), "{plain}");

    for bad in [
        "0123456789abcde".to_string(), // 15 hex chars
        "0".repeat(65),
        "zz112233445566778899aabbccddeeff".to_string(),
        String::new(),
    ] {
        let r = s
            .http
            .get(s.url(&format!("/api/v1/ping?nonce={bad}")))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "nonce {bad:?}");
        let e: serde_json::Value = r.json().await.unwrap();
        assert_eq!(e["kind"], "invalid", "{e}");
        assert!(e["error"].as_str().unwrap().contains("nonce"), "{e}");
    }
}

/// DNS rebinding: a page on evil.example resolved to 127.0.0.1 sends its own Host and Origin.
#[tokio::test(flavor = "multi_thread")]
async fn dns_rebinding_shapes_are_refused() {
    let s = Srv::start().await;
    for path in ["/api/v1/ping", "/api/v1/health", "/api/v1/events/stream"] {
        let r = s
            .http
            .get(s.url(path))
            .bearer_auth(&s.token)
            .header("Host", format!("evil.example:{}", s.port))
            .header("Origin", format!("http://evil.example:{}", s.port))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403, "{path}");
        let r = s
            .http
            .get(s.url(path))
            .bearer_auth(&s.token)
            .header("Origin", format!("http://localhost:{}", s.port))
            .send()
            .await
            .unwrap();
        assert_eq!(
            r.status(),
            403,
            "only http://127.0.0.1:<port> is an allowed origin ({path})"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_token_prefix_or_extension_is_refused() {
    let s = Srv::start().await;
    for wrong in [
        s.token[..63].to_string(),
        format!("{}t", s.token),
        s.token[..1].to_string(),
    ] {
        let r = s
            .http
            .get(s.url("/api/v1/health"))
            .bearer_auth(&wrong)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401, "token of length {}", wrong.len());
    }
}

// ------------------------------------------------------------------ Task 6: the settings API

/// Options whose secret status ignores the machine's environment (a developer's own
/// `TYPESAFE_API_KEY` must not change what a test sees).
fn quiet() -> ServiceOptions {
    ServiceOptions {
        secret_env: Some(Arc::new(|_| None)),
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_api_round_trip_validation_schema_and_secrets() {
    let s = Srv::start_with(quiet()).await;
    let view: serde_json::Value = s.get_json("/api/v1/settings").await;
    assert_eq!(view["settings"]["judge"]["provider"], "heuristic");
    assert!(view["keys"].as_array().unwrap().len() >= 50);
    let schema: serde_json::Value = s.get_json("/api/v1/settings/schema").await;
    assert!(schema["properties"]["judge"].is_object());
    let ok: serde_json::Value = ok_json(
        s.patch(
            "/api/v1/settings",
            &serde_json::json!({"judge.review_threshold": 0.6}),
        )
        .await,
    )
    .await;
    assert_eq!(ok["view"]["settings"]["judge"]["review_threshold"], 0.6);
    assert_eq!(ok["changed"], serde_json::json!(["judge.review_threshold"]));
    let bad = s
        .patch(
            "/api/v1/settings",
            &serde_json::json!({"judge.review_threshold": 0.95}),
        )
        .await;
    assert_eq!(bad.status(), 400);
    let body: serde_json::Value = bad.json().await.unwrap();
    assert_eq!(body["kind"], "invalid");
    assert_eq!(body["errors"][0]["key"], "judge.review_threshold");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .starts_with("judge.review_threshold"),
        "{body}"
    );
    let put: serde_json::Value = ok_json(
        s.put(
            "/api/v1/secrets/jev_api_key",
            &serde_json::json!({"value": concat!("ts_", "secret_value_1234")}),
        )
        .await,
    )
    .await;
    assert_eq!(put["hint"], "••••1234");
    let view = s.get("/api/v1/settings").await.text().await.unwrap();
    assert!(
        !view.contains("ts_secret_value"),
        "the API never returns a secret"
    );
    assert!(view.contains("jev_api_key"), "its status is there");
    let unknown = s
        .put("/api/v1/secrets/github", &serde_json::json!({"value": "x"}))
        .await;
    assert_eq!(unknown.status(), 400);
    let gone = s.delete("/api/v1/secrets/jev_api_key").await;
    assert!(gone.status().is_success(), "{}", gone.status());
    let gone: serde_json::Value = gone.json().await.unwrap();
    assert_eq!(gone["deleted"], true);
    let view: serde_json::Value = s.get_json("/api/v1/settings").await;
    assert_eq!(view["secrets"]["jev_api_key"]["set"], false);
}

/// Every key is writable through the API with validation: an unknown key, a wrong type, a
/// read-only key and a body that is not an object are each a 400 that names the problem; a
/// `null` removes the key from config.toml.
#[tokio::test(flavor = "multi_thread")]
async fn patch_validates_every_shape_and_null_removes_a_key() {
    let s = Srv::start_with(quiet()).await;
    for (body, key) in [
        (serde_json::json!({"judge.nope": 1}), "judge.nope"),
        (
            serde_json::json!({"judge.review_threshold": "high"}),
            "judge.review_threshold",
        ),
        (
            serde_json::json!({"storage.data_dir": "/tmp"}),
            "storage.data_dir",
        ),
        (
            serde_json::json!({"search.relevance_floor": 7}),
            "search.relevance_floor",
        ),
    ] {
        let r = s.patch("/api/v1/settings", &body).await;
        assert_eq!(r.status(), 400, "{body}");
        let v: serde_json::Value = r.json().await.unwrap();
        assert_eq!(v["kind"], "invalid", "{v}");
        assert_eq!(v["errors"][0]["key"], key, "{v}");
    }
    // Not an object: the API's own error shape.
    let r = s
        .patch("/api/v1/settings", &serde_json::json!([1, 2]))
        .await;
    assert_eq!(r.status(), 400);
    assert_eq!(
        r.json::<serde_json::Value>().await.unwrap()["kind"],
        "invalid"
    );
    // Nothing above touched the settings or the file.
    assert!(!s.home.config_file().exists());
    // Set, then remove: back to the default, out of config.toml.
    let r: serde_json::Value = ok_json(
        s.patch(
            "/api/v1/settings",
            &serde_json::json!({"mcp.admin_tools": true}),
        )
        .await,
    )
    .await;
    assert_eq!(r["view"]["settings"]["mcp"]["admin_tools"], true);
    assert_eq!(r["view"]["sources"]["mcp.admin_tools"]["kind"], "file");
    assert!(
        std::fs::read_to_string(s.home.config_file())
            .unwrap()
            .contains("admin_tools = true")
    );
    let r: serde_json::Value = ok_json(
        s.patch(
            "/api/v1/settings",
            &serde_json::json!({"mcp.admin_tools": null}),
        )
        .await,
    )
    .await;
    assert_eq!(r["view"]["settings"]["mcp"]["admin_tools"], false);
    assert_eq!(r["view"]["sources"]["mcp.admin_tools"]["kind"], "default");
    assert!(
        !std::fs::read_to_string(s.home.config_file())
            .unwrap()
            .contains("admin_tools")
    );
    // Keys that need a restart say so.
    let r: serde_json::Value = ok_json(
        s.patch(
            "/api/v1/settings",
            &serde_json::json!({"server.port": 4545}),
        )
        .await,
    )
    .await;
    assert_eq!(r["restart_required"], serde_json::json!(["server.port"]));
    assert_eq!(
        r["view"]["restart_pending"],
        serde_json::json!(["server.port"])
    );
}

/// An invalid edit of config.toml leaves the previous settings in force; the error shows in
/// the settings view and in health, and a good edit clears it.
#[tokio::test(flavor = "multi_thread")]
async fn an_invalid_edit_shows_in_the_view_and_in_health() {
    let s = Srv::start_with(ServiceOptions {
        settings_poll: std::time::Duration::from_millis(50),
        ..quiet()
    })
    .await;
    let _: serde_json::Value = ok_json(
        s.patch(
            "/api/v1/settings",
            &serde_json::json!({"judge.review_threshold": 0.6}),
        )
        .await,
    )
    .await;
    std::fs::write(
        s.home.config_file(),
        "[judge]\nreview_threshold = 0.9\nauto_apply_threshold = 0.6\n",
    )
    .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let view = loop {
        let v: serde_json::Value = s.get_json("/api/v1/settings").await;
        if !v["errors"].as_array().unwrap().is_empty() {
            break v;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the watcher never showed the invalid edit: {v}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    };
    assert_eq!(view["errors"][0]["key"], "judge.review_threshold");
    assert_eq!(
        view["settings"]["judge"]["review_threshold"], 0.6,
        "the previous settings stay in force"
    );
    let health: serde_json::Value = s.get_json("/api/v1/health").await;
    assert_eq!(
        health["settings_errors"][0]["key"],
        "judge.review_threshold"
    );
    assert!(health.get("config_degraded").is_none(), "{health}");
    std::fs::write(s.home.config_file(), "[judge]\nreview_threshold = 0.7\n").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let v: serde_json::Value = s.get_json("/api/v1/settings").await;
        if v["errors"].as_array().unwrap().is_empty() {
            assert_eq!(v["settings"]["judge"]["review_threshold"], 0.7);
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the watcher never cleared the error after the good edit: {v}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let health: serde_json::Value = s.get_json("/api/v1/health").await;
    assert!(health.get("settings_errors").is_none(), "{health}");
}

/// A change pushes a `settings` item on the event stream.
#[tokio::test(flavor = "multi_thread")]
async fn a_settings_change_is_pushed_on_the_stream() {
    let s = Srv::start_with(quiet()).await;
    let mut stream = s.get("/api/v1/events/stream").await;
    let mut buf = String::new();
    assert_eq!(next_item(&mut stream, &mut buf).await["type"], "health");
    let _: serde_json::Value = ok_json(
        s.patch(
            "/api/v1/settings",
            &serde_json::json!({"search.relevance_floor": 0.75}),
        )
        .await,
    )
    .await;
    let item = loop {
        let v = next_item(&mut stream, &mut buf).await;
        if v["type"] == "settings" {
            break v;
        }
    };
    assert_eq!(
        item["changed"],
        serde_json::json!(["search.relevance_floor"])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_provider_test_and_secret_errors_speak_plainly() {
    let s = Srv::start_with(quiet()).await;
    let r: serde_json::Value = ok_json(
        s.post("/api/v1/settings/test/embedding", &serde_json::json!({}))
            .await,
    )
    .await;
    assert_eq!(r["ok"], true, "{r}");
    assert!(r["latency_ms"].is_u64());
    let r: serde_json::Value = ok_json(
        s.post("/api/v1/settings/test/judge", &serde_json::json!({}))
            .await,
    )
    .await;
    assert_eq!(r["ok"], true, "{r}");
    let r = s
        .post("/api/v1/settings/test/dropbox", &serde_json::json!({}))
        .await;
    assert_eq!(r.status(), 400);
    let v: serde_json::Value = r.json().await.unwrap();
    assert!(
        v["error"].as_str().unwrap().contains("judge or embedding"),
        "{v}"
    );
    // A secret that is not one line is refused, and the refusal never repeats it.
    let marker = "ZQXMARKER-line-one\nline-two";
    let r = s
        .put(
            "/api/v1/secrets/embedding_api_key",
            &serde_json::json!({"value": marker}),
        )
        .await;
    assert_eq!(r.status(), 400);
    let text = r.text().await.unwrap();
    assert!(!text.contains("ZQXMARKER"), "{text}");
    // A value of the wrong type is refused without quoting it either.
    let r = s
        .put(
            "/api/v1/secrets/embedding_api_key",
            &serde_json::json!({"value": 9_876_543_210_u64}),
        )
        .await;
    assert_eq!(r.status(), 400);
    assert!(!r.text().await.unwrap().contains("9876543210"));
    // Wrong body shape: the API's error body.
    let r = s
        .put(
            "/api/v1/secrets/embedding_api_key",
            &serde_json::json!({"key": "x"}),
        )
        .await;
    assert_eq!(r.status(), 400);
    assert_eq!(
        r.json::<serde_json::Value>().await.unwrap()["kind"],
        "invalid"
    );
}

/// The new routes sit behind the same token, Host and Origin guard as the rest.
#[tokio::test(flavor = "multi_thread")]
async fn the_settings_routes_are_guarded() {
    let s = Srv::start_with(quiet()).await;
    let routes: [(reqwest::Method, &str); 24] = [
        (reqwest::Method::GET, "/api/v1/memories"),
        (reqwest::Method::POST, "/api/v1/memories/bulk"),
        (reqwest::Method::GET, "/api/v1/memories/export"),
        (reqwest::Method::GET, "/api/v1/reviews"),
        (reqwest::Method::GET, "/api/v1/reviews/counts"),
        (reqwest::Method::POST, "/api/v1/reviews/dismiss"),
        (reqwest::Method::GET, "/api/v1/reviews/X"),
        (reqwest::Method::POST, "/api/v1/reviews/X/resolve"),
        (reqwest::Method::POST, "/api/v1/memories/merge"),
        (reqwest::Method::GET, "/api/v1/stats"),
        (reqwest::Method::GET, "/api/v1/backups"),
        (reqwest::Method::POST, "/api/v1/backups"),
        (reqwest::Method::GET, "/api/v1/maintenance"),
        (reqwest::Method::POST, "/api/v1/maintenance/run"),
        (reqwest::Method::GET, "/api/v1/settings"),
        (reqwest::Method::PATCH, "/api/v1/settings"),
        (reqwest::Method::GET, "/api/v1/settings/schema"),
        (reqwest::Method::POST, "/api/v1/settings/test/judge"),
        (reqwest::Method::PUT, "/api/v1/secrets/jev_api_key"),
        (reqwest::Method::DELETE, "/api/v1/secrets/jev_api_key"),
        (reqwest::Method::POST, "/api/v1/settings/test/embedding"),
        (reqwest::Method::GET, "/api/v1/settings/flags"),
        (reqwest::Method::GET, "/api/v1/doctor"),
        (reqwest::Method::POST, "/api/v1/admin/token/rotate"),
    ];
    for (method, path) in routes {
        let anon = s
            .http
            .request(method.clone(), s.url(path))
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(anon.status(), 401, "{method} {path} without a token");
        let wrong_host = s
            .req(method.clone(), path)
            .header("Host", "evil.example:80")
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            wrong_host.status(),
            403,
            "{method} {path} with a foreign Host"
        );
        let wrong_origin = s
            .req(method.clone(), path)
            .header("Origin", "https://evil.example")
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            wrong_origin.status(),
            403,
            "{method} {path} from a web page"
        );
    }
    assert!(
        !s.home.config_file().exists(),
        "no refused request changed anything"
    );
}

/// Over HTTP: a loosening applies at once and the answer says so; a tightening and an
/// unrelated change do not; keys nothing reads yet are marked.
#[tokio::test(flavor = "multi_thread")]
async fn the_patch_answer_discloses_a_loosening_and_unused_keys() {
    let s = Srv::start_with(quiet()).await;
    let r: serde_json::Value = ok_json(
        s.patch(
            "/api/v1/settings",
            &serde_json::json!({"privacy.redact": false}),
        )
        .await,
    )
    .await;
    assert_eq!(r["view"]["settings"]["privacy"]["redact"], false);
    let notes = r["notes"].as_array().unwrap();
    assert!(
        notes
            .iter()
            .any(|n| n.as_str().unwrap().contains("privacy.redact")
                && n.as_str().unwrap().contains("at once")),
        "{notes:?}"
    );
    let r: serde_json::Value = ok_json(
        s.patch(
            "/api/v1/settings",
            &serde_json::json!({"privacy.redact": true}),
        )
        .await,
    )
    .await;
    assert_eq!(r["notes"], serde_json::json!([]));
    let r: serde_json::Value = ok_json(
        s.patch(
            "/api/v1/settings",
            &serde_json::json!({"embedding.endpoint": "http://127.0.0.1:11434"}),
        )
        .await,
    )
    .await;
    assert_eq!(r["notes"], serde_json::json!([]), "{r}");
    assert_eq!(r["restart_required"], serde_json::json!([]), "{r}");
    let view: serde_json::Value = s.get_json("/api/v1/settings").await;
    let flag = |k: &str| {
        view["keys"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["key"] == k)
            .unwrap()["not_used_yet"]
            .clone()
    };
    assert_eq!(
        flag("embedding.provider"),
        false,
        "the embedding keys are used now"
    );
    assert_eq!(flag("embedding.batch_size"), false);
}

/// A write that `block` mode refuses is a 400 naming the detector, not a server error.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_secret_is_a_400_that_names_the_detector() {
    let s = Srv::start().await;
    let mut change = serde_json::Map::new();
    change.insert("privacy.redact_mode".into(), serde_json::json!("block"));
    s.svc.settings_handle().patch(&change).unwrap();
    let token = concat!("gh", "p_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789");
    let resp = s
        .post(
            "/api/v1/remember",
            &serde_json::json!({"content": format!("key {token}")}),
        )
        .await;
    assert_eq!(resp.status(), 400);
    let body = resp.text().await.unwrap();
    assert!(
        body.contains("github_token") && !body.contains(token),
        "{body}"
    );
}

/// Task 14: backups and maintenance jobs over HTTP; an unknown job is refused naming the jobs.
#[tokio::test(flavor = "multi_thread")]
async fn backups_and_maintenance_jobs_over_http() {
    use alice_daemon::backup::BackupInfo;
    use alice_daemon::maintenance::{Job, JobOutcome, JobReport};
    let s = Srv::start().await;
    let none: Vec<BackupInfo> = s.get_json("/api/v1/backups").await;
    assert!(none.is_empty());
    let made: BackupInfo = s.post_json("/api/v1/backups", &serde_json::json!({})).await;
    assert!(made.path.exists() && made.bytes > 0);
    let listed: Vec<BackupInfo> = s.get_json("/api/v1/backups").await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, made.name);

    let status: Vec<JobStatus> = s.get_json("/api/v1/maintenance").await;
    assert_eq!(
        status.iter().map(|j| j.job.as_str()).collect::<Vec<_>>(),
        Job::names()
    );
    let report: JobReport = s
        .post_json(
            "/api/v1/maintenance/run",
            &serde_json::json!({"job": "judge_retry"}),
        )
        .await;
    assert_eq!(report.job, Job::JudgeRetry);
    assert_eq!(report.outcome, JobOutcome::Done, "{report:?}");
    let status: Vec<JobStatus> = s.get_json("/api/v1/maintenance").await;
    let retry = status.iter().find(|j| j.job == "judge_retry").unwrap();
    assert!(retry.last_run.is_some() && retry.last_ok.is_some());

    let bad = s
        .post(
            "/api/v1/maintenance/run",
            &serde_json::json!({"job": "nope"}),
        )
        .await;
    assert_eq!(bad.status(), 400);
    let body: serde_json::Value = bad.json().await.unwrap();
    let message = body["error"].as_str().unwrap();
    assert!(
        message.contains("\"nope\"") && message.contains("quick_check"),
        "{message}"
    );
}

/// Task 11: the review inbox over HTTP. An undo that finds the target changed asks; the item
/// lists its choices; "apply" restores the first text; a second answer is refused.
#[tokio::test(flavor = "multi_thread")]
async fn the_review_inbox_lists_resolves_once_and_stats_follow() {
    let s = Srv::start().await;
    let r: RememberResponse = s
        .post_json(
            "/api/v1/remember",
            &serde_json::json!({"content": "first text"}),
        )
        .await;
    let id = r.id.unwrap();
    let edit = |body: &'static str| serde_json::json!({"id": id, "action": "edit", "body": body});
    let first: MemoryFull = s.post_json("/api/v1/update", &edit("second text")).await;
    let _: MemoryFull = s.post_json("/api/v1/update", &edit("third text")).await;
    let u: UndoResponse = s
        .post_json(
            "/api/v1/undo",
            &serde_json::json!({"event_id": first.event_id.unwrap()}),
        )
        .await;
    assert!(!u.undone);
    let review = u.review_id.unwrap();

    let stats: Stats = s.get_json("/api/v1/stats").await;
    assert_eq!(stats.reviews_open, 1);
    let ctx: ContextResponse = s.post_json("/api/v1/context", &serde_json::json!({})).await;
    assert!(
        ctx.text.contains("1 item(s) wait for a decision"),
        "{}",
        ctx.text
    );

    let list: Vec<ReviewItem> = s.get_json("/api/v1/reviews").await;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, review);
    assert_eq!(
        list[0]
            .choices
            .iter()
            .map(|c| c.id.as_str())
            .collect::<Vec<_>>(),
        ["apply", "dismiss"]
    );
    assert_eq!(list[0].subjects[0].id, id, "the memory the item is about");
    let one: ReviewItem = s.get_json(&format!("/api/v1/reviews/{review}")).await;
    // The judge may activate the memory between the two reads (`pending` -> `active`): that
    // is the subject's status moving, not the item differing.
    let mut one = one;
    let mut first = list[0].clone();
    for item in [&mut one, &mut first] {
        for subject in &mut item.subjects {
            subject.status.clear();
        }
    }
    assert_eq!(one, first);
    assert_eq!(s.get("/api/v1/reviews/NOSUCHITEM").await.status(), 404);
    let bad = s.get("/api/v1/reviews?limit=lots").await;
    assert_eq!(bad.status(), 400);
    assert!(
        bad.text()
            .await
            .unwrap()
            .contains("/api/v1/reviews?status=")
    );

    // A choice the type does not offer is refused and the item stays open.
    let wrong = s
        .post(
            &format!("/api/v1/reviews/{review}/resolve"),
            &serde_json::json!({"choice": "merge"}),
        )
        .await;
    assert_eq!(wrong.status(), 400);
    assert!(wrong.text().await.unwrap().contains("apply, dismiss"));

    let done: ResolveResponse = s
        .post_json(
            &format!("/api/v1/reviews/{review}/resolve"),
            &serde_json::json!({"choice": "apply"}),
        )
        .await;
    assert_eq!(done.review.resolution.as_deref(), Some("apply"));
    let got: GetResponse = s
        .post_json("/api/v1/get", &serde_json::json!({"ids": [id]}))
        .await;
    assert_eq!(got.memories[0].memory.body, "first text");
    let again = s
        .post(
            &format!("/api/v1/reviews/{review}/resolve"),
            &serde_json::json!({"choice": "apply"}),
        )
        .await;
    assert_eq!(again.status(), 400);
    let again: serde_json::Value = again.json().await.unwrap();
    assert!(
        again["error"]
            .as_str()
            .unwrap()
            .contains("already resolved"),
        "{again}"
    );

    assert!(
        s.get_json::<Vec<ReviewItem>>("/api/v1/reviews")
            .await
            .is_empty()
    );
    let resolved: Vec<ReviewItem> = s
        .get_json("/api/v1/reviews?status=resolved&review_type=undo")
        .await;
    assert_eq!(resolved.len(), 1);
    let stats: Stats = s.get_json("/api/v1/stats").await;
    assert_eq!(stats.reviews_open, 0);
    let ctx: ContextResponse = s.post_json("/api/v1/context", &serde_json::json!({})).await;
    assert!(!ctx.text.contains("wait for a decision"), "{}", ctx.text);
    // The decision is in the history.
    let evs: Vec<EventRow> = s.get_json("/api/v1/events?limit=50").await;
    assert!(
        evs.iter()
            .any(|e| e.action == "review.resolve" && e.target_id == review)
    );
}

/// Task 23: a flooded inbox can be paged, counted and cleared by type without touching memories.
#[tokio::test(flavor = "multi_thread")]
async fn a_flooded_review_inbox_pages_counts_and_dismisses_by_type() {
    use alice_core::store::reviews::{NewReview, ReviewType, create};
    let s = Srv::start().await;
    let r: RememberResponse = s
        .post_json(
            "/api/v1/remember",
            &serde_json::json!({"content": "a memory the dismissal must not touch"}),
        )
        .await;
    let memory = r.id.unwrap();
    let c = alice_core::store::open_writer(&s.home.db()).unwrap();
    let add = |kind, provider: Option<&str>, key: String| {
        create(
            &c,
            &NewReview {
                kind,
                payload: provider.map_or_else(
                    || serde_json::json!({}),
                    |p| serde_json::json!({"provider": p}),
                ),
                confidence: Some(0.92),
                dedupe_key: Some(key),
            },
        )
        .unwrap()
        .unwrap()
    };
    for k in 0..7 {
        add(ReviewType::Merge, Some("cluster"), format!("c{k}"));
    }
    add(ReviewType::Merge, Some("jev"), "j".into());
    let predicate = add(ReviewType::Predicate, None, "p".into());

    let counts: ReviewCounts = s.get_json("/api/v1/reviews/counts").await;
    assert_eq!(
        (
            counts.total,
            counts.by_type["merge"],
            counts.by_type["predicate"]
        ),
        (9, 8, 1)
    );
    let page1: Vec<ReviewItem> = s.get_json("/api/v1/reviews?limit=4").await;
    let page2: Vec<ReviewItem> = s.get_json("/api/v1/reviews?limit=4&offset=4").await;
    let page3: Vec<ReviewItem> = s.get_json("/api/v1/reviews?limit=4&offset=8").await;
    assert_eq!((page1.len(), page2.len(), page3.len()), (4, 4, 1));
    assert_ne!(page1[3].id, page2[0].id);
    let narrowed: ReviewCounts = s
        .get_json("/api/v1/reviews/counts?review_type=merge&provider=cluster")
        .await;
    assert_eq!(narrowed.total, 7);

    let done: DismissResponse = s
        .post_json(
            "/api/v1/reviews/dismiss",
            &serde_json::json!({"review_type": "merge", "provider": "cluster"}),
        )
        .await;
    assert_eq!(done.dismissed, 7);
    let counts: ReviewCounts = s.get_json("/api/v1/reviews/counts").await;
    assert_eq!((counts.total, counts.by_type["merge"]), (2, 1));
    let left: Vec<ReviewItem> = s.get_json("/api/v1/reviews").await;
    assert!(
        left.iter().any(|i| i.id == predicate),
        "predicate item untouched"
    );
    let got: GetResponse = s
        .post_json("/api/v1/get", &serde_json::json!({"ids": [memory]}))
        .await;
    assert_eq!(
        got.memories[0].memory.body,
        "a memory the dismissal must not touch"
    );
    let evs: Vec<EventRow> = s.get_json("/api/v1/events?limit=50").await;
    assert!(evs.iter().any(|e| e.action == "review.dismiss_all"));
    // Types whose every answer changes something are refused.
    let refused = s
        .post(
            "/api/v1/reviews/dismiss",
            &serde_json::json!({"review_type": "contradiction"}),
        )
        .await;
    assert_eq!(refused.status(), 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn merged_duplicates_answer_with_their_survivor() {
    let s = Srv::start().await;
    let mut ids = Vec::new();
    for t in ["survivor text", "dup one", "dup two"] {
        let r: RememberResponse = s
            .post_json("/api/v1/remember", &serde_json::json!({"content": t}))
            .await;
        ids.push(r.id.unwrap());
    }
    let m: MergeResponse = s
        .post_json(
            "/api/v1/memories/merge",
            &serde_json::json!({"survivor": ids[0], "others": [ids[1], ids[2], ids[0]]}),
        )
        .await;
    assert_eq!(m.merged, vec![ids[1].clone(), ids[2].clone()]);
    let got: GetResponse = s
        .post_json("/api/v1/get", &serde_json::json!({"ids": [ids[1]]}))
        .await;
    assert_eq!(got.memories.len(), 1);
    assert_eq!(
        got.memories[0].memory.id, ids[0],
        "the survivor is returned instead"
    );
    assert_eq!(
        got.redirects,
        vec![Redirect {
            from: ids[1].clone(),
            to: ids[0].clone()
        }]
    );
    assert!(got.missing.is_empty());
    // Asking for both shows the survivor once.
    let got: GetResponse = s
        .post_json(
            "/api/v1/get",
            &serde_json::json!({"ids": [ids[0], ids[2], "NOSUCH"]}),
        )
        .await;
    assert_eq!(got.memories.len(), 1);
    assert_eq!(got.redirects.len(), 1);
    assert_eq!(got.missing, vec!["NOSUCH".to_string()]);
    // A response without a merge has no `redirects` field at all.
    let plain: serde_json::Value = s
        .post_json("/api/v1/get", &serde_json::json!({"ids": [ids[0]]}))
        .await;
    assert!(plain.get("redirects").is_none(), "{plain}");
    // Bad ids and a trashed survivor.
    let bad = s
        .post(
            "/api/v1/memories/merge",
            &serde_json::json!({"survivor": "NOSUCH", "others": []}),
        )
        .await;
    assert_eq!(bad.status(), 404);
    let stats: Stats = s.get_json("/api/v1/stats").await;
    assert_eq!(stats.memories_by_status.get("trashed"), Some(&2));
    assert_eq!(stats.reviews_open, 0);
    assert_eq!(stats.judge_provider, "heuristic");
    // The merge is one undoable group.
    let evs: Vec<EventRow> = s
        .get_json(&format!("/api/v1/events?target_id={}", ids[1]))
        .await;
    assert_eq!(evs[0].action, "memory.merge");
    let u: UndoResponse = s
        .post_json("/api/v1/undo", &serde_json::json!({"event_id": evs[0].id}))
        .await;
    assert!(u.undone, "{}", u.message);
    let got: GetResponse = s
        .post_json("/api/v1/get", &serde_json::json!({"ids": [ids[1]]}))
        .await;
    assert!(got.redirects.is_empty() && got.memories[0].memory.id == ids[1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn redirects_follow_chains_stop_at_eight_and_a_hand_restore_ends_them() {
    let s = Srv::start().await;
    let mut ids = Vec::new();
    for i in 0..11 {
        let r: RememberResponse = s
            .post_json(
                "/api/v1/remember",
                &serde_json::json!({"content": format!("version {i}")}),
            )
            .await;
        ids.push(r.id.unwrap());
    }
    // A -> B -> C.
    for w in ids[..3].windows(2) {
        let _: MergeResponse = s
            .post_json(
                "/api/v1/memories/merge",
                &serde_json::json!({"survivor": w[1], "others": [w[0]]}),
            )
            .await;
    }
    let got: GetResponse = s
        .post_json("/api/v1/get", &serde_json::json!({"ids": [ids[0]]}))
        .await;
    assert_eq!(got.memories.len(), 1);
    assert_eq!(got.memories[0].memory.id, ids[2], "the end of the chain");
    assert_eq!(
        got.redirects,
        vec![
            Redirect {
                from: ids[0].clone(),
                to: ids[1].clone()
            },
            Redirect {
                from: ids[1].clone(),
                to: ids[2].clone()
            },
        ]
    );
    assert!(got.notes.is_empty());
    // A chain of ten steps is cut at eight, and says so.
    for w in ids[2..].windows(2) {
        let _: MergeResponse = s
            .post_json(
                "/api/v1/memories/merge",
                &serde_json::json!({"survivor": w[1], "others": [w[0]]}),
            )
            .await;
    }
    let got: GetResponse = s
        .post_json("/api/v1/get", &serde_json::json!({"ids": [ids[0]]}))
        .await;
    assert_eq!(got.redirects.len(), 8, "{:?}", got.redirects);
    assert_eq!(got.memories[0].memory.id, ids[8]);
    assert!(got.notes[0].contains("longer than 8"), "{:?}", got.notes);
    // Restoring a duplicate by hand makes it itself again: no link, no redirect.
    let restored: MemoryFull = s
        .post_json(
            "/api/v1/update",
            &serde_json::json!({"id": ids[0], "action": "restore"}),
        )
        .await;
    assert_eq!(restored.memory.id, ids[0]);
    let got: GetResponse = s
        .post_json("/api/v1/get", &serde_json::json!({"ids": [ids[0]]}))
        .await;
    assert!(got.redirects.is_empty() && got.memories[0].memory.id == ids[0]);
    // It can be forgotten and fetched again without being sent to its old survivor.
    let _: MemoryFull = s
        .post_json(
            "/api/v1/update",
            &serde_json::json!({"id": ids[0], "action": "forget"}),
        )
        .await;
    let got: GetResponse = s
        .post_json("/api/v1/get", &serde_json::json!({"ids": [ids[0]]}))
        .await;
    assert!(got.redirects.is_empty() && got.memories[0].memory.id == ids[0]);
    // The merge request is capped.
    let many: Vec<String> = (0..51).map(|i| format!("X{i}")).collect();
    let r = s
        .post(
            "/api/v1/memories/merge",
            &serde_json::json!({"survivor": ids[10], "others": many}),
        )
        .await;
    assert_eq!(r.status(), 400);
    assert!(r.text().await.unwrap().contains("limit of 50"));
}

/// Replacing the token takes effect at once: the old one is refused from the next request on,
/// the new one (in the token file, with mode 0600) works, and the answer never carries a token.
#[tokio::test(flavor = "multi_thread")]
async fn rotating_the_token_takes_effect_at_once() {
    let s = Srv::start_with(quiet()).await;
    let old = s.token.clone();
    let r = s
        .post("/api/v1/admin/token/rotate", &serde_json::json!({}))
        .await;
    assert_eq!(r.status(), 200);
    let body = r.text().await.unwrap();
    assert!(!body.contains(&old) && body.contains("rotated"), "{body}");
    let new = std::fs::read_to_string(s.home.token_file())
        .unwrap()
        .trim()
        .to_string();
    assert_ne!(new, old);
    assert!(!body.contains(&new), "the new token is not in the answer");
    assert_eq!(
        s.http
            .get(s.url("/api/v1/health"))
            .bearer_auth(&old)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        s.http
            .get(s.url("/api/v1/health"))
            .bearer_auth(&new)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    // The ping proof is made with the new token too, so a client with the old one sees a stranger.
    let nonce = "0f1e2d3c4b5a69788796a5b4c3d2e1f0";
    let ping: alice_daemon::http::PingResponse = s
        .http
        .get(s.url(&format!("/api/v1/ping?nonce={nonce}")))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let proof = ping.proof.unwrap();
    assert!(alice_daemon::discovery::verify_ping_proof(
        &new,
        nonce,
        &ping.instance,
        &proof
    ));
    assert!(!alice_daemon::discovery::verify_ping_proof(
        &old,
        nonce,
        &ping.instance,
        &proof
    ));
    // Unix file modes (0600); Windows has no mode bits.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(s.home.token_file())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    // And again: each rotation replaces the last, and the event holds no token.
    let r = s
        .http
        .post(s.url("/api/v1/admin/token/rotate"))
        .bearer_auth(&new)
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let newer = std::fs::read_to_string(s.home.token_file())
        .unwrap()
        .trim()
        .to_string();
    assert_ne!(newer, new);
    // The event is written by the writer thread a moment later.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let events = loop {
        let events: Vec<EventRow> = s
            .http
            .get(s.url("/api/v1/events?limit=50"))
            .bearer_auth(&newer)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if events.iter().filter(|e| e.action == "token.rotate").count() == 2 {
            break events;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the rotation events never appeared: {events:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    };
    let all = serde_json::to_string(&events).unwrap();
    assert!(
        ![&old, &new, &newer]
            .iter()
            .any(|t| all.contains(t.as_str())),
        "no event carries a token"
    );
}

/// A rotation that cannot write the new token fails and leaves the old one working.
#[tokio::test(flavor = "multi_thread")]
async fn a_rotation_that_cannot_write_leaves_the_old_token_in_force() {
    let s = Srv::start_with(quiet()).await;
    // A directory where the token file goes: the rename cannot replace it.
    std::fs::create_dir(s.home.token_file()).unwrap();
    let r = s
        .post("/api/v1/admin/token/rotate", &serde_json::json!({}))
        .await;
    assert_eq!(r.status(), 500);
    let e: serde_json::Value = r.json().await.unwrap();
    assert!(
        e["error"]
            .as_str()
            .unwrap()
            .contains("old token stays in force"),
        "{e}"
    );
    assert_eq!(
        s.get("/api/v1/health").await.status(),
        200,
        "the old token still works"
    );
}

/// `GET /api/v1/doctor` reports the daemon's checks, and `Health` carries the numbers `alice
/// status` and the checks read.
#[tokio::test(flavor = "multi_thread")]
async fn the_doctor_route_and_health_report_the_daemon_state() {
    let s = Srv::start_with(quiet()).await;
    let health: serde_json::Value = s.get_json("/api/v1/health").await;
    for key in ["reviews_open", "model_loaded", "spool_pending"] {
        assert!(health.get(key).is_some(), "{key} in {health}");
    }
    assert_eq!(health["model_loaded"], true);
    assert_eq!(health["spool_pending"], 0);
    assert!(
        health.get("last_backup").is_none(),
        "no backup yet: {health}"
    );
    if cfg!(any(target_os = "linux", target_os = "macos")) {
        assert!(health["memory_bytes"].as_u64().unwrap() > 0, "{health}");
    }
    // A write that waits in the spool is counted.
    alice_daemon::spool::append(
        &s.home.spool_dir(),
        &alice_daemon::spool::SpoolEntry::Remember(RememberRequest {
            content: "waiting in the spool".into(),
            ..Default::default()
        }),
    )
    .unwrap();
    let health: serde_json::Value = s.get_json("/api/v1/health").await;
    assert_eq!(health["spool_pending"], 1, "{health}");
    let report: alice_daemon::doctor::DoctorReport = s.get_json("/api/v1/doctor").await;
    assert!(
        report
            .checks
            .iter()
            .any(|c| c.name == "spool" && c.detail.contains('1')),
        "{report:?}"
    );
    let get = |n: &str| report.checks.iter().find(|c| c.name == n);
    let db = get("database").unwrap_or_else(|| panic!("{report:?}"));
    assert_eq!(db.status, alice_daemon::doctor::CheckStatus::Ok);
    assert!(!report.failed(), "{report:?}");
    // A backup shows in health and in the check.
    let _: serde_json::Value = s.post_json("/api/v1/backups", &serde_json::json!({})).await;
    let health: serde_json::Value = s.get_json("/api/v1/health").await;
    let at = health["last_backup"].as_str().unwrap();
    assert!(at.ends_with('Z'), "{at}");
    let report: alice_daemon::doctor::DoctorReport = s.get_json("/api/v1/doctor").await;
    let backups = report.checks.iter().find(|c| c.name == "backups").unwrap();
    assert!(backups.detail.contains(at), "{backups:?}");
}

/// The flags endpoint answers the admin-tools switch without reading the secrets' status, so a
/// secrets store that waits for a prompt does not slow `alice mcp`.
#[tokio::test(flavor = "multi_thread")]
async fn the_flags_endpoint_answers_without_asking_the_secrets_store() {
    use alice_daemon::secrets::{SecretName, SecretStore, SecretValue};
    struct Stuck(std::sync::atomic::AtomicUsize);
    impl SecretStore for Stuck {
        fn get(&self, _: SecretName) -> alice_core::Result<Option<SecretValue>> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_secs(30));
            Ok(None)
        }
        fn set(&self, _: SecretName, _: &str) -> alice_core::Result<()> {
            Ok(())
        }
        fn delete(&self, _: SecretName) -> alice_core::Result<bool> {
            Ok(false)
        }
        fn backend(&self) -> &'static str {
            "keychain"
        }
    }
    let store = Arc::new(Stuck(Default::default()));
    let s = Srv::start_with(ServiceOptions {
        secrets: Some(store.clone()),
        settings_poll: std::time::Duration::from_millis(50),
        ..quiet()
    })
    .await;
    let flags: serde_json::Value = s.get_json("/api/v1/settings/flags").await;
    assert_eq!(
        flags,
        serde_json::json!({ "mcp.admin_tools": false, "compat.mempalace": false, "privacy.redact": true })
    );
    // An edit of config.toml (a PATCH would answer with the whole view, secrets included).
    std::fs::write(s.home.config_file(), "[mcp]\nadmin_tools = true\n").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let flags: serde_json::Value = s.get_json("/api/v1/settings/flags").await;
        if flags
            == serde_json::json!({ "mcp.admin_tools": true, "compat.mempalace": false, "privacy.redact": true })
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the switch never showed: {flags}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    assert_eq!(
        store.0.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the store was not asked"
    );
}

/// An event stream opened with the old token ends when the token is rotated; one opened with the
/// new token keeps running.
#[tokio::test(flavor = "multi_thread")]
async fn rotating_the_token_ends_the_streams_opened_with_the_old_one() {
    let s = Srv::start_with(quiet()).await;
    let mut old_stream = s.get("/api/v1/events/stream").await;
    assert_eq!(old_stream.status(), 200);
    // The stream is up: its first message (the health) arrives.
    let first = tokio::time::timeout(std::time::Duration::from_secs(10), old_stream.chunk())
        .await
        .expect("the stream opens with the health")
        .unwrap();
    assert!(first.is_some());
    let r = s
        .post("/api/v1/admin/token/rotate", &serde_json::json!({}))
        .await;
    assert_eq!(r.status(), 200);
    // It ends (the body finishes) soon after.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(5), old_stream.chunk()).await {
            Ok(Ok(None)) | Ok(Err(_)) => break,
            Ok(Ok(Some(_))) | Err(_) => {}
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the old stream never ended"
        );
    }
    let new = std::fs::read_to_string(s.home.token_file())
        .unwrap()
        .trim()
        .to_string();
    let mut fresh = s
        .http
        .get(s.url("/api/v1/events/stream"))
        .bearer_auth(&new)
        .send()
        .await
        .unwrap();
    assert_eq!(fresh.status(), 200);
    let first = tokio::time::timeout(std::time::Duration::from_secs(10), fresh.chunk())
        .await
        .expect("the new stream opens")
        .unwrap();
    assert!(first.is_some(), "a stream opened with the new token runs");
}

/// Rotation also ends an MCP session's open event stream (`GET /mcp` with the session id) that
/// was opened with the old token.
#[tokio::test(flavor = "multi_thread")]
async fn rotating_the_token_ends_an_open_mcp_stream() {
    let s = Srv::start_with(quiet()).await;
    let post = |token: &str, session: Option<&str>, body: serde_json::Value| {
        let mut r = s
            .http
            .post(s.url("/mcp"))
            .bearer_auth(token)
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json")
            .json(&body);
        if let Some(id) = session {
            r = r.header("Mcp-Session-Id", id);
        }
        r
    };
    let init = post(
        &s.token,
        None,
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-03-26", "capabilities": {},
            "clientInfo": {"name": "test", "version": "0"}}}),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(init.status(), 200);
    let session = init
        .headers()
        .get("mcp-session-id")
        .expect("a session id")
        .to_str()
        .unwrap()
        .to_string();
    let _ = init.text().await;
    let ok = post(
        &s.token,
        Some(&session),
        serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .send()
    .await
    .unwrap();
    assert!(ok.status().is_success(), "{}", ok.status());
    // The session's standing event stream.
    let mut stream = s
        .http
        .get(s.url("/mcp"))
        .bearer_auth(&s.token)
        .header("Accept", "text/event-stream")
        .header("Mcp-Session-Id", &session)
        .send()
        .await
        .unwrap();
    assert_eq!(stream.status(), 200);
    // It stays open (nothing to say, nothing that ends it) until the rotation.
    assert!(
        !matches!(
            tokio::time::timeout(std::time::Duration::from_millis(500), stream.chunk()).await,
            Ok(Ok(None)) | Ok(Err(_))
        ),
        "the stream ended before the rotation"
    );
    let r = s
        .post("/api/v1/admin/token/rotate", &serde_json::json!({}))
        .await;
    assert_eq!(r.status(), 200);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(3), stream.chunk()).await {
            Ok(Ok(None)) | Ok(Err(_)) => break,
            Ok(Ok(Some(_))) | Err(_) => {}
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the MCP stream never ended"
        );
    }
}

// ------------------------------------------------------------------------ projects merge

/// (id, project slug) of every memory, chunk and source, by id.
fn placement(s: &Srv) -> std::collections::BTreeMap<String, String> {
    let c = rusqlite::Connection::open(s.home.db()).unwrap();
    let mut out = std::collections::BTreeMap::new();
    for t in ["memories", "chunks", "sources"] {
        let mut st = c
            .prepare(&format!(
                "SELECT x.id, p.slug FROM {t} x JOIN projects p ON p.id = x.project_id"
            ))
            .unwrap();
        for r in st
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .unwrap()
        {
            let (id, slug) = r.unwrap();
            out.insert(id, slug);
        }
    }
    out
}

fn slugs(s: &Srv) -> Vec<String> {
    let c = rusqlite::Connection::open(s.home.db()).unwrap();
    c.prepare("SELECT slug FROM projects ORDER BY slug")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

/// Projects `alpha` and `beta`, each detected from a folder of that name.
async fn two_folders(s: &Srv) -> (String, String) {
    let alpha = s._d.path().join("alpha");
    let beta = s._d.path().join("beta");
    std::fs::create_dir_all(&alpha).unwrap();
    std::fs::create_dir_all(&beta).unwrap();
    let (a, b) = (
        alpha.to_string_lossy().into_owned(),
        beta.to_string_lossy().into_owned(),
    );
    for (cwd, text) in [
        (&a, "kiwi decision in alpha"),
        (&a, "kiwi second note in alpha"),
        (&b, "kiwi decision in beta"),
    ] {
        s.svc
            .remember(RememberRequest {
                content: text.into(),
                cwd: Some(cwd.clone()),
                ..Default::default()
            })
            .await
            .unwrap();
    }
    s.svc
        .ingest(IngestRequest {
            source: SourceInput {
                uri: "file:///alpha/session.jsonl".into(),
                ..Default::default()
            },
            chunks: (0..3)
                .map(|i| ChunkInput {
                    ord: i,
                    text: format!("alpha transcript piece {i}"),
                    ..Default::default()
                })
                .collect(),
            project: None,
            cwd: Some(a.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
    (a, b)
}

/// Merging a project that is kept away from cloud providers into one that is not would make its
/// rows eligible for the cloud judge and remote embedders: refused, dry run included, with the
/// fix named. Denied into denied, allowed into denied and allowed into allowed all go through.
#[tokio::test(flavor = "multi_thread")]
async fn merging_a_cloud_denied_project_into_an_allowed_one_is_refused() {
    let s = Srv::start().await;
    let (_a, _b) = two_folders(&s).await;
    let deny = |names: &[&str]| {
        let mut changes = serde_json::Map::new();
        changes.insert(
            "privacy.cloud_denied_projects".into(),
            serde_json::json!(names),
        );
        s.svc.patch_settings(changes).unwrap();
    };
    let req = |dry_run: bool| ProjectMergeRequest {
        from: "alpha".into(),
        into: "beta".into(),
        dry_run,
        ..Default::default()
    };
    // Sanity: with nothing denied, allowed into allowed is a plain dry run.
    let ok: ProjectMergeResponse = s.post_json("/api/v1/projects/merge", &req(true)).await;
    assert!(!ok.merged);

    deny(&["alpha"]);
    let before = placement(&s);
    for dry in [true, false] {
        let r = s.post("/api/v1/projects/merge", &req(dry)).await;
        assert_eq!(r.status(), 400, "dry_run {dry}");
        let text = r.text().await.unwrap();
        assert!(
            text.contains("deny \\\"beta\\\" first") && text.contains("cloud providers"),
            "{text}"
        );
    }
    assert_eq!(placement(&s), before, "nothing moved");
    assert_eq!(slugs(&s), ["alpha", "beta", "global"]);

    // The other way round loosens nothing: allowed into denied.
    deny(&["beta"]);
    let back: ProjectMergeResponse = s.post_json("/api/v1/projects/merge", &req(true)).await;
    assert!(!back.merged);
    // Both denied: fine, and the merged rows are in a denied project.
    deny(&["alpha", "beta"]);
    let done: ProjectMergeResponse = s.post_json("/api/v1/projects/merge", &req(false)).await;
    assert!(done.merged, "{done:?}");
    assert_eq!(slugs(&s), ["beta", "global"]);
}

/// `update --action move` never loosens a cloud denial either: a memory of a denied project is
/// refused a move into an allowed one, whether the destination exists or would be a new
/// placeholder (a slug no project has is judged by the settings alone). Into a denied project,
/// new or not, it goes through.
#[tokio::test(flavor = "multi_thread")]
async fn moving_a_memory_out_of_a_cloud_denied_project_into_an_allowed_one_is_refused() {
    let s = Srv::start().await;
    let (_a, _b) = two_folders(&s).await;
    let deny = |names: &[&str]| {
        let mut changes = serde_json::Map::new();
        changes.insert(
            "privacy.cloud_denied_projects".into(),
            serde_json::json!(names),
        );
        s.svc.patch_settings(changes).unwrap();
    };
    let id: String = rusqlite::Connection::open(s.home.db())
        .unwrap()
        .query_row(
            "SELECT m.id FROM memories m JOIN projects p ON p.id = m.project_id WHERE p.slug = 'alpha' ORDER BY m.seq LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let mv = |to: &str| serde_json::json!({"id": id, "action": "move", "project": to});

    deny(&["alpha"]);
    let before = placement(&s);
    for to in ["beta", "brand-new"] {
        let r = s.post("/api/v1/update", &mv(to)).await;
        assert_eq!(r.status(), 400, "{to}");
        let text = r.text().await.unwrap();
        assert!(
            text.contains("cloud providers") && text.contains(&format!("deny \\\"{to}\\\" first")),
            "{text}"
        );
    }
    assert_eq!(placement(&s), before, "nothing moved");
    assert_eq!(
        slugs(&s),
        ["alpha", "beta", "global"],
        "no placeholder was made"
    );

    // A new slug the settings deny is a denied destination.
    deny(&["alpha", "vault"]);
    let moved: MemoryFull = s.post_json("/api/v1/update", &mv("vault")).await;
    assert_eq!(moved.memory.project, "vault");
    // Denied into denied.
    deny(&["alpha", "vault", "beta"]);
    let moved: MemoryFull = s.post_json("/api/v1/update", &mv("beta")).await;
    assert_eq!(moved.memory.project, "beta");
}

/// A move screens the memory's text with the destination's privacy rules, as the review move
/// does: in block mode a text those rules would change is refused (naming the detector, never
/// the text) and nothing moves; in redact mode it moves with the text those rules leave, and
/// undo brings back both the project and the text.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_screens_the_text_with_the_destination_rules() {
    let s = Srv::start().await;
    let loose = s._d.path().join("loose");
    let strict = s._d.path().join("strict");
    for d in [&loose, &strict] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(
        strict.join(".alice.toml"),
        "[privacy]\ncustom_patterns = [{ name = \"ticket\", regex = \"TCK-[0-9]{4,}\" }]\n",
    )
    .unwrap();
    // Written where no such rule exists.
    let m = s
        .svc
        .remember(RememberRequest {
            content: "see TCK-12345 for details".into(),
            cwd: Some(loose.to_string_lossy().into_owned()),
            ..Default::default()
        })
        .await
        .unwrap();
    s.svc
        .remember(RememberRequest {
            content: "something in the strict project".into(),
            cwd: Some(strict.to_string_lossy().into_owned()),
            ..Default::default()
        })
        .await
        .unwrap();
    let id = m.id.unwrap();
    let strict_slug = slugs(&s)
        .into_iter()
        .find(|p| p.starts_with("strict"))
        .expect("a strict project");
    let where_is = || -> (String, String) {
        rusqlite::Connection::open(s.home.db())
            .unwrap()
            .query_row(
                "SELECT p.slug, m.body FROM memories m JOIN projects p ON p.id = m.project_id WHERE m.id = ?1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    };
    let start = where_is();
    assert_eq!(start.1, "see TCK-12345 for details");
    let mode = |m: &str| {
        let mut changes = serde_json::Map::new();
        changes.insert("privacy.redact_mode".into(), serde_json::json!(m));
        s.svc.patch_settings(changes).unwrap();
    };
    let mv = serde_json::json!({"id": id, "action": "move", "project": strict_slug});

    mode("block");
    let r = s.post("/api/v1/update", &mv).await;
    assert_eq!(r.status(), 400);
    let text = r.text().await.unwrap();
    assert!(
        text.contains("custom:ticket")
            && text.contains("cannot move")
            && !text.contains("TCK-12345"),
        "{text}"
    );
    assert_eq!(where_is(), start, "nothing moved");

    mode("redact");
    let moved: MemoryFull = s.post_json("/api/v1/update", &mv).await;
    assert_eq!(moved.memory.project, strict_slug);
    assert_eq!(
        moved.memory.body,
        "see [REDACTED:custom:ticket] for details"
    );
    assert_eq!(where_is(), (strict_slug.clone(), moved.memory.body.clone()));
    let u: UndoResponse = s
        .post_json(
            "/api/v1/undo",
            &serde_json::json!({"event_id": moved.event_id.expect("a move is undoable")}),
        )
        .await;
    assert!(u.undone, "{}", u.message);
    assert_eq!(
        where_is(),
        start,
        "undo brings back the project and the text"
    );
}

/// A denial that comes from the checkout's own `.alice.toml` counts like one in the settings.
#[tokio::test(flavor = "multi_thread")]
async fn a_project_file_denial_blocks_the_merge_into_an_allowed_project_too() {
    let s = Srv::start().await;
    let mut cwds = Vec::new();
    for name in ["gamma", "delta"] {
        let dir = s._d.path().join(name);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        cwds.push(dir.to_string_lossy().into_owned());
    }
    std::fs::write(
        s._d.path().join("gamma").join(".alice.toml"),
        "[privacy]\ncloud_denied = true\n",
    )
    .unwrap();
    for (cwd, text) in cwds.iter().zip(["a gamma note", "a delta note"]) {
        s.svc
            .remember(RememberRequest {
                content: text.into(),
                cwd: Some(cwd.clone()),
                ..Default::default()
            })
            .await
            .unwrap();
    }
    let r = s
        .post(
            "/api/v1/projects/merge",
            &ProjectMergeRequest {
                from: "gamma".into(),
                into: "delta".into(),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(r.status(), 400);
    let text = r.text().await.unwrap();
    assert!(text.contains("cloud providers"), "{text}");
}

/// Every rule a project's `.alice.toml` can set: block mode, cloud denial, a custom pattern.
const STRICT_RULES: &str = "[privacy]\nblock_secrets = true\ncloud_denied = true\ncustom_patterns = [{ name = \"ticket\", regex = \"TCK-[0-9]{4,}\" }]\n";

/// Folders `names` under the test's temp dir, each a project detected from it with one note.
async fn projects_in_folders(
    s: &Srv,
    names: &[&str],
) -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    for name in names {
        let dir = s._d.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        out.insert(name.to_string(), dir.to_string_lossy().into_owned());
    }
    out
}

async fn note_in(s: &Srv, cwd: &str, text: &str) {
    s.svc
        .remember(RememberRequest {
            content: text.into(),
            cwd: Some(cwd.into()),
            ..Default::default()
        })
        .await
        .unwrap();
}

fn deny_in_settings(s: &Srv, names: &[&str]) {
    let mut changes = serde_json::Map::new();
    changes.insert(
        "privacy.cloud_denied_projects".into(),
        serde_json::json!(names),
    );
    s.svc.patch_settings(changes).unwrap();
}

async fn merge_now(s: &Srv, from: &str, into: &str, dry_run: bool) -> reqwest::Response {
    s.post(
        "/api/v1/projects/merge",
        &ProjectMergeRequest {
            from: from.into(),
            into: into.into(),
            dry_run,
            ..Default::default()
        },
    )
    .await
}

/// A write of `text` (from the checkout `cwd`, or naming `project`): the stored body, or the
/// refusal.
async fn write_text(
    s: &Srv,
    cwd: Option<&str>,
    project: Option<&str>,
    text: &str,
) -> Result<String, String> {
    match s
        .svc
        .remember(RememberRequest {
            content: text.into(),
            cwd: cwd.map(str::to_string),
            project: project.map(str::to_string),
            ..Default::default()
        })
        .await
    {
        Ok(r) => {
            let id = r.id.unwrap();
            Ok(rusqlite::Connection::open(s.home.db())
                .unwrap()
                .query_row("SELECT body FROM memories WHERE id = ?1", [&id], |r| {
                    r.get(0)
                })
                .unwrap())
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Ruling after the M2 merge: `projects merge` carries the stricter of both projects' rules into
/// the survivor. The rules of `from` (block mode, cloud denial, custom patterns: everything the
/// project rules keep) are not lost: writes into the survivor, from its own checkout or under the
/// merged project's old name, are screened with them, and lifting the denial that let the merge
/// through (the refusal of a cloud loosening stays) does not open the survivor to the cloud.
#[tokio::test(flavor = "multi_thread")]
async fn a_project_merge_carries_the_rules_of_the_merged_project_into_the_survivor() {
    let s = Srv::start().await;
    let dirs = projects_in_folders(&s, &["strict", "loose", "open"]).await;
    std::fs::write(
        std::path::Path::new(&dirs["strict"]).join(".alice.toml"),
        STRICT_RULES,
    )
    .unwrap();
    for (name, dir) in &dirs {
        note_in(&s, dir, &format!("a note in {name}")).await;
    }
    assert_eq!(slugs(&s), ["global", "loose", "open", "strict"]);

    // The refusal stays: a denied project never merges into an allowed one.
    let r = merge_now(&s, "strict", "loose", true).await;
    assert_eq!(r.status(), 400);
    assert!(r.text().await.unwrap().contains("cloud providers"));

    deny_in_settings(&s, &["loose"]);
    let dry: ProjectMergeResponse = merge_now(&s, "strict", "loose", true)
        .await
        .json()
        .await
        .unwrap();
    let mut carried = dry.rules_carried.clone();
    carried.sort();
    assert_eq!(carried, ["block_secrets", "cloud_denied", "custom:ticket"]);
    let done: ProjectMergeResponse = merge_now(&s, "strict", "loose", false)
        .await
        .json()
        .await
        .unwrap();
    assert!(done.merged, "{done:?}");
    let mut carried = done.rules_carried.clone();
    carried.sort();
    assert_eq!(carried, ["block_secrets", "cloud_denied", "custom:ticket"]);
    assert!(
        done.message.contains("block_secrets") && !done.message.contains("TCK-"),
        "{}",
        done.message
    );
    assert_eq!(slugs(&s), ["global", "loose", "open"]);

    // The settings no longer deny `loose`: the carried denial still does.
    deny_in_settings(&s, &[]);
    let r = merge_now(&s, "loose", "open", true).await;
    assert_eq!(r.status(), 400, "loose is still kept from the cloud");
    assert!(r.text().await.unwrap().contains("cloud providers"));

    // Block mode and the pattern apply to every write into the survivor.
    for (cwd, project) in [
        (Some(dirs["loose"].as_str()), None),
        (None, Some("strict")),
        (None, Some("loose")),
    ] {
        let out = write_text(&s, cwd, project, "see TCK-12345 for details").await;
        let err = out.expect_err("block mode refuses a ticket");
        assert!(
            err.contains("custom:ticket") && !err.contains("TCK-12345"),
            "{err}"
        );
        let token = concat!("gh", "p_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789");
        let out = write_text(&s, cwd, project, &format!("the key is {token}")).await;
        assert!(out.is_err(), "block mode refuses a secret: {out:?}");
    }
    // The old checkout of `strict` still reads its own file, and writes into `loose` now.
    let out = write_text(&s, Some(&dirs["strict"]), None, "see TCK-12345 again").await;
    assert!(out.is_err(), "{out:?}");
}

/// Merging a loose project into a strict one leaves the survivor as strict as it was, and that
/// holds for the merged project's old checkout too: its key now names the survivor, so a write
/// from there is screened with the survivor's rules as well as its own.
#[tokio::test(flavor = "multi_thread")]
async fn merging_a_loose_project_into_a_strict_one_keeps_the_survivor_strict_from_every_checkout() {
    let s = Srv::start().await;
    let dirs = projects_in_folders(&s, &["strict", "loose", "open"]).await;
    std::fs::write(
        std::path::Path::new(&dirs["strict"]).join(".alice.toml"),
        STRICT_RULES,
    )
    .unwrap();
    for (name, dir) in &dirs {
        note_in(&s, dir, &format!("a note in {name}")).await;
    }
    let done: ProjectMergeResponse = merge_now(&s, "loose", "strict", false)
        .await
        .json()
        .await
        .unwrap();
    assert!(done.merged, "{done:?}");
    assert!(done.rules_carried.is_empty(), "{:?}", done.rules_carried);
    assert_eq!(slugs(&s), ["global", "open", "strict"]);
    for (cwd, project) in [
        (Some(dirs["strict"].as_str()), None),
        (Some(dirs["loose"].as_str()), None),
        (None, Some("loose")),
        (None, Some("strict")),
    ] {
        let out = write_text(&s, cwd, project, "see TCK-12345 for details").await;
        let err = out.expect_err("the survivor's block mode");
        assert!(err.contains("custom:ticket"), "{cwd:?} {project:?}: {err}");
    }
    let r = merge_now(&s, "strict", "open", true).await;
    assert_eq!(r.status(), 400, "the survivor is still kept from the cloud");
}

/// Undoing a merge gives the survivor back exactly the rules it had before: what that merge
/// carried goes, what an earlier merge carried into it stays.
#[tokio::test(flavor = "multi_thread")]
async fn undoing_a_project_merge_restores_the_survivors_previous_rules_exactly() {
    let s = Srv::start().await;
    let dirs = projects_in_folders(&s, &["accounts", "strict", "loose", "open"]).await;
    std::fs::write(
        std::path::Path::new(&dirs["accounts"]).join(".alice.toml"),
        "[privacy]\ncustom_patterns = [{ name = \"acct\", regex = \"ACCT-[0-9]{6}\" }]\n",
    )
    .unwrap();
    std::fs::write(
        std::path::Path::new(&dirs["strict"]).join(".alice.toml"),
        STRICT_RULES,
    )
    .unwrap();
    for (name, dir) in &dirs {
        note_in(&s, dir, &format!("a note in {name}")).await;
    }
    // An earlier merge carries the acct pattern into `loose`.
    let first: ProjectMergeResponse = merge_now(&s, "accounts", "loose", false)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(first.rules_carried, ["custom:acct"]);
    let text = "see TCK-12345 and ACCT-123456";
    assert_eq!(
        write_text(&s, Some(&dirs["loose"]), None, text)
            .await
            .unwrap(),
        "see TCK-12345 and [REDACTED:custom:acct]"
    );

    deny_in_settings(&s, &["loose"]);
    let done: ProjectMergeResponse = merge_now(&s, "strict", "loose", false)
        .await
        .json()
        .await
        .unwrap();
    assert!(done.merged);
    let u: UndoResponse = s
        .post_json(
            "/api/v1/undo",
            &serde_json::json!({"event_id": done.event_id.unwrap()}),
        )
        .await;
    assert!(u.undone, "{}", u.message);
    assert_eq!(slugs(&s), ["global", "loose", "open", "strict"]);

    // `loose` is as before the second merge: allowed once the settings allow it, no block
    // mode, no ticket pattern, and still the acct pattern.
    deny_in_settings(&s, &[]);
    let ok: ProjectMergeResponse = merge_now(&s, "loose", "open", true)
        .await
        .json()
        .await
        .unwrap();
    assert!(!ok.merged);
    let text2 = "again TCK-12345 and ACCT-654321";
    assert_eq!(
        write_text(&s, Some(&dirs["loose"]), None, text2)
            .await
            .unwrap(),
        "again TCK-12345 and [REDACTED:custom:acct]"
    );
    // `strict` is a project of its own again, with its own rules.
    assert!(
        write_text(&s, None, Some("strict"), "see TCK-12345")
            .await
            .is_err()
    );
}

/// Final re-review 2, M-2: while the rules of `from` are only the closed stand-in (its working
/// tree is gone and was never read here, its `.alice.toml` is invalid, or blank on its first
/// look), a merge would carry block mode and a cloud denial `from` never had into the survivor
/// for good. It is refused with the reason, dry run included, before the cloud check (whose
/// "kept away from cloud providers" would not be true). Once the rules are known the merge
/// carries none.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_is_refused_while_the_rules_of_from_are_not_known() {
    let s = Srv::start().await;
    let dirs = projects_in_folders(&s, &["work", "blank", "broken"]).await;
    note_in(&s, &dirs["work"], "a note in work").await;
    for (name, text) in [("blank", ""), ("broken", "[privacy\n")] {
        std::fs::write(std::path::Path::new(&dirs[name]).join(".alice.toml"), text).unwrap();
        note_in(&s, &dirs[name], &format!("a note in {name}")).await;
    }
    // A project whose working tree is gone and was never read by this daemon.
    let gone = s._d.path().join("gone");
    alice_core::store::projects::upsert_project(
        &alice_core::store::open_writer(&s.home.db()).unwrap(),
        &alice_core::project::ProjectRef {
            key: gone.to_string_lossy().into_owned(),
            slug: "gone".into(),
            name: "gone".into(),
            root: Some(gone.clone()),
            remote: None,
        },
    )
    .unwrap();
    let refused = |from: &'static str, dry: bool, why: &'static str| {
        let s = &s;
        async move {
            let r = merge_now(s, from, "work", dry).await;
            assert_eq!(r.status(), 400, "{from}, dry run {dry}");
            let text = r.text().await.unwrap();
            assert!(
                text.contains(&format!("rules of project \\\"{from}\\\""))
                    && text.contains(why)
                    && !text.contains("cloud providers"),
                "{text}"
            );
        }
    };
    for dry in [true, false] {
        if !dry {
            // `work` denied: the merges would go through, carrying the stand-in.
            deny_in_settings(&s, &["work"]);
        }
        refused("gone", dry, "working tree").await;
        refused("blank", dry, "not in force yet").await;
        refused("broken", dry, "is invalid").await;
    }
    assert_eq!(
        slugs(&s),
        ["blank", "broken", "global", "gone", "work"],
        "nothing merged"
    );
    // The working tree back (an empty folder: no rules): known, and nothing to carry.
    std::fs::create_dir_all(&gone).unwrap();
    let done: ProjectMergeResponse = merge_now(&s, "gone", "work", false)
        .await
        .json()
        .await
        .unwrap();
    assert!(done.merged && done.rules_carried.is_empty(), "{done:?}");
}

/// Final re-review 2, M-3: a denial in the settings that reaches `from` only through its
/// display name (two checkouts named `app`: the second is stored as `app-<hash>`, named `app`)
/// is carried into the survivor like a denial in `from`'s own file. Lifting the survivor's own
/// denial later does not open the merged project's rows to the cloud.
#[tokio::test(flavor = "multi_thread")]
async fn a_settings_denial_by_display_name_is_carried_by_a_merge() {
    let s = Srv::start().await;
    let dirs = projects_in_folders(&s, &["one/app", "two/app", "work", "open"]).await;
    for (name, dir) in &dirs {
        note_in(&s, dir, &format!("a note in {name}")).await;
    }
    let twin = slugs(&s)
        .into_iter()
        .find(|p| p.starts_with("app-"))
        .expect("a second project named app");
    deny_in_settings(&s, &["app", "work"]);
    let done: ProjectMergeResponse = merge_now(&s, &twin, "work", false)
        .await
        .json()
        .await
        .unwrap();
    assert!(done.merged, "{done:?}");
    assert_eq!(done.rules_carried, ["cloud_denied"]);
    // `work` no longer denied in the settings: the carried denial keeps it from the cloud.
    deny_in_settings(&s, &["app"]);
    let r = merge_now(&s, "work", "open", true).await;
    assert_eq!(r.status(), 400, "work is still kept from the cloud");
    assert!(r.text().await.unwrap().contains("cloud providers"));
}

/// `POST /api/v1/projects/merge`: behind the token, a dry run changes nothing, the refusals say
/// what to do, a merge moves the rows and leaves the old name working, and undo (by the event
/// the merge answers with) puts every row back where it was.
#[tokio::test(flavor = "multi_thread")]
async fn projects_merge_route_moves_keeps_the_old_name_and_undoes_exactly() {
    let s = Srv::start().await;
    let (a, b) = two_folders(&s).await;
    assert_eq!(slugs(&s), ["alpha", "beta", "global"]);
    let before = placement(&s);
    assert_eq!(before.len(), 3 + 3 + 1);

    let body = ProjectMergeRequest {
        from: "alpha".into(),
        into: "beta".into(),
        ..Default::default()
    };
    // The same guard as every route.
    let r = s
        .http
        .post(s.url("/api/v1/projects/merge"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);

    let dry: ProjectMergeResponse = s
        .post_json(
            "/api/v1/projects/merge",
            &ProjectMergeRequest {
                dry_run: true,
                ..body.clone()
            },
        )
        .await;
    assert!(!dry.merged && dry.event_id.is_none());
    assert_eq!(
        (dry.memories, dry.chunks, dry.sources, dry.facts),
        (2, 3, 1, 0)
    );
    assert_eq!(placement(&s), before, "a dry run moves nothing");

    for (from, into, said) in [
        ("global", "beta", "global"),
        ("alpha", "alpha", "same project"),
        ("alpha", "global", "global"),
        ("nope", "beta", "unknown project"),
    ] {
        let r = s
            .post(
                "/api/v1/projects/merge",
                &ProjectMergeRequest {
                    from: from.into(),
                    into: into.into(),
                    ..Default::default()
                },
            )
            .await;
        assert_eq!(r.status(), 400, "{from} -> {into}");
        let text = r.text().await.unwrap();
        assert!(text.contains(said), "{from} -> {into}: {text}");
    }
    assert_eq!(placement(&s), before);

    let done: ProjectMergeResponse = s.post_json("/api/v1/projects/merge", &body).await;
    assert!(done.merged, "{done:?}");
    assert_eq!((done.memories, done.chunks, done.sources), (2, 3, 1));
    let event = done.event_id.clone().unwrap();
    assert!(done.message.contains(&event), "{}", done.message);
    assert_eq!(slugs(&s), ["beta", "global"]);
    let merged = placement(&s);
    assert_eq!(merged.len(), before.len());
    assert!(
        merged.values().all(|p| p == "beta"),
        "everything is in beta now: {merged:?}"
    );
    assert!(merged.values().all(|p| p != "alpha"));
    // The event is in the history, with the id undo takes.
    let events: Vec<alice_core::store::events::EventRow> =
        s.get_json("/api/v1/events?limit=5").await;
    assert_eq!(events[0].id, event);
    assert_eq!(events[0].action, "project.merge");

    // The old name still works: as a project argument, and from the old folder.
    let found = s
        .svc
        .recall(RecallRequest {
            query: "kiwi".into(),
            project: Some("alpha".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let text = found.text.clone().unwrap_or_default();
    assert!(
        text.contains("3 results (project beta)")
            && [
                "decision in beta",
                "decision in alpha",
                "second note in alpha"
            ]
            .iter()
            .all(|t| text.contains(t)),
        "all three kiwi memories, found by the old name: {text}"
    );
    for (cwd, project) in [(Some(a.clone()), None), (None, Some("alpha".to_string()))] {
        s.svc
            .remember(RememberRequest {
                content: format!("written after the merge {project:?}"),
                cwd,
                project,
                ..Default::default()
            })
            .await
            .unwrap();
    }
    assert_eq!(slugs(&s), ["beta", "global"], "no project came back");
    let after_writes = placement(&s);
    assert_eq!(after_writes.len(), before.len() + 2);
    assert!(
        after_writes
            .iter()
            .filter(|(id, _)| !before.contains_key(*id))
            .all(|(_, p)| p == "beta")
    );
    let _ = b;

    // Undo: the project and every moved row are back; what was written since stays in beta.
    let u: UndoResponse = s
        .post_json(
            "/api/v1/undo",
            &UndoRequest {
                event_id: event,
                ..Default::default()
            },
        )
        .await;
    assert!(u.undone, "{}", u.message);
    assert_eq!(slugs(&s), ["alpha", "beta", "global"]);
    let restored = placement(&s);
    for (id, project) in &before {
        assert_eq!(restored.get(id), Some(project), "{id}");
    }
    assert_eq!(restored.len(), before.len() + 2);
    // And a write from the folder of alpha goes to alpha again.
    let r = s
        .svc
        .remember(RememberRequest {
            content: "after the undo".into(),
            cwd: Some(a),
            ..Default::default()
        })
        .await
        .unwrap();
    let id = r.id.unwrap();
    assert_eq!(placement(&s)[&id], "alpha");
}

// ---- The management page's API (Alula AL-1, AL-3, AL-6).

/// `remember` over HTTP into `project` (detected from a folder of that name), with a kind,
/// topics and an author; the new id.
async fn note(
    s: &Srv,
    project: &str,
    content: &str,
    kind: &str,
    topics: &[&str],
    agent: &str,
) -> String {
    let dir = s._d.path().join(project);
    std::fs::create_dir_all(&dir).unwrap();
    let r: RememberResponse = s
        .post_json(
            "/api/v1/remember",
            &serde_json::json!({
                "content": content,
                "cwd": dir.to_string_lossy(),
                "kind": kind,
                "topics": topics,
                "author": {"agent": agent, "session": format!("s-{agent}")},
            }),
        )
        .await;
    r.id.unwrap()
}

/// A list page, decoded (it must succeed).
async fn list(s: &Srv, query: &str) -> serde_json::Value {
    s.get_json(&format!("/api/v1/memories?{query}")).await
}

/// Waits (at most 20 s) until `query` lists `n` memories: a new memory is `pending` until the
/// judge has seen it.
async fn until_listed(s: &Srv, query: &str, n: u64) {
    let start = std::time::Instant::now();
    loop {
        let r = list(s, query).await;
        if r["total"].as_u64() == Some(n) {
            return;
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(20),
            "{query}: want {n}, got {r}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

fn ids_of(page: &serde_json::Value) -> Vec<String> {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect()
}

fn facet(page: &serde_json::Value, name: &str) -> Vec<(String, u64)> {
    page["facets"][name]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["value"].as_str().unwrap().to_string(),
                f["count"].as_u64().unwrap(),
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_memory_list_filters_pages_and_counts() {
    let s = Srv::start().await;
    let mut alpha = Vec::new();
    for i in 0..5 {
        alpha.push(
            note(
                &s,
                "alpha",
                &format!("alpha fact number {i}"),
                "fact",
                &["x"],
                "bot-a",
            )
            .await,
        );
    }
    for i in 0..2 {
        note(
            &s,
            "beta",
            &format!("beta decision {i}"),
            "decision",
            &["x", "y"],
            "bot-b",
        )
        .await;
    }
    until_listed(&s, "", 7).await;

    // Pages of 2 reach every memory of alpha once, newest first; the last page has no cursor.
    let mut seen = Vec::new();
    let mut query = "project=alpha&limit=2".to_string();
    loop {
        let page = list(&s, &query).await;
        assert_eq!(page["total"], 5);
        seen.extend(ids_of(&page));
        match page["next_cursor"].as_str() {
            Some(c) => {
                assert!(page.get("facets").is_none() || seen.len() == 2);
                query = format!("project=alpha&limit=2&cursor={}", url_enc(c));
            }
            None => break,
        }
    }
    alpha.reverse();
    assert_eq!(seen, alpha);

    // Facets: a filter's own counts leave its selection out; topics count within the list.
    let page = list(&s, "project=alpha").await;
    assert_eq!(
        facet(&page, "project"),
        vec![("alpha".into(), 5), ("beta".into(), 2)]
    );
    assert_eq!(facet(&page, "kind"), vec![("fact".into(), 5)]);
    assert_eq!(facet(&page, "topic"), vec![("x".into(), 5)]);
    assert_eq!(facet(&page, "author"), vec![("bot-a".into(), 5)]);
    assert_eq!(facet(&page, "session"), vec![("s-bot-a".into(), 5)]);
    assert_eq!(facet(&page, "status"), vec![("active".into(), 5)]);
    assert_eq!(facet(&page, "shared"), vec![("false".into(), 5)]);
    let item = &page["items"][0];
    assert_eq!(item["project"], "alpha");
    assert_eq!(item["shared"], false);
    assert!(item["snippet"].as_str().unwrap().starts_with("alpha fact"));

    // The other filters.
    assert_eq!(list(&s, "topic=x,y").await["total"], 2);
    assert_eq!(list(&s, "kind=decision,fact").await["total"], 7);
    assert_eq!(list(&s, "author=bot-b&session=s-bot-b").await["total"], 2);
    assert_eq!(
        list(&s, "since=2000-01-01&before=2999-01-01").await["total"],
        7
    );
    assert_eq!(list(&s, "before=2000-01-01").await["total"], 0);
    // This store holds private memories only.
    let team = list(&s, "shared=true").await;
    assert_eq!((team["total"].as_u64(), ids_of(&team).len()), (Some(0), 0));
    assert_eq!(list(&s, "shared=false").await["total"], 7);
    // Statuses: active by default, `all` includes the archived and trashed.
    let one = alpha[0].clone();
    let _: serde_json::Value = s
        .post_json(
            "/api/v1/update",
            &serde_json::json!({"id": one, "action": "forget"}),
        )
        .await;
    assert_eq!(list(&s, "").await["total"], 6);
    assert_eq!(list(&s, "status=trashed").await["total"], 1);
    assert_eq!(list(&s, "status=all").await["total"], 7);
    assert_eq!(list(&s, "status=active,trashed").await["total"], 7);
    // An unknown project lists nothing (its counts still show the others).
    let none = list(&s, "project=nowhere").await;
    assert_eq!(none["total"], 0);
    assert_eq!(facet(&none, "project").len(), 2);
    // `facets=false` leaves them out; a later page has none unless asked.
    assert!(list(&s, "facets=false").await.get("facets").is_none());

    // Bad input is a 400 that says what to send.
    for bad in [
        "status=gone",
        "kind=nope",
        "limit=0",
        "limit=201",
        "cursor=junk",
        "since=yesterday",
        "shared=maybe",
    ] {
        let r = s.get(&format!("/api/v1/memories?{bad}")).await;
        assert_eq!(r.status(), 400, "{bad}");
        let body: serde_json::Value = r.json().await.unwrap();
        assert_eq!(body["kind"], "invalid", "{bad}: {body}");
    }
}

fn url_enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

async fn bulk(s: &Srv, body: serde_json::Value) -> serde_json::Value {
    s.post_json("/api/v1/memories/bulk", &body).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bulk_change_is_one_group_that_one_undo_reverses() {
    let s = Srv::start().await;
    let mut ids = Vec::new();
    for i in 0..3 {
        ids.push(
            note(
                &s,
                "alpha",
                &format!("bulk subject {i}"),
                "fact",
                &["x"],
                "bot-a",
            )
            .await,
        );
    }
    until_listed(&s, "project=alpha", 3).await;

    // Archive three and one id that does not exist: three change, one fails, nothing else.
    let mut asked = ids.clone();
    asked.push("NOPE".into());
    let r = bulk(&s, serde_json::json!({"action": "archive", "ids": asked})).await;
    assert_eq!(r["changed"].as_array().unwrap().len(), 3, "{r}");
    assert_eq!(r["failed"][0]["id"], "NOPE", "{r}");
    assert!(r["failed"][0]["error"].as_str().unwrap().contains("NOPE"));
    let group = r["group"].as_str().unwrap().to_string();
    let event = r["event_id"].as_str().unwrap().to_string();
    assert_eq!(list(&s, "status=archived").await["total"], 3);
    // Every change is one event of the same group.
    for id in &ids {
        let evs: Vec<EventRow> = s.get_json(&format!("/api/v1/events?target_id={id}")).await;
        assert_eq!(evs[0].action, "memory.archive");
        assert_eq!(evs[0].group_id.as_deref(), Some(group.as_str()));
    }
    // One undo reverses all three.
    let u: UndoResponse = s
        .post_json("/api/v1/undo", &serde_json::json!({"event_id": event}))
        .await;
    assert!(u.undone, "{}", u.message);
    assert_eq!(u.reverted.len(), 3);
    assert_eq!(list(&s, "project=alpha").await["total"], 3);
    assert_eq!(list(&s, "status=archived").await["total"], 0);

    // A memory already as asked records nothing.
    let r = bulk(
        &s,
        serde_json::json!({"action": "restore", "ids": [ids[0]]}),
    )
    .await;
    assert_eq!(r["unchanged"], serde_json::json!([ids[0]]), "{r}");
    assert!(
        r.get("event_id").is_none() && r.get("group").is_none(),
        "{r}"
    );

    // Retag: add one topic, take one away.
    let r = bulk(
        &s,
        serde_json::json!({"action": "retag", "ids": [ids[0], ids[1]], "add_topics": ["Alula Bot"], "remove_topics": ["x"]}),
    )
    .await;
    assert_eq!(r["changed"].as_array().unwrap().len(), 2, "{r}");
    assert_eq!(list(&s, "topic=alula-bot").await["total"], 2);
    assert_eq!(list(&s, "topic=x").await["total"], 1);

    // Move two into a project that does not exist yet; undo takes them back and drops it.
    let r = bulk(
        &s,
        serde_json::json!({"action": "move", "ids": [ids[0], ids[1]], "project": "Gamma Lab"}),
    )
    .await;
    assert_eq!(r["changed"].as_array().unwrap().len(), 2, "{r}");
    assert_eq!(list(&s, "project=gamma-lab").await["total"], 2);
    let u: UndoResponse = s
        .post_json(
            "/api/v1/undo",
            &serde_json::json!({"event_id": r["event_id"]}),
        )
        .await;
    assert!(u.undone, "{}", u.message);
    assert_eq!(list(&s, "project=alpha").await["total"], 3);
    let projects: serde_json::Value = s.get_json("/api/v1/projects").await;
    assert!(!projects.to_string().contains("gamma-lab"), "{projects}");

    // Forget, then restore.
    let r = bulk(&s, serde_json::json!({"action": "forget", "ids": [ids[2]]})).await;
    assert_eq!(r["changed"], serde_json::json!([ids[2]]));
    assert_eq!(list(&s, "status=trashed").await["total"], 1);
    let r = bulk(
        &s,
        serde_json::json!({"action": "restore", "ids": [ids[2]]}),
    )
    .await;
    assert_eq!(r["changed"], serde_json::json!([ids[2]]));
    assert_eq!(list(&s, "status=trashed").await["total"], 0);

    // Requests that cannot be right are refused whole; nothing changes.
    for bad in [
        serde_json::json!({"action": "archive", "ids": []}),
        serde_json::json!({"action": "move", "ids": [ids[0]]}),
        serde_json::json!({"action": "retag", "ids": [ids[0]]}),
        serde_json::json!({"action": "archive", "ids": [ids[0]], "project": "beta"}),
        serde_json::json!({"action": "forget", "ids": [ids[0]], "add_topics": ["z"]}),
        serde_json::json!({"action": "purge", "ids": [ids[0]]}),
        serde_json::json!({"action": "edit", "ids": [ids[0]]}),
    ] {
        let r = s.post("/api/v1/memories/bulk", &bad).await;
        assert_eq!(r.status(), 400, "{bad}");
    }
    assert_eq!(list(&s, "project=alpha").await["total"], 3);
    let too_many: Vec<String> = (0..1001).map(|i| format!("id{i}")).collect();
    let r = s
        .post(
            "/api/v1/memories/bulk",
            &serde_json::json!({"action": "archive", "ids": too_many}),
        )
        .await;
    assert_eq!(r.status(), 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_export_follows_the_filter_and_leaves_secrets_out() {
    let s = Srv::start_with(quiet()).await;
    // Stored as written: the person turned redaction off (the export still leaves it out).
    let _: serde_json::Value = ok_json(
        s.patch(
            "/api/v1/settings",
            &serde_json::json!({"privacy.redact": false}),
        )
        .await,
    )
    .await;
    let secret = note(
        &s,
        "alpha",
        "staging login\npassword = hunter22xyz",
        "howto",
        &[],
        "bot-a",
    )
    .await;
    let plain = note(
        &s,
        "alpha",
        "the deploy runs on fridays",
        "fact",
        &["ops"],
        "bot-a",
    )
    .await;
    note(&s, "beta", "beta only", "fact", &[], "bot-b").await;
    until_listed(&s, "", 3).await;

    let e: serde_json::Value = s.get_json("/api/v1/memories/export?project=alpha").await;
    assert_eq!(e["count"], 2);
    assert_eq!(e["truncated"], false);
    assert_eq!(e["redacted"], serde_json::json!([secret]));
    let text = e.to_string();
    assert!(!text.contains("hunter22xyz"), "{text}");
    assert!(text.contains("[REDACTED:"), "{text}");
    assert!(text.contains("the deploy runs on fridays"));
    assert!(!text.contains("beta only"));
    let ids: Vec<&str> = e["memories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![plain.as_str(), secret.as_str()]);

    let r = s
        .get("/api/v1/memories/export?project=alpha&format=markdown")
        .await;
    assert_eq!(r.status(), 200);
    assert!(
        r.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/markdown")
    );
    let md = r.text().await.unwrap();
    assert!(md.starts_with("# Alice export"), "{md}");
    assert!(md.contains("- Filter: project=alpha"), "{md}");
    assert!(md.contains("## the deploy runs on fridays"), "{md}");
    assert!(md.contains("- topics: ops"), "{md}");
    assert!(!md.contains("hunter22xyz"), "{md}");
    assert!(!md.contains("beta only"), "{md}");
    // The stored memory itself is not changed by an export.
    let got: GetResponse = s
        .post_json("/api/v1/get", &serde_json::json!({"ids": [secret]}))
        .await;
    assert!(got.memories[0].memory.body.contains("hunter22xyz"));

    let bad = s.get("/api/v1/memories/export?format=pdf").await;
    assert_eq!(bad.status(), 400);
}

// ---- Review T-508 of T-492 (AL-1/AL-3/AL-6): proofs for the bulk, undo and export findings.

/// Every field of a memory that a bulk may change, by id (via `/api/v1/get`).
async fn state_of(
    s: &Srv,
    ids: &[String],
) -> Vec<(String, String, String, Vec<String>, String, String)> {
    let got: GetResponse = s
        .post_json("/api/v1/get", &serde_json::json!({ "ids": ids }))
        .await;
    let mut out: Vec<_> = got
        .memories
        .into_iter()
        .map(|f| {
            let m = f.memory;
            let mut topics = m.topics.clone();
            topics.sort();
            (
                m.id,
                m.project,
                m.status.as_str().to_string(),
                topics,
                m.title,
                m.body,
            )
        })
        .collect();
    out.sort();
    out
}

async fn undo_ok(s: &Srv, event: &serde_json::Value) {
    let u: UndoResponse = s
        .post_json("/api/v1/undo", &serde_json::json!({ "event_id": event }))
        .await;
    assert!(u.undone, "{}", u.message);
}

/// A chain of mixed bulks (archive, forget, restore, retag, move into a new project), undone
/// newest first, gives back every memory exactly as it was, and drops the placeholder project.
#[tokio::test(flavor = "multi_thread")]
async fn review_mixed_bulks_undo_back_to_the_start() {
    let s = Srv::start().await;
    let mut ids = Vec::new();
    for i in 0..6 {
        ids.push(
            note(
                &s,
                "alpha",
                &format!("mixed bulk subject {i}"),
                "fact",
                &["x", "keep"],
                "bot-a",
            )
            .await,
        );
    }
    until_listed(&s, "project=alpha", 6).await;
    let start = state_of(&s, &ids).await;
    let mut groups = Vec::new();
    let r = bulk(
        &s,
        serde_json::json!({"action": "archive", "ids": [ids[0], ids[1]]}),
    )
    .await;
    groups.push(r["event_id"].clone());
    let r = bulk(
        &s,
        serde_json::json!({"action": "forget", "ids": [ids[2], ids[3]]}),
    )
    .await;
    groups.push(r["event_id"].clone());
    // Restore over a mix: two archived, one trashed, one already active (unchanged).
    let r = bulk(
        &s,
        serde_json::json!({"action": "restore", "ids": [ids[0], ids[1], ids[2], ids[4]]}),
    )
    .await;
    assert_eq!(r["changed"].as_array().unwrap().len(), 3, "{r}");
    assert_eq!(r["unchanged"], serde_json::json!([ids[4]]), "{r}");
    groups.push(r["event_id"].clone());
    let r = bulk(
        &s,
        serde_json::json!({"action": "retag", "ids": ids, "add_topics": ["Review Tag"], "remove_topics": ["x"]}),
    )
    .await;
    assert_eq!(r["changed"].as_array().unwrap().len(), 6, "{r}");
    groups.push(r["event_id"].clone());
    // Move all six (one is in the trash) into a project that does not exist yet.
    let r = bulk(
        &s,
        serde_json::json!({"action": "move", "ids": ids, "project": "Delta Review"}),
    )
    .await;
    assert_eq!(r["changed"].as_array().unwrap().len(), 6, "{r}");
    groups.push(r["event_id"].clone());
    assert_eq!(
        list(&s, "project=delta-review&status=all").await["total"],
        6
    );
    for g in groups.iter().rev() {
        undo_ok(&s, g).await;
    }
    assert_eq!(state_of(&s, &ids).await, start);
    let projects: serde_json::Value = s.get_json("/api/v1/projects").await;
    assert!(!projects.to_string().contains("delta-review"), "{projects}");
}

/// An item whose change fails inside the writer (its topics would go over the limit) leaves no
/// trace: no event, no change; the others of the bulk change and undo as one group.
#[tokio::test(flavor = "multi_thread")]
async fn review_a_failing_item_rolls_back_alone() {
    let s = Srv::start().await;
    let full: Vec<String> = (0..20).map(|i| format!("t{i}")).collect();
    let full_refs: Vec<&str> = full.iter().map(String::as_str).collect();
    let crowded = note(
        &s,
        "alpha",
        "a memory with twenty topics",
        "fact",
        &full_refs,
        "bot-a",
    )
    .await;
    let a = note(
        &s,
        "alpha",
        "an ordinary memory one",
        "fact",
        &["x"],
        "bot-a",
    )
    .await;
    let b = note(
        &s,
        "alpha",
        "an ordinary memory two",
        "fact",
        &["x"],
        "bot-a",
    )
    .await;
    until_listed(&s, "project=alpha", 3).await;
    let before = state_of(&s, std::slice::from_ref(&crowded)).await;
    let evs_before: Vec<EventRow> = s
        .get_json(&format!("/api/v1/events?target_id={crowded}"))
        .await;
    let r = bulk(
        &s,
        serde_json::json!({"action": "retag", "ids": [a, crowded, b], "add_topics": ["one-more"]}),
    )
    .await;
    assert_eq!(r["changed"], serde_json::json!([a, b]), "{r}");
    assert_eq!(r["failed"][0]["id"], crowded, "{r}");
    assert_eq!(state_of(&s, std::slice::from_ref(&crowded)).await, before);
    let evs_after: Vec<EventRow> = s
        .get_json(&format!("/api/v1/events?target_id={crowded}"))
        .await;
    assert_eq!(evs_after.len(), evs_before.len());
    undo_ok(&s, &r["event_id"]).await;
    assert_eq!(list(&s, "topic=one-more").await["total"], 0);
}

/// A bulk while other writes run: nothing of either is lost, the bulk's group holds its own
/// changes only (one per memory), and a body edit of the same memories survives the retag.
#[tokio::test(flavor = "multi_thread")]
async fn review_a_bulk_beside_other_writes_loses_nothing() {
    let s = Arc::new(Srv::start().await);
    let mut ids = Vec::new();
    for i in 0..150 {
        ids.push(
            note(
                &s,
                "alpha",
                &format!("concurrent subject {i}"),
                "fact",
                &["x"],
                "bot-a",
            )
            .await,
        );
    }
    until_listed(&s, "project=alpha", 150).await;
    let edited: Vec<String> = ids.iter().step_by(5).cloned().collect();
    let bulk_task = {
        let s = s.clone();
        let ids = ids.clone();
        tokio::spawn(async move {
            bulk(
                &s,
                serde_json::json!({"action": "retag", "ids": ids, "add_topics": ["bulked"]}),
            )
            .await
        })
    };
    let mut others = Vec::new();
    for (n, id) in edited.iter().enumerate() {
        let s = s.clone();
        let id = id.clone();
        others.push(tokio::spawn(async move {
            let _: serde_json::Value = s
                .post_json(
                    "/api/v1/update",
                    &serde_json::json!({"id": id, "action": "edit", "body": format!("edited body {n}")}),
                )
                .await;
        }));
    }
    let mut new_ones = Vec::new();
    for n in 0..20 {
        let s = s.clone();
        new_ones.push(tokio::spawn(async move {
            note(
                &s,
                "beta",
                &format!("written during the bulk {n}"),
                "fact",
                &[],
                "bot-b",
            )
            .await
        }));
    }
    let r = bulk_task.await.unwrap();
    for o in others {
        o.await.unwrap();
    }
    for n in new_ones {
        n.await.unwrap();
    }
    assert_eq!(r["changed"].as_array().unwrap().len(), 150, "{r}");
    let group = r["group"].as_str().unwrap().to_string();
    until_listed(&s, "project=beta", 20).await;
    assert_eq!(list(&s, "topic=bulked").await["total"], 150);
    let after = state_of(&s, &edited).await;
    for (_, _, _, topics, _, body) in &after {
        assert!(topics.contains(&"bulked".to_string()), "{topics:?}");
        assert!(body.starts_with("edited body"), "{body}");
    }
    // The group: exactly one memory.edit per bulk memory, nothing else.
    let mut in_group = 0;
    for id in &ids {
        let evs: Vec<EventRow> = s.get_json(&format!("/api/v1/events?target_id={id}")).await;
        let mine: Vec<_> = evs
            .iter()
            .filter(|e| e.group_id.as_deref() == Some(group.as_str()))
            .collect();
        assert_eq!(mine.len(), 1, "{id}");
        assert_eq!(mine[0].action, "memory.edit");
        in_group += 1;
    }
    assert_eq!(in_group, 150);
}

/// The 1,000 cap: 1,000 distinct ids are taken, 1,001 refused, and a request with many distinct
/// ids is refused at once (finding F3: the repeats were dropped with a scan per id before the
/// cap was checked, 80,000 ids took 12.6 s).
#[tokio::test(flavor = "multi_thread")]
async fn review_the_bulk_cap_and_the_cost_of_refusing_a_huge_list() {
    let s = Srv::start().await;
    let thousand: Vec<String> = (0..1000).map(|i| format!("NOPE{i:05}")).collect();
    let r = bulk(
        &s,
        serde_json::json!({"action": "archive", "ids": thousand}),
    )
    .await;
    assert_eq!(r["failed"].as_array().unwrap().len(), 1000);
    let over: Vec<String> = (0..1001).map(|i| format!("NOPE{i:05}")).collect();
    let r = s
        .post(
            "/api/v1/memories/bulk",
            &serde_json::json!({"action": "archive", "ids": over}),
        )
        .await;
    assert_eq!(r.status(), 400);
    for n in [10_000usize, 40_000, 80_000] {
        let many: Vec<String> = (0..n)
            .map(|i| format!("01ZZZZZZZZZZZZZZZZZZ{i:06}"))
            .collect();
        let t = std::time::Instant::now();
        let r = s
            .post(
                "/api/v1/memories/bulk",
                &serde_json::json!({"action": "archive", "ids": many}),
            )
            .await;
        let took = t.elapsed();
        eprintln!(
            "REVIEW bulk of {n} distinct ids refused in {took:?} (status {})",
            r.status()
        );
        assert_eq!(r.status(), 400);
        // Refused at the 1,001st distinct id: the time is the request's transfer and parse.
        assert!(took < std::time::Duration::from_secs(2), "{took:?}");
    }
}

/// A bulk move is screened per item as the single move is: out of a cloud-denied project into
/// an allowed one is refused, and a destination in block mode refuses a memory holding a secret.
#[tokio::test(flavor = "multi_thread")]
async fn review_a_bulk_move_checks_the_destination_privacy() {
    let s = Srv::start_with(quiet()).await;
    let _: serde_json::Value = ok_json(
        s.patch(
            "/api/v1/settings",
            &serde_json::json!({"privacy.redact": false}),
        )
        .await,
    )
    .await;
    let secret = note(
        &s,
        "alpha",
        "staging login\npassword = hunter22xyz",
        "howto",
        &[],
        "bot-a",
    )
    .await;
    let plain = note(&s, "alpha", "plain alpha note", "fact", &[], "bot-a").await;
    let denied = note(&s, "gamma", "gamma is kept local", "fact", &[], "bot-a").await;
    note(&s, "beta", "beta exists", "fact", &[], "bot-b").await;
    until_listed(&s, "", 4).await;
    let _: serde_json::Value = ok_json(
        s.patch(
            "/api/v1/settings",
            &serde_json::json!({"privacy.redact": true, "privacy.redact_mode": "block", "privacy.cloud_denied_projects": ["gamma"]}),
        )
        .await,
    )
    .await;
    let r = bulk(
        &s,
        serde_json::json!({"action": "move", "ids": [secret, plain, denied], "project": "beta"}),
    )
    .await;
    eprintln!("REVIEW move screening: {r}");
    assert_eq!(r["changed"], serde_json::json!([plain]), "{r}");
    let failed: Vec<&str> = r["failed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["id"].as_str().unwrap())
        .collect();
    assert!(
        failed.contains(&secret.as_str()) && failed.contains(&denied.as_str()),
        "{r}"
    );
    assert_eq!(list(&s, "project=beta").await["total"], 2);
}

/// "An export never holds a secret": a project's own `.alice.toml` pattern is applied too
/// (finding F2: the export used the global rules only).
#[tokio::test(flavor = "multi_thread")]
async fn review_export_applies_the_projects_own_patterns() {
    let s = Srv::start_with(quiet()).await;
    let _: serde_json::Value = ok_json(
        s.patch(
            "/api/v1/settings",
            &serde_json::json!({"privacy.redact": false}),
        )
        .await,
    )
    .await;
    // Written before the project had its rule (stored as written: privacy.redact is off)...
    let id = note(
        &s,
        "alpha",
        "the customer ticket is TCK-998877 for the bank",
        "fact",
        &[],
        "bot-a",
    )
    .await;
    until_listed(&s, "project=alpha", 1).await;
    let got: GetResponse = s
        .post_json("/api/v1/get", &serde_json::json!({"ids": [id]}))
        .await;
    assert!(got.memories[0].memory.body.contains("TCK-998877"));
    // ...then the project adds a pattern for it: a later write of this text would be redacted.
    let dir = s._d.path().join("alpha");
    std::fs::write(
        dir.join(".alice.toml"),
        "[privacy]\ncustom_patterns = [{ name = \"ticket\", regex = \"TCK-[0-9]{4,}\" }]\n",
    )
    .unwrap();
    let again = note(
        &s,
        "alpha",
        "a later note about TCK-112233",
        "fact",
        &[],
        "bot-a",
    )
    .await;
    let got: GetResponse = s
        .post_json("/api/v1/get", &serde_json::json!({"ids": [again]}))
        .await;
    eprintln!(
        "REVIEW later write stored as: {}",
        got.memories[0].memory.body
    );
    assert!(
        !got.memories[0].memory.body.contains("TCK-112233"),
        "the rule is live"
    );
    let e: serde_json::Value = s.get_json("/api/v1/memories/export?project=alpha").await;
    let text = e.to_string();
    assert!(
        !text.contains("TCK-998877"),
        "the project's secret is in the export: {text}"
    );
}

/// Child role of `review_kill_mid_bulk_leaves_all_or_nothing`: runs only with REVIEW_CHILD_HOME.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "child process of review_kill_mid_bulk_leaves_all_or_nothing"]
async fn review_kill_child() {
    let Ok(home) = std::env::var("REVIEW_CHILD_HOME") else {
        return;
    };
    let home = AliceHome::new(std::path::PathBuf::from(&home));
    let svc = Service::start(
        home.clone(),
        &|| Ok(Arc::new(FakeEmbedder::new(384)) as Arc<dyn Embedder>),
        ServiceOptions {
            settings_env: Some(Vec::new()),
            ..Default::default()
        },
    )
    .unwrap();
    let dir = home.root().join("work").join("alpha");
    std::fs::create_dir_all(&dir).unwrap();
    let mut tasks = Vec::new();
    for i in 0..1000 {
        let svc = svc.clone();
        let cwd = dir.to_string_lossy().into_owned();
        tasks.push(tokio::spawn(async move {
            svc.remember(RememberRequest {
                content: format!("kill test memory number {i} with some words"),
                kind: Some(alice_core::model::Kind::Fact),
                cwd: Some(cwd),
                ..Default::default()
            })
            .await
            .unwrap()
            .id
            .unwrap()
        }));
    }
    let mut ids = Vec::new();
    for t in tasks {
        ids.push(t.await.unwrap());
    }
    println!("REVIEW-BULK-START");
    let t = std::time::Instant::now();
    let req: alice_daemon::service::browse::BulkRequest =
        serde_json::from_value(serde_json::json!({"action": "archive", "ids": ids})).unwrap();
    let r = svc
        .bulk_update(req, &alice_daemon::gate::Audience::default())
        .await
        .unwrap();
    println!("REVIEW-BULK-DONE {} in {:?}", r.changed.len(), t.elapsed());
    tokio::time::sleep(std::time::Duration::from_secs(600)).await;
}

/// SIGKILL of the daemon in the middle of a 1,000-memory bulk: after a restart the store holds
/// all of it or none of it (memories and events agree), never a part.
#[test]
fn review_kill_mid_bulk_leaves_all_or_nothing() {
    use std::io::BufRead;
    let exe = std::env::current_exe().unwrap();
    let mut seen = Vec::new();
    for delay_ms in [0u64, 30, 100, 200, 400, 800, 3_000] {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut child = std::process::Command::new(&exe)
            .args([
                "review_kill_child",
                "--exact",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("REVIEW_CHILD_HOME", &home)
            .env_remove("ALICE_HOME")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let out = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        loop {
            let l = rx
                .recv_timeout(std::time::Duration::from_secs(120))
                .expect("child starts the bulk");
            if l.contains("REVIEW-BULK-START") {
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        child.kill().unwrap(); // SIGKILL
        child.wait().unwrap();
        let done_line = rx.try_iter().find(|l| l.contains("REVIEW-BULK-DONE"));
        // Reopen: the service starts on the killed store.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let ah = AliceHome::new(home.clone());
        let svc = rt.block_on(async {
            Service::start(
                ah.clone(),
                &|| Ok(Arc::new(FakeEmbedder::new(384)) as Arc<dyn Embedder>),
                ServiceOptions {
                    settings_env: Some(Vec::new()),
                    ..Default::default()
                },
            )
            .unwrap()
        });
        let c = rusqlite::Connection::open(ah.db()).unwrap();
        c.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
        let archived: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM memories WHERE status = 'archived'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let events: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM events WHERE action = 'memory.archive'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let total: i64 = c
            .query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0))
            .unwrap();
        eprintln!(
            "REVIEW kill after {delay_ms} ms: done_line={done_line:?} archived={archived} events={events} total={total}"
        );
        assert_eq!(total, 1000);
        assert!(archived == 0 || archived == 1000, "half a bulk: {archived}");
        assert_eq!(archived, events);
        seen.push(archived);
        drop(c);
        drop(svc);
        drop(rt);
    }
    // The kill landed both before and after the commit at least once, or the proof is empty.
    assert!(seen.contains(&0) && seen.contains(&1000), "{seen:?}");
}

/// Undo of a bulk is all or nothing: when one memory of the group changed since, the undo asks
/// (a review item) and none of the others is reverted.
#[tokio::test(flavor = "multi_thread")]
async fn review_undo_of_a_bulk_after_one_later_change_reverts_none() {
    let s = Srv::start().await;
    let mut ids = Vec::new();
    for i in 0..3 {
        ids.push(
            note(
                &s,
                "alpha",
                &format!("undo conflict subject {i}"),
                "fact",
                &["x"],
                "bot-a",
            )
            .await,
        );
    }
    until_listed(&s, "project=alpha", 3).await;
    let r = bulk(&s, serde_json::json!({"action": "archive", "ids": ids})).await;
    let _: serde_json::Value = s
        .post_json(
            "/api/v1/update",
            &serde_json::json!({"id": ids[1], "action": "edit", "body": "changed after the bulk"}),
        )
        .await;
    let u: UndoResponse = s
        .post_json(
            "/api/v1/undo",
            &serde_json::json!({"event_id": r["event_id"]}),
        )
        .await;
    eprintln!(
        "REVIEW undo after a later change: undone={} {}",
        u.undone, u.message
    );
    assert!(!u.undone);
    assert_eq!(list(&s, "status=archived").await["total"], 3);
}
