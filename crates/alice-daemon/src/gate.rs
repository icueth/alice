//! Read guard, step A1 (design `alice-read-guard` §2.12, §2.13): who a read is for (the
//! audience, declared by the caller, never proof of anything) and the log of what each read gave
//! an agent's chat (`gate_log`: ids, projects, sizes; never content, never a query).
//!
//! The log is written off the answer's path: a read only appends rows to a bounded buffer
//! (rows over [`BUFFER_ROWS`] are counted and dropped), and a thread of its own hands them to
//! the writer in batches. A failed write never changes or delays an answer; `alice doctor`
//! reports it.
//!
//! ## Paths
//!
//! Each row names what was released ([`Path`], P1–P10) and how it left ([`Channel`]); the
//! channel-only codes of the design are the channels: P11 an MCP resource, P12 the `alice` CLI,
//! P13 the HTTP API called directly.
//!
//! ## Declaring the audience
//!
//! | What | HTTP / MCP header | Environment (stdio `alice mcp`, `alice hook`, the CLI) |
//! |---|---|---|
//! | channel | `X-Alice-Channel` (`mcp`, `resource`, `cli`, `hook`) | set by the program |
//! | client | `X-Alice-Client` (MCP: `clientInfo.name` wins) | set by the program |
//! | CLI | `X-Alice-Cli` | `ALICE_AUDIENCE_CLI` |
//! | provider | `X-Alice-Provider` | `ALICE_AUDIENCE_PROVIDER` |
//! | session | `X-Alice-Session` | `ALICE_AUDIENCE_SESSION` |
//! | pane | `X-Alice-Pane` | `ALICE_AUDIENCE_PANE` |
//!
//! A value is a short name: 1 to 64 characters of `A-Z a-z 0-9 . _ : # % + -`, and nothing the
//! secret detector would take for a credential. Anything else (a URL, a key, an e-mail address)
//! is not recorded.

use crate::writer::{WriteOp, WriterHandle};
use alice_core::error::Result;
use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

pub const CHANNEL_HEADER: &str = "x-alice-channel";
pub const CLIENT_HEADER: &str = "x-alice-client";
pub const CLI_HEADER: &str = "x-alice-cli";
pub const PROVIDER_HEADER: &str = "x-alice-provider";
pub const SESSION_HEADER: &str = "x-alice-session";
pub const PANE_HEADER: &str = "x-alice-pane";

pub const CLI_ENV: &str = "ALICE_AUDIENCE_CLI";
pub const PROVIDER_ENV: &str = "ALICE_AUDIENCE_PROVIDER";
pub const SESSION_ENV: &str = "ALICE_AUDIENCE_SESSION";
pub const PANE_ENV: &str = "ALICE_AUDIENCE_PANE";
/// The audience variables (not settings: `alice config` and `doctor` leave them alone).
pub const AUDIENCE_ENV: [&str; 4] = [CLI_ENV, PROVIDER_ENV, SESSION_ENV, PANE_ENV];

/// Rows waiting for the writer at most; more are dropped (and counted).
pub const BUFFER_ROWS: usize = 10_000;
/// The thread hands rows to the writer once this many wait, or after [`FLUSH_EVERY`].
const BATCH_ROWS: usize = 256;
const FLUSH_EVERY: Duration = Duration::from_millis(500);
/// The longest declared value kept.
const MAX_DECLARED_CHARS: usize = 64;

/// How a read left the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    /// An MCP tool (in the daemon at `/mcp`, or `alice mcp` on stdio).
    Mcp,
    /// An MCP resource (`memory://context`, `memory://m/<id>`): P11.
    Resource,
    /// The `alice` CLI: P12.
    Cli,
    /// An agent hook (`alice hook`, the tenant's `hook.sh`).
    Hook,
    /// The HTTP API, called by anything else: P13.
    #[default]
    Http,
    /// Alice's own use (tests, the team link, the briefing's inner context): not logged.
    Internal,
}

impl Channel {
    pub fn as_str(self) -> &'static str {
        match self {
            Channel::Mcp => "mcp",
            Channel::Resource => "resource",
            Channel::Cli => "cli",
            Channel::Hook => "hook",
            Channel::Http => "http",
            Channel::Internal => "internal",
        }
    }

    /// A declared channel; `internal` cannot be declared.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim() {
            "mcp" => Channel::Mcp,
            "resource" => Channel::Resource,
            "cli" => Channel::Cli,
            "hook" => Channel::Hook,
            "http" => Channel::Http,
            _ => return None,
        })
    }

    /// The design's code for a channel that has one (P11–P13).
    pub fn code(self) -> Option<&'static str> {
        match self {
            Channel::Resource => Some("P11"),
            Channel::Cli => Some("P12"),
            Channel::Http => Some("P13"),
            _ => None,
        }
    }
}

