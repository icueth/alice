//! Read guard A1, design §4.2 (ค): the time the fence and the read log add to `recall` (10
//! results), `context` and the session-start briefing. Two services with the same corpus, one
//! with A1 on (the defaults) and one with it off (`gate.related = "all"`, `gate.log = false`),
//! called in turn so that both see the same machine. Run on an idle machine, in release:
//!
//! `cargo test --release -p alice-daemon --test read_guard_latency -- --ignored --nocapture`
//!
//! `ALICE_GATE_BENCH_CALLS` sets the calls per kind (default 400).

use alice_core::api::*;
use alice_core::embed::{Embedder, FakeEmbedder};
use alice_core::project::ProjectRef;
use alice_daemon::gate::{Audience, Channel};
use alice_daemon::paths::AliceHome;
use alice_daemon::service::{Service, ServiceOptions};
use std::sync::Arc;
use std::time::{Duration, Instant};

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

const PROJECTS: [&str; 3] = ["alpha", "beta", "gamma"];
const PER_PROJECT: usize = 300;
const WORDS: [&str; 20] = [
    "config", "deploy", "server", "token", "cache", "build", "release", "schema", "index", "queue",
    "worker", "lease", "backup", "proxy", "router", "socket", "thread", "driver", "parser",
    "logger",
];

