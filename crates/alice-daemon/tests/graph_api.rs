//! AL-4: the project counts, entities, project links and graph routes, and the project that
//! `get` and `recall` add to their links and related memories for the HTTP API only.

use alice_core::api::*;
use alice_core::embed::{Embedder, FakeEmbedder};
use alice_daemon::gate::labels::LabelRequest;
use alice_daemon::gate::{Audience, Channel};
use alice_daemon::http::router;
use alice_daemon::paths::AliceHome;
use alice_daemon::service::{Service, ServiceOptions};
use serde_json::Value;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

struct Srv {
    _d: tempfile::TempDir,
    home: AliceHome,
    svc: Arc<Service>,
    port: u16,
    token: String,
    http: reqwest::Client,
}

impl Srv {
    async fn start() -> Srv {
        alice_daemon::install_tls();
        let d = tempfile::tempdir().unwrap();
        let home = AliceHome::new(d.path().to_path_buf());
        let opts = ServiceOptions {
            settings_env: Some(Vec::new()),
            ..ServiceOptions::default()
        };
        let svc = Service::start(
            home.clone(),
            &|| Ok(Arc::new(FakeEmbedder::new(384)) as Arc<dyn Embedder>),
            opts,
        )
        .unwrap();
        // Port 0: the system picks a free one, so no test meets a running Alice or another test.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "t".repeat(64);
        let app = router(svc.clone(), token.clone(), port, CancellationToken::new());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Srv {
            _d: d,
            home,
            svc,
            port,
            token,
            http: reqwest::Client::new(),
        }
    }
    async fn get(&self, p: &str) -> reqwest::Response {
        self.get_as(p, &[]).await
    }
    async fn get_as(&self, p: &str, headers: &[(&str, &str)]) -> reqwest::Response {
        let mut r = self
            .http
            .get(format!("http://127.0.0.1:{}{p}", self.port))
            .bearer_auth(&self.token);
        for (k, v) in headers {
            r = r.header(*k, *v);
        }
        r.send().await.unwrap()
    }
    async fn json(&self, p: &str) -> Value {
        let r = self.get(p).await;
        assert_eq!(r.status(), 200, "{p}");
        r.json().await.unwrap()
    }
    async fn remember(&self, project: &str, title: &str, content: &str) -> String {
        self.sql(|c| {
            c.execute(
                "INSERT OR IGNORE INTO projects (id, key, slug, name, created_at) VALUES (?1, ?2, ?3, ?3, '2026-12-01T00:00:00.000Z')",
                rusqlite::params![format!("P-{project}"), format!("path:/{project}"), project],
            )
            .unwrap();
        });
        let resp = self
            .http
            .post(format!("http://127.0.0.1:{}/api/v1/remember", self.port))
            .bearer_auth(&self.token)
            .json(&RememberRequest {
                content: content.into(),
                title: Some(title.into()),
                project: Some(project.into()),
                ..Default::default()
            })
            .send()
            .await
            .unwrap();
        let body = resp.text().await.unwrap();
        let r: RememberResponse =
            serde_json::from_str(&body).unwrap_or_else(|e| panic!("{e}: {body}"));
        r.id.unwrap()
    }
    /// Rows the daemon would write itself (links and mentions come from its judge).
    fn sql(&self, f: impl FnOnce(&rusqlite::Connection)) {
        let c = rusqlite::Connection::open(self.home.db()).unwrap();
        c.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
        f(&c);
    }
}

fn add_link(c: &rusqlite::Connection, a: &str, b: &str, t: &str) {
    c.execute(
        "INSERT INTO links (from_id, to_id, type, created_by, created_at) VALUES (?1, ?2, ?3, 't', '2026-12-01T00:00:00.000Z')",
        rusqlite::params![a, b, t],
    )
    .unwrap();
}