/// What a read released (design §1.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Path {
    /// `context`.
    P1,
    /// The `SessionStart` briefing.
    P2,
    /// `recall`, a saved memory.
    P3,
    /// `recall`, a raw transcript chunk.
    P4,
    /// `recall`, a related memory.
    P5,
    /// `get_memory`.
    P6,
    /// `query_facts`.
    P7,
    /// The answer of a write (`update_memory`).
    P8,
    /// The admin reads: `review_list`, review items, `stats`, the project list.
    P9,
    /// `mempalace_*`.
    P10,
    /// The change history (`alice history`, `/api/v1/events`, its stream): content with no
    /// code of its own, so its channel's code.
    History,
}

impl Path {
    /// The design's code. History has none of its own: its channel's (P11–P13), else P13.
    pub fn code(self, channel: Channel) -> &'static str {
        match self {
            Path::P1 => "P1",
            Path::P2 => "P2",
            Path::P3 => "P3",
            Path::P4 => "P4",
            Path::P5 => "P5",
            Path::P6 => "P6",
            Path::P7 => "P7",
            Path::P8 => "P8",
            Path::P9 => "P9",
            Path::P10 => "P10",
            Path::History => channel.code().unwrap_or("P13"),
        }
    }
}

/// What each MCP tool gives a chat, as logged ([`Path`]); `None`: a write or a control whose
/// answer holds no stored content (an id, a status, counts). `mempalace_*` tools are all P10.
/// A test fails when a registered tool is missing here.
pub const MCP_TOOLS: &[(&str, Option<Path>)] = &[
    ("recall", Some(Path::P3)),
    ("context", Some(Path::P1)),
    ("get_memory", Some(Path::P6)),
    ("query_facts", Some(Path::P7)),
    ("update_memory", Some(Path::P8)),
    ("review_list", Some(Path::P9)),
    ("stats", Some(Path::P9)),
    ("remember", None),
    ("assert_fact", None),
    ("review_resolve", None),
    ("merge_memories", None),
];

/// What each MCP resource gives (channel `resource`, P11), by URI or URI prefix.
pub const MCP_RESOURCES: &[(&str, Path)] =
    &[("memory://context", Path::P1), ("memory://m/", Path::P6)];

/// What each HTTP route gives, as logged (channel from `X-Alice-Channel`, else `http`, P13);
/// `None`: no stored content in the answer. A test fails when a route of `http::router` is
/// missing here, and another calls each logged one and finds its row.
pub const HTTP_ROUTES: &[(&str, Option<Path>)] = &[
    ("/api/v1/recall", Some(Path::P3)),
    ("/api/v1/context", Some(Path::P1)),
    ("/api/v1/capture/briefing", Some(Path::P2)),
    ("/api/v1/get", Some(Path::P6)),
    ("/api/v1/facts/query", Some(Path::P7)),
    ("/api/v1/update", Some(Path::P8)),
    ("/api/v1/reviews", Some(Path::P9)),
    ("/api/v1/reviews/{id}", Some(Path::P9)),
    ("/api/v1/stats", Some(Path::P9)),
    ("/api/v1/projects", Some(Path::P9)),
    ("/api/v1/compat/call", Some(Path::P10)),
    ("/api/v1/events", Some(Path::History)),
    ("/api/v1/events/stream", Some(Path::History)),
    // Writes: the answer is an id, a status or a count.
    ("/api/v1/remember", None),
    ("/api/v1/facts/assert", None),
    ("/api/v1/ingest", None),
    ("/api/v1/undo", None),
    ("/api/v1/reviews/dismiss", None),
    ("/api/v1/reviews/{id}/resolve", None),
    ("/api/v1/memories/merge", None),
    ("/api/v1/projects/merge", None),
    ("/api/v1/capture/notify", None),
    ("/api/v1/capture/transcript", None),
    ("/api/v1/capture/distill", None),
    ("/api/v1/import/mempalace", None),
    ("/api/v1/import/upload", None),
    // State of the daemon, no memory content.
    ("/api/v1/ping", None),
    ("/api/v1/health", None),
    ("/api/v1/doctor", None),
    ("/api/v1/reviews/counts", None),
    ("/api/v1/gate/log", None),
    ("/api/v1/backups", None),
    ("/api/v1/maintenance", None),
    ("/api/v1/maintenance/run", None),
    ("/api/v1/settings", None),
    ("/api/v1/settings/schema", None),
    ("/api/v1/settings/flags", None),
    ("/api/v1/settings/test/{provider}", None),
    ("/api/v1/secrets/{name}", None),
    ("/api/v1/import/status", None),
    ("/api/v1/capture/status", None),
    ("/api/v1/capture/setup.sh", None),
    ("/api/v1/capture/hook.sh", None),
    ("/api/v1/import/upload.sh", None),
    ("/api/v1/admin/shutdown", None),
    ("/api/v1/admin/token/rotate", None),
];