async fn corpus(d: &std::path::Path, env: &[(&str, &str)]) -> Arc<Service> {
    let svc = Service::start(
        AliceHome::new(d.join("home")),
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
    let c = rusqlite::Connection::open(svc.home().db()).unwrap();
    c.busy_timeout(Duration::from_secs(30)).unwrap();
    for (i, w) in WORDS.iter().enumerate() {
        c.execute(
            "INSERT INTO entities (id, name, created_at) VALUES (?1, ?2, '2026-10-13T00:00:00.000Z')",
            rusqlite::params![format!("E{i}"), w],
        )
        .unwrap();
    }
    for p in PROJECTS {
        let cwd = d.join(p);
        std::fs::create_dir_all(&cwd).unwrap();
        for n in 0..PER_PROJECT {
            let (a, b, k) = (WORDS[n % 20], WORDS[(n * 7 + 3) % 20], n % 5);
            let id = svc
                .remember(RememberRequest {
                    content: format!(
                        "{p} note {n}: the {a} talks to the {b}; step {k} of the {p} runbook"
                    ),
                    kind: Some(alice_core::model::Kind::Fact),
                    cwd: Some(cwd.to_string_lossy().into_owned()),
                    ..Default::default()
                })
                .await
                .unwrap()
                .id
                .unwrap();
            for e in [n % 20, (n * 7 + 3) % 20, (n * 3 + 1) % 20] {
                c.execute(
                    "INSERT OR IGNORE INTO mentions (memory_id, entity_id) VALUES (?1, ?2)",
                    rusqlite::params![id, format!("E{e}")],
                )
                .unwrap();
            }
        }
    }
    svc
}

fn pct(v: &mut [Duration], p: f64) -> f64 {
    v.sort();
    let i = ((v.len() as f64 * p).ceil() as usize).clamp(1, v.len()) - 1;
    v[i].as_secs_f64() * 1000.0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement: run in release on an idle machine"]
async fn added_latency_of_the_fence_and_the_log() {
    let calls: usize = std::env::var("ALICE_GATE_BENCH_CALLS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(400);
    let d_on = tempfile::tempdir().unwrap();
    let d_off = tempfile::tempdir().unwrap();
    // `ALICE_GATE_BENCH_ON="ALICE_GATE_LOG=false"` (say) measures one part alone.
    let on_env: Vec<(String, String)> = std::env::var("ALICE_GATE_BENCH_ON")
        .unwrap_or_default()
        .split(',')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    let on_env: Vec<(&str, &str)> = on_env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let on = corpus(d_on.path(), &on_env).await;
    let off = corpus(
        d_off.path(),
        &[("ALICE_GATE_RELATED", "all"), ("ALICE_GATE_LOG", "false")],
    )
    .await;
    let aud = Audience {
        channel: Channel::Mcp,
        client: Some("bench".into()),
        session: Some("bench-1".into()),
        ..Audience::default()
    };
    let cwd = |d: &tempfile::TempDir| Some(d.path().join("alpha").to_string_lossy().into_owned());
    type Kind = &'static str;
    let kinds: [Kind; 4] = ["recall(10)", "context", "briefing", "events(500)"];
    let mut t: std::collections::BTreeMap<(Kind, bool), Vec<Duration>> = Default::default();
    let warmup = 30;
    let mut related_on = 0usize;
    let mut related_off = 0usize;
    for i in 0..(calls + warmup) {
        for kind in kinds {
            // Alternate which one goes first, so neither always meets a warm cache.
            let order = if i % 2 == 0 {
                [true, false]
            } else {
                [false, true]
            };
            for is_on in order {
                let (svc, d) = if is_on { (&on, &d_on) } else { (&off, &d_off) };
                let start = Instant::now();
                match kind {
                    "recall(10)" => {
                        let r = svc
                            .recall_for(
                                RecallRequest {
                                    query: format!("{} {}", WORDS[i % 20], WORDS[(i + 5) % 20]),
                                    cwd: cwd(d),
                                    limit: Some(10),
                                    ..Default::default()
                                },
                                &aud,
                            )
                            .await
                            .unwrap();
                        if i >= warmup {
                            let n = r.text.clone().unwrap_or_default().matches("\n- ").count();
                            if is_on {
                                related_on += n;
                            } else {
                                related_off += n;
                            }
                        }
                    }
                    "context" => {
                        svc.context_for(
                            ContextRequest {
                                cwd: cwd(d),
                                ..Default::default()
                            },
                            &aud,
                        )
                        .await
                        .unwrap();
                    }
                    "events(500)" => {
                        // The largest answer `record_json` counts on the answer's path.
                        let ev = svc
                            .events_for(
                                EventsRequest {
                                    limit: Some(500),
                                    ..Default::default()
                                },
                                &aud,
                            )
                            .await
                            .unwrap();
                        assert_eq!(ev.len(), 500);
                    }
                    _ => {
                        svc.capture_briefing_for(
                            BriefingQuery {
                                source: Some("startup".into()),
                                cwd: cwd(d),
                                ..Default::default()
                            },
                            &aud,
                        )
                        .await
                        .unwrap();
                    }
                }
                if i >= warmup {
                    t.entry((kind, is_on)).or_default().push(start.elapsed());
                }
            }
        }
    }
    on.flush_gate_log().await.unwrap();
    let st = on.gate_log_status();
    println!(
        "calls per kind: {calls}; corpus: {} memories in {} projects; log rows written: {} (failed {}, dropped {})",
        PER_PROJECT * PROJECTS.len(),
        PROJECTS.len(),
        st.written,
        st.failed,
        st.dropped
    );
    println!("related lines shown: on {related_on}, off {related_off}");
    println!("| call | off p50 | on p50 | added p50 | off p99 | on p99 | added p99 |");
    println!("|---|---|---|---|---|---|---|");
    for kind in kinds {
        let mut a = t.remove(&(kind, false)).unwrap();
        let mut b = t.remove(&(kind, true)).unwrap();
        let (a50, a99, b50, b99) = (
            pct(&mut a, 0.5),
            pct(&mut a, 0.99),
            pct(&mut b, 0.5),
            pct(&mut b, 0.99),
        );
        println!(
            "| {kind} | {a50:.2} ms | {b50:.2} ms | {:+.2} ms | {a99:.2} ms | {b99:.2} ms | {:+.2} ms |",
            b50 - a50,
            b99 - a99
        );
    }
    assert_eq!(st.failed + st.dropped, 0);
    println!("on: {on_env:?}");
}