fn add_entity(c: &rusqlite::Connection, id: &str, name: &str, memories: &[&str]) {
    c.execute(
        "INSERT INTO entities (id, name, created_at) VALUES (?1, ?2, '2026-12-01T00:00:00.000Z')",
        rusqlite::params![id, name],
    )
    .unwrap();
    for m in memories {
        c.execute(
            "INSERT INTO mentions (memory_id, entity_id) VALUES (?1, ?2)",
            rusqlite::params![m, id],
        )
        .unwrap();
    }
}

#[tokio::test]
async fn the_page_reads_counts_entities_links_and_a_graph() {
    let s = Srv::start().await;
    let a1 = s.remember("alpha", "Alpha one", "alpha one body").await;
    let a2 = s.remember("alpha", "Alpha two", "alpha two body").await;
    let b1 = s.remember("beta", "Beta one", "beta one body").await;
    s.sql(|c| {
        add_link(c, &a1, &a2, "derived_from");
        add_link(c, &a1, &b1, "contradicts");
        add_entity(c, "E1", "Tokio", &[&a1, &b1]);
    });

    // Counts per project; the plain list is what it was.
    let counts = s.json("/api/v1/projects?counts=1").await;
    let by = |slug: &str| {
        counts
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["slug"] == slug)
            .unwrap()
            .clone()
    };
    assert_eq!(by("alpha")["memories"], 2);
    assert_eq!(by("beta")["memories"], 1);
    assert!(by("beta")["last_at"].is_string());
    let plain = s.json("/api/v1/projects").await;
    assert!(plain[0].get("memories").is_none());

    // Entities with the projects that use them.
    let e = s.json("/api/v1/entities?q=tok").await;
    assert_eq!(e[0]["name"], "Tokio");
    assert_eq!(e[0]["projects"], serde_json::json!(["alpha", "beta"]));
    let e = s.json("/api/v1/entities?project=beta").await;
    assert_eq!(e[0]["mentions"], 1);
    assert_eq!(s.get("/api/v1/entities?project=nope").await.status(), 404);

    // The lines between projects.
    let links = s.json("/api/v1/projects/links?project=alpha").await;
    assert!(
        links
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["type"] == "contradicts" && l["from"] == "alpha" && l["to"] == "beta")
    );

    // One layer: nodes with their project, edges flagged across projects, what is left.
    let g = s
        .json(&format!("/api/v1/graph?node={a1}&depth=1&limit=2"))
        .await;
    assert_eq!(g["center"], a1.as_str());
    assert_eq!(g["total"], 3);
    assert_eq!(g["remaining"], 1);
    let nodes = g["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 3); // the centre and two neighbours
    assert!(
        nodes
            .iter()
            .all(|n| n["id"] == a1.as_str() || n["project"].is_string() || n["kind"] == "entity")
    );
    let all = s.json(&format!("/api/v1/graph?node={a1}")).await;
    let cross: Vec<&Value> = all["edges"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["cross_project"] == true)
        .collect();
    assert_eq!(cross.len(), 1);
    assert_eq!(cross[0]["to"], b1.as_str());
    // A node that is not there, and a missing node, are refused.
    assert_eq!(s.get("/api/v1/graph?node=NOPE").await.status(), 404);
    assert_eq!(s.get("/api/v1/graph").await.status(), 400);
    let p = s.json("/api/v1/graph?node=project:alpha").await;
    assert_eq!(p["nodes"][0]["kind"], "project");
    assert_eq!(p["edges"][0]["cross_project"], true);

    // `get` and `recall` name the project of a link and of a related memory for HTTP.
    let got: Value = s
        .http
        .post(format!("http://127.0.0.1:{}/api/v1/get", s.port))
        .bearer_auth(&s.token)
        .json(&serde_json::json!({"ids": [a1]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let projects: Vec<&str> = got["memories"][0]["links"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["project"].as_str().unwrap())
        .collect();
    assert!(projects.contains(&"alpha") && projects.contains(&"beta"));
    // The MCP channel's answer is what it always was: no `project` on a link.
    let aud = Audience {
        channel: Channel::Mcp,
        ..Audience::default()
    };
    let mcp = s.svc.get_for(
        GetRequest {
            ids: vec![a1.clone()],
            include_provenance: false,
        },
        &aud,
    );
    let mcp = serde_json::to_value(mcp.await.unwrap().into_inner()).unwrap();
    assert!(mcp["memories"][0]["links"][0].get("project").is_none());
}

#[tokio::test]
async fn a_held_project_shows_its_label_not_its_title_in_the_graph() {
    let s = Srv::start().await;
    let a1 = s.remember("alpha", "Alpha one", "alpha one body").await;
    let b1 = s.remember("beta", "SECRETTITLE of beta", "beta body").await;
    s.sql(|c| {
        add_link(c, &a1, &b1, "relates_to");
        add_entity(c, "E9", "OnlyBetaThing", &[&b1]);
        add_entity(c, "E8", "Shared", &[&a1, &b1]);
    });
    s.svc
        .label(
            LabelRequest {
                project: Some("beta".into()),
                level: "outside".into(),
                hide_titles: true,
                ..LabelRequest::default()
            },
            &Audience {
                channel: Channel::Cli,
                ..Audience::default()
            },
        )
        .await
        .unwrap();
    // Ask about alpha's memory: beta's is a neighbour from outside the chat's project.
    let g = s
        .get(&format!("/api/v1/graph?node={a1}"))
        .await
        .text()
        .await
        .unwrap();
    assert!(!g.contains("SECRETTITLE"), "{g}");
    assert!(g.contains("Alpha one"));
    let e = s.get("/api/v1/entities").await.text().await.unwrap();
    assert!(!e.contains("OnlyBetaThing"), "{e}");
    assert!(e.contains("Shared"));
    // A held link does not name its project to a reader that does not see everything.
    let got = s
        .http
        .post(format!("http://127.0.0.1:{}/api/v1/get", s.port))
        .bearer_auth(&s.token)
        .json(&serde_json::json!({"ids": [a1]}))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!got.contains("\"project\":\"beta\""), "{got}");
}

/// The cost of the biggest answer a page may ask for: 200 nodes around one memory.
#[tokio::test]
async fn a_graph_of_200_nodes_answers_fast() {
    let s = Srv::start().await;
    let hub = s.remember("alpha", "Hub", "hub body").await;
    let mut others = Vec::new();
    for i in 0..230 {
        let project = if i % 3 == 0 { "beta" } else { "alpha" };
        others.push(
            s.remember(project, &format!("Node {i}"), &format!("node body {i}"))
                .await,
        );
    }
    s.sql(|c| {
        c.execute_batch("BEGIN").unwrap();
        for (i, o) in others.iter().enumerate() {
            add_link(c, &hub, o, "relates_to");
            if i % 2 == 0 {
                c.execute(
                    "INSERT OR IGNORE INTO entities (id, name, created_at) VALUES ('EH', 'Hub entity', '2026-12-01T00:00:00.000Z')",
                    [],
                )
                .unwrap();
                c.execute(
                    "INSERT OR IGNORE INTO mentions (memory_id, entity_id) VALUES (?1, 'EH')",
                    [o],
                )
                .unwrap();
            }
        }
        c.execute_batch("COMMIT").unwrap();
    });
    let url = format!("/api/v1/graph?node={hub}&limit=200");
    let first = s.json(&url).await;
    assert_eq!(first["nodes"].as_array().unwrap().len(), 201);
    assert_eq!(
        (first["total"].as_u64(), first["remaining"].as_u64()),
        (Some(230), Some(30))
    );
    let mut ms = Vec::new();
    for _ in 0..5 {
        let t = std::time::Instant::now();
        let g = s.json(&url).await;
        ms.push(t.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(g["nodes"].as_array().unwrap().len(), 201);
    }
    ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    eprintln!(
        "graph 200 nodes (debug build, loopback): min {:.1} ms, median {:.1} ms, max {:.1} ms",
        ms[0], ms[2], ms[4]
    );
    // A debug build with HTTP on loopback; a layer is one query per neighbour.
    assert!(ms[2] < 500.0, "median {} ms", ms[2]);
}

/// A person on their own (no team): the team list is empty and says so, and sharing is a
/// clear refusal, never a failure of the page.
#[tokio::test]
async fn without_a_team_the_list_is_empty_and_sharing_is_refused() {
    let s = Srv::start().await;
    let id = s
        .remember("alpha", "Plain note", "nothing secret here")
        .await;
    let list = s.json("/api/v1/team/memories").await;
    assert_eq!(list["configured"], false);
    assert_eq!(list["items"], serde_json::json!([]));
    let r = s
        .http
        .post(format!("http://127.0.0.1:{}/api/v1/memories/share", s.port))
        .bearer_auth(&s.token)
        .json(&serde_json::json!({ "id": id }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let body: Value = r.json().await.unwrap();
    assert!(body["error"].as_str().unwrap().contains("team"), "{body}");
    // The memory is still there.
    assert_eq!(s.json("/api/v1/projects?counts=1").await[0]["memories"], 1);
}

/// A credential is refused whether or not there is a team, and the answer never echoes it.
#[tokio::test]
async fn a_credential_is_never_shared() {
    let s = Srv::start().await;
    let secret = "AKIAIOSFODNN7EXAMPLE";
    let id = s.remember("alpha", "Cloud key", "plain words only").await;
    // Written under the redactor's nose, as an old memory could be.
    s.sql(|c| {
        c.execute(
            "UPDATE memories SET body = ?1 WHERE id = ?2",
            rusqlite::params![format!("the aws key is {secret} keep it"), id],
        )
        .unwrap();
    });
    let r = s
        .http
        .post(format!("http://127.0.0.1:{}/api/v1/memories/share", s.port))
        .bearer_auth(&s.token)
        .json(&serde_json::json!({ "id": id }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let text = r.text().await.unwrap();
    assert!(text.contains("credential"), "{text}");
    assert!(!text.contains(secret), "{text}");
}

// ---------------------------------------------------------------------------------------------
// T-509 security review of T-494 (AL-4). A test marked `#[ignore = "T-509 F…"]` fails on
// 0c81f4b and proves that finding; the others pass and prove what holds.

/// Marks memory `id` sensitive (held from every general read), as `alice label <id> sensitive`.
async fn mark_sensitive(s: &Srv, id: &str) {
    s.svc
        .label(
            LabelRequest {
                id: Some(id.into()),
                level: "sensitive".into(),
                ..LabelRequest::default()
            },
            &Audience {
                channel: Channel::Cli,
                ..Audience::default()
            },
        )
        .await
        .unwrap();
}

fn add_fact(c: &rusqlite::Connection, subject: &str, predicate: &str, object: &str, source: &str) {
    c.execute(
        "INSERT INTO relations (id, subject_id, predicate, object_entity_id, valid_from, source_memory_id, created_at, hlc)
         VALUES (?1, ?2, ?3, ?4, '2026-12-01T00:00:00.000Z', ?5, '2026-12-01T00:00:00.000Z', 'h')",
        rusqlite::params![format!("R-{predicate}"), subject, predicate, object, source],
    )
    .unwrap();
}

/// F1: a fact whose source memory is held keeps its predicate on the graph's fact edge, while
/// `/facts/query` holds the same fact (its predicate becomes `held`).
#[tokio::test]
#[ignore = "T-509 F1: fails on 0c81f4b (the graph shows a held fact's predicate)"]
async fn review_a_fact_from_a_held_memory_shows_no_predicate_in_the_graph() {
    let s = Srv::start().await;
    let open = s
        .remember("alpha", "Open note", "acme and vault9 are both here")
        .await;
    let held = s
        .remember("beta", "Held note", "the held fact's source")
        .await;
    s.sql(|c| {
        add_entity(c, "EA", "Acme", &[&open]);
        add_entity(c, "EB", "Vault9", &[&open]);
        add_fact(c, "EA", "stores_master_password_in", "EB", &held);
    });
    mark_sensitive(&s, &held).await;
    // The facts route holds it: the predicate is not shown.
    let facts = s
        .http
        .post(format!("http://127.0.0.1:{}/api/v1/facts/query", s.port))
        .bearer_auth(&s.token)
        .json(&serde_json::json!({"entity": "Acme"}))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        !facts.contains("stores_master_password_in"),
        "facts: {facts}"
    );
    // The graph must not show it either.
    let g = s.get("/api/v1/graph?node=EA").await.text().await.unwrap();
    assert!(!g.contains("stores_master_password_in"), "graph: {g}");
}

/// F2: `/entities?q=` matches names before the gate blanks them: a name only held memories
/// use answers a row (blank name) to a substring that is in it and none to one that is not,
/// so it can be read back one character at a time.
#[tokio::test]
#[ignore = "T-509 F2: fails on 0c81f4b (entities?q= is an oracle for held names)"]
async fn review_entity_search_is_no_oracle_for_a_held_name() {
    let s = Srv::start().await;
    let held = s.remember("beta", "Held", "held body").await;
    s.remember("alpha", "Open", "open body").await;
    s.sql(|c| add_entity(c, "EZ", "ZebraVaultKey", &[&held]));
    mark_sensitive(&s, &held).await;
    let hit = s.json("/api/v1/entities?q=zebrav").await;
    let miss = s.json("/api/v1/entities?q=zebrax").await;
    assert!(!hit.to_string().contains("ZebraVaultKey"), "{hit}");
    assert_eq!(
        hit.as_array().unwrap().len(),
        miss.as_array().unwrap().len(),
        "a guess that is in the held name must answer like one that is not: {hit} vs {miss}"
    );
}

/// What holds: a held memory gives no body anywhere in the graph (as centre and as a
/// neighbour), an entity named only by held memories is nameless, a project marked `outside
/// --hide-titles` shows no title, and with marks on no project is filled in `get`'s links. (A
/// `sensitive` memory's label is its title by design, so its title is not a canary here.)
#[tokio::test]
async fn review_held_bodies_names_and_hidden_titles_stay_out_of_graph_and_entities() {
    let s = Srv::start().await;
    let open = s.remember("alpha", "Open note", "open body").await;
    let held = s.remember("beta", "Held note", "CANARYBODY").await;
    let hidden = s.remember("gamma", "CANARYHIDDENTITLE", "gamma body").await;
    s.sql(|c| {
        add_link(c, &open, &held, "relates_to");
        add_link(c, &open, &hidden, "relates_to");
        add_entity(c, "EH", "CANARYENTITY", &[&held]);
    });
    mark_sensitive(&s, &held).await;
    s.svc
        .label(
            LabelRequest {
                project: Some("gamma".into()),
                level: "outside".into(),
                hide_titles: true,
                ..LabelRequest::default()
            },
            &Audience {
                channel: Channel::Cli,
                ..Audience::default()
            },
        )
        .await
        .unwrap();
    for p in [
        format!("/api/v1/graph?node={open}"),
        format!("/api/v1/graph?node={held}"),
        format!("/api/v1/graph?node={hidden}"),
        "/api/v1/graph?node=EH".to_string(),
        "/api/v1/graph?node=beta".to_string(),
        "/api/v1/graph?node=gamma".to_string(),
        "/api/v1/entities".to_string(),
        "/api/v1/entities?project=beta".to_string(),
        "/api/v1/projects?counts=1".to_string(),
        "/api/v1/projects/links".to_string(),
    ] {
        let t = s.get(&p).await.text().await.unwrap();
        for canary in ["CANARYBODY", "CANARYENTITY", "CANARYHIDDENTITLE"] {
            assert!(!t.contains(canary), "{p} leaks {canary}: {t}");
        }
    }
    let got = s
        .http
        .post(format!("http://127.0.0.1:{}/api/v1/get", s.port))
        .bearer_auth(&s.token)
        .json(&serde_json::json!({"ids": [open]}))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!got.contains("\"project\":\"beta\""), "{got}");
}

/// What holds: the caps. `limit` above 200 is 200 neighbours (plus the centre), an offset past
/// the end (even `usize::MAX`) gives no neighbour and `remaining` 0 without failing, and
/// `/entities` gives at most 200.
#[tokio::test]
async fn review_limits_and_offsets_stay_in_bounds() {
    let s = Srv::start().await;
    let hub = s.remember("alpha", "Hub", "hub body").await;
    let mut others = Vec::new();
    for i in 0..205 {
        others.push(
            s.remember("alpha", &format!("N{i}"), &format!("n body {i}"))
                .await,
        );
    }
    s.sql(|c| {
        c.execute_batch("BEGIN").unwrap();
        for (i, o) in others.iter().enumerate() {
            add_link(c, &hub, o, "relates_to");
            add_entity(c, &format!("E{i}"), &format!("Ent {i}"), &[o]);
        }
        c.execute_batch("COMMIT").unwrap();
    });
    let g = s
        .json(&format!("/api/v1/graph?node={hub}&limit=100000"))
        .await;
    assert_eq!(
        g["nodes"].as_array().unwrap().len(),
        201,
        "200 neighbours + the centre"
    );
    assert_eq!(
        (g["total"].as_u64(), g["remaining"].as_u64()),
        (Some(205), Some(5))
    );
    let tail = s
        .json(&format!("/api/v1/graph?node={hub}&limit=200&offset=200"))
        .await;
    assert_eq!(tail["nodes"].as_array().unwrap().len(), 6);
    assert_eq!(tail["remaining"], 0);
    for off in ["205", "1000", "18446744073709551615"] {
        let r = s
            .get(&format!("/api/v1/graph?node={hub}&offset={off}"))
            .await;
        assert_eq!(r.status(), 200, "offset {off}");
        let v: Value = r.json().await.unwrap();
        assert_eq!(
            v["nodes"].as_array().unwrap().len(),
            1,
            "only the centre: {v}"
        );
        assert_eq!(v["remaining"], 0);
    }
    let bad = s.get(&format!("/api/v1/graph?node={hub}&offset=-1")).await;
    assert_eq!(bad.status(), 400);
    let e = s.json("/api/v1/entities?limit=100000").await;
    assert_eq!(e.as_array().unwrap().len(), 200);
}

/// What holds: the HTTP API fills a link's project only for a reader that sees everything, and
/// the CLI channel (which the CLI's own output comes from) never gets it.
#[tokio::test]
async fn review_link_projects_are_http_only_and_not_for_the_cli() {
    let s = Srv::start().await;
    let a = s.remember("alpha", "A", "a body").await;
    let b = s.remember("beta", "B", "b body").await;
    s.sql(|c| add_link(c, &a, &b, "relates_to"));
    let post = |channel: Option<&'static str>| {
        let mut r = s
            .http
            .post(format!("http://127.0.0.1:{}/api/v1/get", s.port))
            .bearer_auth(&s.token)
            .json(&serde_json::json!({"ids": [a]}));
        if let Some(ch) = channel {
            r = r.header("x-alice-channel", ch);
        }
        r
    };
    let http = post(None).send().await.unwrap().text().await.unwrap();
    assert!(http.contains("\"project\":\"beta\""), "{http}");
    let cli = post(Some("cli"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!cli.contains("\"project\":\"beta\""), "{cli}");
    let svc = s
        .svc
        .get(GetRequest {
            ids: vec![a.clone()],
            include_provenance: false,
        })
        .await
        .unwrap();
    assert!(svc.memories[0].links.iter().all(|l| l.project.is_none()));
}