/// The `alice` commands that read through the daemon (channel `cli`, P12), and the route each
/// calls; `alice hook` reads the briefing (channel `hook`).
pub const CLI_COMMANDS: &[(&str, &str)] = &[
    ("recall", "/api/v1/recall"),
    ("context", "/api/v1/context"),
    ("get", "/api/v1/get"),
    ("facts", "/api/v1/facts/query"),
    ("update", "/api/v1/update"),
    ("history", "/api/v1/events"),
    ("review", "/api/v1/reviews"),
    ("stats", "/api/v1/stats"),
    ("projects", "/api/v1/projects"),
    ("hook", "/api/v1/capture/briefing"),
];

/// Who a read is for, as the caller declares it (design §2.13). Recorded, never trusted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Audience {
    pub channel: Channel,
    pub client: Option<String>,
    pub cli: Option<String>,
    pub provider: Option<String>,
    pub session: Option<String>,
    pub pane: Option<String>,
}

/// A declared value worth recording: a short name, or `None`.
///
/// ```
/// use alice_daemon::gate::declared;
/// assert_eq!(declared(" claude "), Some("claude".to_string()));
/// assert_eq!(declared("pane:#3"), Some("pane:#3".to_string()));
/// assert_eq!(declared("https://api.example.com/v1"), None);
/// assert_eq!(declared("someone@example.com"), None);
/// assert_eq!(declared(""), None);
/// assert_eq!(declared(&"x".repeat(65)), None);
/// ```
pub fn declared(v: &str) -> Option<String> {
    let v = v.trim();
    let n = v.chars().count();
    if n == 0 || n > MAX_DECLARED_CHARS {
        return None;
    }
    let allowed = |c: char| c.is_ascii_alphanumeric() || "._:#%+-".contains(c);
    if !v.chars().all(allowed) {
        return None;
    }
    // A credential is not a name (design §2.13: never keys or personal data).
    if !alice_core::redact::Redactor::builtin_shared()
        .spans(v)
        .is_empty()
    {
        return None;
    }
    Some(v.to_string())
}

/// A client's name as recorded: an MCP client names itself freely (`Visual Studio Code`), so
/// a space or another character outside a [`declared`] name becomes `-` or `_`, and the name
/// is cut to 64 characters. A URL, an e-mail address or a credential is still not recorded.
///
/// ```
/// use alice_daemon::gate::client_name;
/// assert_eq!(client_name("Visual Studio Code"), Some("Visual-Studio-Code".to_string()));
/// assert_eq!(client_name("claude-code"), Some("claude-code".to_string()));
/// assert_eq!(client_name("Cursor (Pro)"), Some("Cursor-_Pro_".to_string()));
/// assert_eq!(client_name("https://agent.example"), None);
/// assert_eq!(client_name("me@example.com"), None);
/// assert_eq!(client_name("   "), None);
/// ```
pub fn client_name(v: &str) -> Option<String> {
    let v = v.trim();
    if v.contains("://") || v.contains('@') {
        return None;
    }
    let mapped: String = v
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._:#%+-".contains(c) {
                c
            } else if c.is_whitespace() {
                '-'
            } else {
                '_'
            }
        })
        .take(MAX_DECLARED_CHARS)
        .collect();
    declared(&mapped)
}

impl Audience {
    /// Alice's own reads: never logged.
    pub fn internal() -> Self {
        Self {
            channel: Channel::Internal,
            ..Self::default()
        }
    }

    pub fn new(channel: Channel) -> Self {
        Self {
            channel,
            ..Self::default()
        }
    }

    /// What a request's headers declare; the HTTP API when they name no channel.
    pub fn from_headers(h: &axum::http::HeaderMap) -> Self {
        let get = |name: &str| h.get(name).and_then(|v| v.to_str().ok()).and_then(declared);
        Self {
            channel: h
                .get(CHANNEL_HEADER)
                .and_then(|v| v.to_str().ok())
                .and_then(Channel::parse)
                .unwrap_or(Channel::Http),
            client: h
                .get(CLIENT_HEADER)
                .and_then(|v| v.to_str().ok())
                .and_then(client_name),
            cli: get(CLI_HEADER),
            provider: get(PROVIDER_HEADER),
            session: get(SESSION_HEADER),
            pane: get(PANE_HEADER),
        }
    }

    /// What this process's environment declares, for `channel` and `client`.
    pub fn from_env(channel: Channel, client: &str) -> Self {
        Self::from_vars(channel, client, |k| std::env::var(k).ok())
    }

    /// [`from_env`](Self::from_env) with the variables read by `var`.
    pub fn from_vars(channel: Channel, client: &str, var: impl Fn(&str) -> Option<String>) -> Self {
        let get = |k: &str| var(k).as_deref().and_then(declared);
        Self {
            channel,
            client: client_name(client),
            cli: get(CLI_ENV),
            provider: get(PROVIDER_ENV),
            session: get(SESSION_ENV),
            pane: get(PANE_ENV),
        }
    }

    /// The same audience on another channel.
    pub fn on(mut self, channel: Channel) -> Self {
        self.channel = channel;
        self
    }

    /// The client's own name (MCP `clientInfo.name`) wins over a declared one.
    pub fn with_client(mut self, name: Option<&str>) -> Self {
        if let Some(n) = name.and_then(client_name) {
            self.client = Some(n);
        }
        self
    }

    /// The headers that declare this audience to a daemon.
    pub fn headers(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if self.channel != Channel::Internal {
            out.push((CHANNEL_HEADER, self.channel.as_str().to_string()));
        }
        for (h, v) in [
            (CLIENT_HEADER, &self.client),
            (CLI_HEADER, &self.cli),
            (PROVIDER_HEADER, &self.provider),
            (SESSION_HEADER, &self.session),
            (PANE_HEADER, &self.pane),
        ] {
            if let Some(v) = v {
                out.push((h, v.clone()));
            }
        }
        out
    }

    pub fn logged(&self) -> bool {
        self.channel != Channel::Internal
    }
}

/// What a row's item got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Released as stored.
    Full,
    /// Left out by the guard (a related memory of another project).
    Dropped,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Full => "full",
            Outcome::Dropped => "dropped",
        }
    }
}

/// One item a read released or left out. `item_project` is a slug; an item known only by its
/// project id gives `item_project_id`, turned into the slug when the row is written.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub path: Path,
    pub id: Option<String>,
    pub project: Option<String>,
    pub project_id: Option<String>,
    pub outcome: Outcome,
    pub bytes: usize,
}

impl Item {
    pub fn full(path: Path, id: impl Into<String>, project: Option<String>, bytes: usize) -> Self {
        Self {
            path,
            id: Some(id.into()),
            project,
            project_id: None,
            outcome: Outcome::Full,
            bytes,
        }
    }

    /// A read that released no item (an empty answer, a count): the answer's size only.
    pub fn whole(path: Path, bytes: usize) -> Self {
        Self {
            path,
            id: None,
            project: None,
            project_id: None,
            outcome: Outcome::Full,
            bytes,
        }
    }
}

/// A row of `gate_log`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GateRow {
    pub at: String,
    pub channel: String,
    pub client: Option<String>,
    pub cli: Option<String>,
    pub provider: Option<String>,
    pub session: Option<String>,
    pub pane: Option<String>,
    pub path: String,
    pub chat_project: Option<String>,
    pub item_id: Option<String>,
    pub item_project: Option<String>,
    /// Set instead of `item_project` when only the project's id is known; the writer stores
    /// the slug.
    #[serde(skip)]
    pub item_project_id: Option<String>,
    pub outcome: String,
    pub category: Option<String>,
    pub bytes: u64,
}

/// The query of `alice gate log` (`GET /api/v1/gate/log`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GateLogQuery {
    pub session: Option<String>,
    /// Rows at or after this date (`YYYY-MM-DD` or RFC 3339).
    pub since: Option<String>,
    pub client: Option<String>,
    /// At most this many rows, newest first (default 200, at most 5,000).
    pub limit: Option<usize>,
}

/// How the log is doing since the daemon started.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GateLogStatus {
    pub written: u64,
    /// Rows a write failed for.
    pub failed: u64,
    /// Rows left out because the buffer was full.
    pub dropped: u64,
    pub last_error: Option<String>,
    /// Rows left out while the disk had less than [`MIN_FREE_BYTES`] free.
    pub paused_rows: u64,
    /// The log is paused now: the disk has less than [`MIN_FREE_BYTES`] free.
    pub paused: bool,
    /// Why the log is off for this run of the daemon (its table could not be made).
    pub off: Option<String>,
}

/// Below this much free disk the log records nothing (and says so in `alice doctor`): the
/// memories' own writes come first. It resumes by itself once there is more.
pub const MIN_FREE_BYTES: u64 = 1_000_000_000;

#[derive(Default)]
struct Shared {
    buf: Mutex<Vec<GateRow>>,
    wake: Condvar,
    stop: AtomicBool,
    written: AtomicU64,
    failed: AtomicU64,
    dropped: AtomicU64,
    last_error: Mutex<Option<String>>,
    paused: AtomicBool,
    paused_rows: AtomicU64,
    off: Mutex<Option<String>>,
}

/// The free disk space where the database is, in bytes (`None`: unknown, never pauses).
pub type FreeSpace = Box<dyn Fn() -> Option<u64> + Send>;

/// The read log's buffer and its writer thread.
#[derive(Clone)]
pub struct GateLog {
    shared: Arc<Shared>,
}

impl GateLog {
    /// The log, with the thread that hands its rows to `writer`; `free` says how much disk is
    /// left (checked before each hand-over).
    pub fn start(
        writer: WriterHandle,
        free: FreeSpace,
    ) -> Result<(Self, std::thread::JoinHandle<()>)> {
        let shared = Arc::new(Shared::default());
        let s = shared.clone();
        let thread = std::thread::Builder::new()
            .name("alice-gate-log".into())
            .spawn(move || run(&s, &writer, &free))?;
        Ok((Self { shared }, thread))
    }

    /// Turns the log off for this run of the daemon, saying why (`alice doctor`).
    pub fn turn_off(&self, why: String) {
        tracing::warn!(%why, "the read log is off");
        *self.shared.off.lock() = Some(why);
    }

    /// Records what a read released, for `aud` asking from `chat_project`. Never blocks on the
    /// writer and never fails.
    pub fn record(&self, aud: &Audience, chat_project: Option<&str>, items: Vec<Item>) {
        if !aud.logged() || items.is_empty() || self.shared.off.lock().is_some() {
            return;
        }
        if self.shared.paused.load(Ordering::Relaxed) {
            self.shared
                .paused_rows
                .fetch_add(items.len() as u64, Ordering::Relaxed);
            return;
        }
        let at = alice_core::ids::now_rfc3339();
        let rows = items.into_iter().map(|i| GateRow {
            at: at.clone(),
            channel: aud.channel.as_str().to_string(),
            client: aud.client.clone(),
            cli: aud.cli.clone(),
            provider: aud.provider.clone(),
            session: aud.session.clone(),
            pane: aud.pane.clone(),
            path: i.path.code(aud.channel).to_string(),
            chat_project: chat_project.map(str::to_string),
            item_id: i.id,
            item_project: i.project,
            item_project_id: i.project_id,
            outcome: i.outcome.as_str().to_string(),
            category: None,
            bytes: i.bytes as u64,
        });
        let mut buf = self.shared.buf.lock();
        let mut lost = 0u64;
        for r in rows {
            if buf.len() < BUFFER_ROWS {
                buf.push(r);
            } else {
                lost += 1;
            }
        }
        let full = buf.len() >= BATCH_ROWS;
        drop(buf);
        if lost > 0 {
            self.shared.dropped.fetch_add(lost, Ordering::Relaxed);
        }
        if full {
            self.shared.wake.notify_one();
        }
    }

    pub fn status(&self) -> GateLogStatus {
        GateLogStatus {
            written: self.shared.written.load(Ordering::Relaxed),
            failed: self.shared.failed.load(Ordering::Relaxed),
            dropped: self.shared.dropped.load(Ordering::Relaxed),
            last_error: self.shared.last_error.lock().clone(),
            paused_rows: self.shared.paused_rows.load(Ordering::Relaxed),
            paused: self.shared.paused.load(Ordering::Relaxed),
            off: self.shared.off.lock().clone(),
        }
    }

    /// Hands the rows recorded so far to the writer now (`alice gate log`, tests).
    pub fn flush(&self, writer: &WriterHandle) {
        flush(&self.shared, writer);
    }

    /// [`flush`](Self::flush), saying how many writes it took (tests).
    #[cfg(test)]
    fn flush_counted(&self, writer: &WriterHandle) -> usize {
        flush(&self.shared, writer)
    }

    /// Ends the thread after a last flush.
    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.shared.wake.notify_one();
    }
}

fn run(s: &Shared, writer: &WriterHandle, free: &FreeSpace) {
    loop {
        {
            let mut buf = s.buf.lock();
            if buf.len() < BATCH_ROWS && !s.stop.load(Ordering::Relaxed) {
                s.wake.wait_for(&mut buf, FLUSH_EVERY);
            }
        }
        let low = free().is_some_and(|f| f < MIN_FREE_BYTES);
        if low != s.paused.swap(low, Ordering::Relaxed) {
            if low {
                tracing::warn!(
                    "the read log is paused: less than {MIN_FREE_BYTES} bytes of disk are free"
                );
            } else {
                tracing::info!("the read log resumes: the disk has room again");
            }
        }
        if low {
            // What waits is left out too: the memories' own writes need the room.
            let n = std::mem::take(&mut *s.buf.lock()).len() as u64;
            s.paused_rows.fetch_add(n, Ordering::Relaxed);
        } else {
            flush(s, writer);
        }
        if s.stop.load(Ordering::Relaxed) {
            if !low {
                flush(s, writer);
            }
            return;
        }
    }
}

/// Hands the waiting rows to the writer, [`BATCH_ROWS`] per write, so that no write of the log
/// holds the writer longer than a small batch. Only the rows waiting when it starts.
fn flush(s: &Shared, writer: &WriterHandle) -> usize {
    let mut writes = 0;
    let mut left = s.buf.lock().len();
    while left > 0 {
        let rows: Vec<GateRow> = {
            let mut buf = s.buf.lock();
            let n = BATCH_ROWS.min(buf.len()).min(left);
            buf.drain(..n).collect()
        };
        if rows.is_empty() {
            break;
        }
        left -= rows.len();
        writes += 1;
        let n = rows.len() as u64;
        match writer.submit_blocking(WriteOp::GateLog(rows)) {
            Ok(_) => {
                s.written.fetch_add(n, Ordering::Relaxed);
            }
            Err(e) => {
                s.failed.fetch_add(n, Ordering::Relaxed);
                tracing::warn!(error = %e, rows = n, "the read log could not be written");
                *s.last_error.lock() = Some(e.to_string());
            }
        }
    }
    writes
}

/// Writes `rows` (the writer's side of [`GateLog`]).
pub fn insert_rows(conn: &rusqlite::Connection, rows: &[GateRow]) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO gate_log (at, channel, client, cli, provider, session, pane, path,
           chat_project, item_id, item_project, outcome, category, bytes)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
           COALESCE(?11, (SELECT slug FROM projects WHERE id = ?12)), ?13, ?14, ?15)",
    )?;
    for r in rows {
        stmt.execute(rusqlite::params![
            r.at,
            r.channel,
            r.client,
            r.cli,
            r.provider,
            r.session,
            r.pane,
            r.path,
            r.chat_project,
            r.item_id,
            r.item_project,
            r.item_project_id,
            r.outcome,
            r.category,
            i64::try_from(r.bytes).unwrap_or(i64::MAX),
        ])?;
    }
    Ok(())
}

/// Deletes up to `limit` rows older than `before`; how many went.
pub fn prune(conn: &rusqlite::Connection, before: &str, limit: usize) -> Result<usize> {
    Ok(conn.execute(
        "DELETE FROM gate_log WHERE seq IN (SELECT seq FROM gate_log WHERE at < ?1 ORDER BY at LIMIT ?2)",
        rusqlite::params![before, i64::try_from(limit).unwrap_or(i64::MAX)],
    )?)
}

/// The rows `q` asks for, newest first.
pub fn query(conn: &rusqlite::Connection, q: &GateLogQuery) -> Result<Vec<GateRow>> {
    let limit = q.limit.unwrap_or(200).clamp(1, 5_000);
    let since = q
        .since
        .as_deref()
        .map(|s| {
            let s = s.trim();
            if s.len() == 10 {
                format!("{s}T00:00:00.000Z")
            } else {
                s.to_string()
            }
        })
        .unwrap_or_default();
    let mut stmt = conn.prepare_cached(
        "SELECT at, channel, client, cli, provider, session, pane, path, chat_project, item_id,
           item_project, outcome, category, bytes FROM gate_log
         WHERE (?1 IS NULL OR session = ?1) AND at >= ?2 AND (?3 IS NULL OR client = ?3)
         ORDER BY seq DESC LIMIT ?4",
    )?;
    let rows = stmt.query_map(
        rusqlite::params![q.session, since, q.client, limit as i64],
        |r| {
            Ok(GateRow {
                at: r.get(0)?,
                channel: r.get(1)?,
                client: r.get(2)?,
                cli: r.get(3)?,
                provider: r.get(4)?,
                session: r.get(5)?,
                pane: r.get(6)?,
                path: r.get(7)?,
                chat_project: r.get(8)?,
                item_id: r.get(9)?,
                item_project: r.get(10)?,
                item_project_id: None,
                outcome: r.get(11)?,
                category: r.get(12)?,
                bytes: r.get::<_, i64>(13)?.max(0) as u64,
            })
        },
    )?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declared_values_are_short_names_only() {
        for ok in [
            "claude",
            "codex",
            "default",
            "pane-3",
            "%12",
            "#3",
            "01JEXAMPLE0000000000000002",
            "8f14e45f-ceea-467a-9575-6b6f2b8e3c21",
            "a1b2c3d4e5f6",
        ] {
            assert_eq!(declared(ok).as_deref(), Some(ok), "{ok}");
        }
        for bad in [
            "https://gateway.example/v1",
            "me@example.com",
            "two words",
            "sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "ghp_0123456789abcdefghijABCDEFGHIJ012345",
            "line\nbreak",
        ] {
            assert_eq!(declared(bad), None, "{bad}");
        }
    }

    #[test]
    fn headers_round_trip_and_internal_cannot_be_declared() {
        let a = Audience::from_vars(Channel::Mcp, "claude-code", |k| match k {
            CLI_ENV => Some("claude".into()),
            PROVIDER_ENV => Some("default".into()),
            SESSION_ENV => Some("s-1".into()),
            PANE_ENV => Some("https://x.example".into()),
            _ => None,
        });
        assert_eq!(a.pane, None);
        let mut h = axum::http::HeaderMap::new();
        for (k, v) in a.headers() {
            h.insert(k, v.parse().unwrap());
        }
        assert_eq!(Audience::from_headers(&h), a);
        h.insert(CHANNEL_HEADER, "internal".parse().unwrap());
        assert_eq!(Audience::from_headers(&h).channel, Channel::Http);
        assert_eq!(
            Audience::from_headers(&axum::http::HeaderMap::new()),
            Audience::new(Channel::Http)
        );
    }

    fn row(at: &str, session: &str) -> GateRow {
        GateRow {
            at: at.into(),
            channel: "mcp".into(),
            client: Some("claude-code".into()),
            cli: None,
            provider: None,
            session: Some(session.into()),
            pane: None,
            path: "P3".into(),
            chat_project: Some("app".into()),
            item_id: Some("M1".into()),
            item_project: None,
            item_project_id: Some(alice_core::store::projects::GLOBAL_ID.into()),
            outcome: "full".into(),
            category: None,
            bytes: 10,
        }
    }

    /// The table comes with the database, without a schema version (an older build keeps
    /// opening it); it is made again if it is missing, and `item_project_id` is stored as a
    /// slug. Pruning goes by age only.
    #[test]
    fn the_table_is_additive_and_prunes_by_age() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("a.db");
        let c = alice_core::store::open_writer(&db).unwrap();
        let version: i64 = c
            .query_row("SELECT max(version) FROM schema_migrations", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(version, alice_core::store::migrations::CURRENT_VERSION);
        assert_eq!(version, 8, "the read log adds no schema version");
        insert_rows(
            &c,
            &[
                row("2026-10-01T00:00:00.000Z", "old"),
                row("2026-11-29T00:00:00.000Z", "new"),
            ],
        )
        .unwrap();
        let rows = query(&c, &GateLogQuery::default()).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].session.as_deref(), Some("new"), "newest first");
        assert_eq!(rows[0].item_project.as_deref(), Some("global"));
        let since = query(
            &c,
            &GateLogQuery {
                since: Some("2026-11-01".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(since.len(), 1);
        assert_eq!(prune(&c, "2026-11-01T00:00:00.000Z", 100).unwrap(), 1);
        assert_eq!(query(&c, &GateLogQuery::default()).unwrap().len(), 1);
        // Gone (an older build's restore, a hand edit): made again at the next open.
        c.execute("DROP TABLE gate_log", []).unwrap();
        drop(c);
        let c = alice_core::store::open_writer(&db).unwrap();
        assert!(query(&c, &GateLogQuery::default()).unwrap().is_empty());
        drop(c);
        // Opening again changes nothing.
        let c = alice_core::store::open_writer(&db).unwrap();
        insert_rows(&c, &[row("2026-11-29T00:00:00.000Z", "x")]).unwrap();
        drop(c);
        let c = alice_core::store::open_writer(&db).unwrap();
        assert_eq!(query(&c, &GateLogQuery::default()).unwrap().len(), 1);
    }

    /// The buffer never grows past its bound: rows over it are counted, not kept.
    #[test]
    fn a_full_buffer_drops_and_counts() {
        let log = GateLog {
            shared: Arc::new(Shared::default()),
        };
        let a = Audience::new(Channel::Mcp);
        let items = |n: usize| {
            (0..n)
                .map(|i| Item::full(Path::P3, format!("M{i}"), None, 1))
                .collect::<Vec<_>>()
        };
        log.record(&a, None, items(BUFFER_ROWS - 1));
        log.record(&a, None, items(3));
        assert_eq!(log.shared.buf.lock().len(), BUFFER_ROWS);
        assert_eq!(log.status().dropped, 2);
        // Alice's own reads are never recorded.
        log.record(&Audience::internal(), None, items(1));
        assert_eq!(log.status().dropped, 2);
    }

    fn gate_writer() -> (tempfile::TempDir, WriterHandle) {
        let d = tempfile::tempdir().unwrap();
        let conn = alice_core::store::open_writer(&d.path().join("a.db")).unwrap();
        let (wake, _rx) = crossbeam_channel::unbounded();
        let (h, _j) = crate::writer::spawn_writer(conn, "dev".into(), wake);
        (d, h)
    }

    fn items(n: usize) -> Vec<Item> {
        (0..n)
            .map(|i| Item::full(Path::P3, format!("M{i}"), None, 1))
            .collect()
    }

    /// Review T-5: the buffer goes to the writer [`BATCH_ROWS`] rows per write, never in one
    /// write of thousands.
    #[test]
    fn a_flush_writes_small_batches() {
        let (_d, w) = gate_writer();
        let log = GateLog {
            shared: Arc::new(Shared::default()),
        };
        let a = Audience::new(Channel::Mcp);
        log.record(&a, None, items(BATCH_ROWS * 3 + 7));
        assert_eq!(log.flush_counted(&w), 4);
        assert_eq!(log.status().written, (BATCH_ROWS * 3 + 7) as u64);
        assert_eq!(log.flush_counted(&w), 0);
    }

    /// Below [`MIN_FREE_BYTES`] of free disk the log records nothing and says so; it resumes
    /// by itself.
    #[test]
    fn little_free_disk_pauses_the_log() {
        let (_d, w) = gate_writer();
        let free = Arc::new(AtomicU64::new(MIN_FREE_BYTES - 1));
        let f2 = free.clone();
        let (log, thread) = GateLog::start(
            w.clone(),
            Box::new(move || Some(f2.load(Ordering::Relaxed))),
        )
        .unwrap();
        let a = Audience::new(Channel::Mcp);
        let wait = |cond: &dyn Fn(&GateLogStatus) -> bool| {
            for _ in 0..300 {
                if cond(&log.status()) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("{:?}", log.status());
        };
        log.record(&a, None, items(3));
        wait(&|s| s.paused);
        log.record(&a, None, items(2));
        wait(&|s| s.paused_rows >= 2);
        assert_eq!(log.status().written, 0);
        assert!(crate::doctor::gate_log_check(&log.status()).is_some());
        free.store(MIN_FREE_BYTES * 2, Ordering::Relaxed);
        wait(&|s| !s.paused);
        log.record(&a, None, items(4));
        log.flush(&w);
        assert_eq!(log.status().written, 4);
        log.stop();
        thread.join().unwrap();
    }

    /// Off (its table could not be made): nothing is recorded, and doctor says why.
    #[test]
    fn an_off_log_records_nothing_and_says_why() {
        let log = GateLog {
            shared: Arc::new(Shared::default()),
        };
        log.turn_off("its table gate_log could not be made".into());
        log.record(&Audience::new(Channel::Mcp), None, items(5));
        assert!(log.shared.buf.lock().is_empty());
        let c = crate::doctor::gate_log_check(&log.status()).unwrap();
        assert!(c.detail.contains("off: its table"), "{}", c.detail);
    }

    #[test]
    fn history_takes_its_channels_code() {
        assert_eq!(Path::History.code(Channel::Cli), "P12");
        assert_eq!(Path::History.code(Channel::Http), "P13");
        assert_eq!(Path::History.code(Channel::Mcp), "P13");
        assert_eq!(Path::P5.code(Channel::Cli), "P5");
    }
}
