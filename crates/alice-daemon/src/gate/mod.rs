//! Read guard, step A1 (design `alice-read-guard` §2.12, §2.13): who a read is for (the
//! audience, declared by the caller, never proof of anything) and the log of what each read gave
//! an agent's chat (`gate_log`: ids, projects, sizes; never content, never a query).
//!
//! The log is written off the answer's path: a read only appends rows to a bounded buffer
//! (rows over [`BUFFER_ROWS`] are counted and dropped), and a thread of its own hands them to
//! the writer [`FLUSH_EVERY`] after the first of them came, in small batches the writer runs
//! only when no other write waits. While no row waits the thread sleeps: a daemon nobody reads
//! from is not woken for its log. Identical reads in one window are one row that counts them
//! (`reads`): a client that polls the same memories many times a second writes a row per memory
//! every two seconds, not thousands of rows a second (each commit of the log resets the page
//! cache of every reader, and its checkpoints compete with the readers' disk reads: measured in
//! `docs/read-guard.md`).
//! A failed write never changes or delays an answer; `alice doctor` reports it.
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
//! | session labels and bounds | see [`Bounds`] | see [`Bounds`] |
//!
//! A value is a short name: 1 to 64 characters of `A-Z a-z 0-9 . _ : # % + -`, and nothing the
//! secret detector would take for a credential. Anything else (a URL, a key, an e-mail address)
//! is not recorded.

mod guard;
pub mod labels;
mod scope;
pub use guard::*;
pub use scope::*;

use crate::writer::{WriteOp, WriterHandle};
use alice_core::error::Result;
use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::hash::BuildHasher;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

pub const CHANNEL_HEADER: &str = "x-alice-channel";
pub const CLIENT_HEADER: &str = "x-alice-client";
pub const CLI_HEADER: &str = "x-alice-cli";
pub const PROVIDER_HEADER: &str = "x-alice-provider";
pub const SESSION_HEADER: &str = "x-alice-session";
pub const PANE_HEADER: &str = "x-alice-pane";
/// The working directory of the chat a read comes from (read guard A2), percent-encoded UTF-8:
/// the gate resolves the chat's project from it as `recall` resolves `cwd`.
pub const CHAT_CWD_HEADER: &str = "x-alice-chat-cwd";
/// A tenant chat's project name (A2), as `X-Alice-Project` names it for `recall`.
pub const CHAT_PROJECT_HEADER: &str = "x-alice-chat-project";

pub const CLI_ENV: &str = "ALICE_AUDIENCE_CLI";
pub const PROVIDER_ENV: &str = "ALICE_AUDIENCE_PROVIDER";
pub const SESSION_ENV: &str = "ALICE_AUDIENCE_SESSION";
pub const PANE_ENV: &str = "ALICE_AUDIENCE_PANE";
/// The audience variables (not settings: `alice config` and `doctor` leave them alone).
pub const AUDIENCE_ENV: [&str; 5] = [CLI_ENV, PROVIDER_ENV, SESSION_ENV, PANE_ENV, LEVEL_ENV];
// The session's labels and bounds are [`BOUNDS_ENV`].

/// Variables an agent or a launcher sets in the shells it starts (read guard A2, review S4).
/// A CLI run with any of them set is not taken for a person at a terminal: its reads are gated
/// and it cannot lower a mark, whatever its terminal says (`--full` still works, and is logged).
/// `ALICE_AUDIENCE_LEVEL` is not one: a person may set it to see less.
pub const AGENT_MARKERS: &[&str] = &[
    CLI_ENV,
    PROVIDER_ENV,
    SESSION_ENV,
    PANE_ENV,
    SESSION_LABEL_ENV,
    TOPICS_ENV,
    READ_SCOPE_ENV,
    WRITE_ENV,
    SHARE_ENV,
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_SESSION_ID",
    "AI_AGENT",
    "ALULA_PANE",
    "AGENTSPACE_PANE",
    "OPENRIG_SESSION",
    "GEMINI_CLI",
    "CURSOR_AGENT",
    "AIDER_MODEL",
];
/// Prefixes of the same (Codex sets `CODEX_SANDBOX`, `CODEX_THREAD_ID`, … in its shells);
/// [`AGENT_MARKER_EXCEPT`] are set by people too and do not count.
pub const AGENT_MARKER_PREFIXES: &[&str] = &["CODEX_", "CLAUDE_CODE_"];
/// Variables under [`AGENT_MARKER_PREFIXES`] a person's own shell profile may set.
pub const AGENT_MARKER_EXCEPT: &[&str] = &["CODEX_HOME"];

/// Whether a process with these variable `names` set was started by an agent or a launcher
/// ([`AGENT_MARKERS`]). Empty values count as unset.
pub fn agent_shell<'a>(set: impl IntoIterator<Item = (&'a str, &'a str)>) -> bool {
    set.into_iter().any(|(k, v)| {
        !v.is_empty()
            && !AGENT_MARKER_EXCEPT.contains(&k)
            && (AGENT_MARKERS.contains(&k)
                || AGENT_MARKER_PREFIXES.iter().any(|p| k.starts_with(p)))
    })
}

/// Distinct rows waiting for the writer at most; more are dropped (and counted).
pub const BUFFER_ROWS: usize = 10_000;
/// Rows per write of the log, at most: no write of the log holds the writer long.
const BATCH_ROWS: usize = 256;
/// The waiting rows go to the writer this long after the first of them came (at once when
/// half the buffer is used): a window. Identical reads within one window are one row.
pub const FLUSH_EVERY: Duration = Duration::from_secs(2);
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
    /// A change of a gate mark (`alice label`, read guard A2): no content, logged so that every
    /// change, a lowered one above all, can be found.
    Label,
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
            Path::Label => "label",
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
    // The management page's list and export (AL-1, AL-6): general reads of whole memories.
    ("/api/v1/memories", Some(Path::P6)),
    ("/api/v1/memories/export", Some(Path::P6)),
    ("/api/v1/facts/query", Some(Path::P7)),
    ("/api/v1/update", Some(Path::P8)),
    ("/api/v1/reviews", Some(Path::P9)),
    ("/api/v1/reviews/{id}", Some(Path::P9)),
    // A write whose answer is the review item it closed (its subjects' titles, its payload).
    ("/api/v1/reviews/{id}/resolve", Some(Path::P9)),
    ("/api/v1/stats", Some(Path::P9)),
    ("/api/v1/projects", Some(Path::P9)),
    // Names and counts of projects and entities, and the layer of a graph (titles gated).
    ("/api/v1/projects/links", Some(Path::P9)),
    ("/api/v1/entities", Some(Path::P9)),
    ("/api/v1/graph", Some(Path::P9)),
    ("/api/v1/team/memories", Some(Path::P9)),
    ("/api/v1/compat/call", Some(Path::P10)),
    ("/api/v1/events", Some(Path::History)),
    ("/api/v1/events/stream", Some(Path::History)),
    // Writes: the answer is an id, a status or a count.
    ("/api/v1/remember", None),
    ("/api/v1/facts/assert", None),
    ("/api/v1/ingest", None),
    ("/api/v1/undo", None),
    ("/api/v1/reviews/dismiss", None),
    ("/api/v1/memories/merge", None),
    // AL-3: the answer is ids and an event group.
    ("/api/v1/memories/bulk", None),
    ("/api/v1/projects/merge", None),
    // The answer is the team id and an event id.
    ("/api/v1/memories/share", None),
    ("/api/v1/capture/notify", None),
    ("/api/v1/capture/declare", None),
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
    // Read guard A2: the marks (ids, levels, the person's own label texts; no content).
    ("/api/v1/gate/labels", None),
    ("/api/v1/gate/why/{id}", None),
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
    /// How much the reader may see (read guard A2): `X-Alice-Level`, `ALICE_AUDIENCE_LEVEL`.
    pub level: Level,
    /// The CLI asks for whole answers (a terminal, or `--full`; `X-Alice-Full: 1`). Counts on
    /// the CLI channel only, and is logged.
    pub full: bool,
    /// Where the chat is (A2): what a request that carries no project of its own (facts,
    /// history, reviews, update) resolves the chat's project from. `None`: the chat is unknown.
    pub place: Option<ChatPlace>,
    /// The session's labels and bounds (AL-2), as its launcher declared them.
    pub bounds: Bounds,
}

/// The place a chat reads from, as `recall` would resolve its project: a working directory
/// (locally) and a project hint (on a server tenant).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatPlace {
    pub cwd: Option<String>,
    pub hint: Option<String>,
}

impl ChatPlace {
    /// A place, or `None` when it names nothing.
    pub fn new(cwd: Option<String>, hint: Option<String>) -> Option<Self> {
        let keep = |v: Option<String>| v.filter(|v| !v.trim().is_empty());
        let (cwd, hint) = (keep(cwd), keep(hint));
        (cwd.is_some() || hint.is_some()).then_some(Self { cwd, hint })
    }
}

/// `v` with every byte outside visible ASCII (and `%`) percent-encoded, for a header.
///
/// ```
/// use alice_daemon::gate::{header_encode, header_decode};
/// let p = "/w/งาน x%";
/// assert_eq!(header_decode(&header_encode(p)).as_deref(), Some(p));
/// assert!(header_encode(p).is_ascii());
/// ```
pub fn header_encode(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for b in v.bytes() {
        if b.is_ascii_graphic() && b != b'%' {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// [`header_encode`] undone; `None` when the bytes are not UTF-8 afterwards.
pub fn header_decode(v: &str) -> Option<String> {
    let b = v.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        match (
            b[i],
            b.get(i + 1).copied().and_then(hex),
            b.get(i + 2).copied().and_then(hex),
        ) {
            (b'%', Some(h), Some(l)) => {
                out.push((h * 16 + l) as u8);
                i += 3;
            }
            (c, _, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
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
            level: h
                .get(LEVEL_HEADER)
                .and_then(|v| v.to_str().ok())
                .map(Level::parse)
                .unwrap_or_default(),
            full: h
                .get(FULL_HEADER)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.trim() == "1"),
            place: {
                let dec = |name: &str| {
                    h.get(name)
                        .and_then(|v| v.to_str().ok())
                        .and_then(header_decode)
                        .map(|v| v.chars().filter(|c| !c.is_control()).collect::<String>())
                };
                ChatPlace::new(dec(CHAT_CWD_HEADER), dec(CHAT_PROJECT_HEADER))
            },
            bounds: Bounds::from_headers(h),
        }
    }

    /// What this process's environment declares, for `channel` and `client`.
    pub fn from_env(channel: Channel, client: &str) -> Self {
        Self::from_vars(channel, client, env_text)
    }

    /// [`from_env`](Self::from_env) with the variables read by `var`.
    pub fn from_vars(channel: Channel, client: &str, var: impl Fn(&str) -> Option<String>) -> Self {
        let get = |k: &str| var(k).as_deref().and_then(declared);
        Self {
            channel,
            client: client_name(client),
            cli: get(CLI_ENV),
            provider: get(PROVIDER_ENV),
            // The session a launch declares for its writes names its reads too.
            session: get(SESSION_LABEL_ENV).or_else(|| get(SESSION_ENV)),
            pane: get(PANE_ENV),
            level: var(LEVEL_ENV)
                .as_deref()
                .map(Level::parse)
                .unwrap_or_default(),
            full: false,
            place: None,
            bounds: Bounds::from_vars(&var),
        }
    }

    /// The same audience, reading from the chat at `place` (A2).
    pub fn at(mut self, place: Option<ChatPlace>) -> Self {
        self.place = place;
        self
    }

    /// The same audience, asking for whole answers (the CLI on a terminal, or `--full`).
    pub fn full(mut self, full: bool) -> Self {
        self.full = full;
        self
    }

    /// The same audience on another channel.
    pub fn on(mut self, channel: Channel) -> Self {
        self.channel = channel;
        self
    }

    /// `session` when none is declared (a hook's input names its chat's session), if it is a
    /// valid [`declared`] name.
    ///
    /// ```
    /// use alice_daemon::gate::{Audience, Channel};
    /// let a = Audience::new(Channel::Hook).or_session("3f2a-c1");
    /// assert_eq!(a.session.as_deref(), Some("3f2a-c1"));
    /// let mut b = Audience::new(Channel::Hook);
    /// b.session = Some("declared".into());
    /// assert_eq!(b.or_session("3f2a-c1").session.as_deref(), Some("declared"));
    /// ```
    pub fn or_session(mut self, session: &str) -> Self {
        if self.session.is_none() {
            self.session = declared(session);
        }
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
        if self.level != Level::Full {
            out.push((LEVEL_HEADER, self.level.as_str().to_string()));
        }
        if self.full {
            out.push((FULL_HEADER, "1".to_string()));
        }
        if let Some(p) = &self.place {
            if let Some(c) = &p.cwd {
                out.push((CHAT_CWD_HEADER, header_encode(c)));
            }
            if let Some(h) = &p.hint {
                out.push((CHAT_PROJECT_HEADER, header_encode(h)));
            }
        }
        out.extend(self.bounds.headers());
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
    /// Given as a label (read guard A2); in shadow mode, released but would have been.
    Held,
    /// A gate mark was set or raised (`alice label`).
    Mark,
    /// A gate mark was lowered (`alice label`, on a terminal only).
    Downgrade,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Full => "full",
            Outcome::Dropped => "dropped",
            Outcome::Held => "held",
            Outcome::Mark => "mark",
            Outcome::Downgrade => "downgrade",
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
    /// What held it (read guard A2), or why a held item was released whole.
    pub category: Option<String>,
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
            category: None,
        }
    }

    /// The item as the gate's verdict says (held, or released whole).
    pub fn with_verdict(mut self, (outcome, category): (Outcome, Option<String>)) -> Self {
        self.outcome = outcome;
        self.category = category;
        self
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
            category: None,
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
    /// Bytes released, over all the reads the row counts.
    pub bytes: u64,
    /// How many identical reads the row stands for: the first at `at`, the others within the
    /// next [`FLUSH_EVERY`].
    #[serde(default = "one")]
    pub reads: u64,
}

fn one() -> u64 {
    1
}

/// What makes two rows the same read (all but the time, the size and the count).
type RowKey<'a> = (
    (
        &'a str,
        &'a Option<String>,
        &'a Option<String>,
        &'a Option<String>,
    ),
    (
        &'a Option<String>,
        &'a Option<String>,
        &'a str,
        &'a Option<String>,
    ),
    (
        &'a Option<String>,
        &'a Option<String>,
        &'a Option<String>,
        &'a str,
    ),
    &'a Option<String>,
);

fn row_key(r: &GateRow) -> RowKey<'_> {
    (
        (&r.channel, &r.client, &r.cli, &r.provider),
        (&r.session, &r.pane, &r.path, &r.chat_project),
        (&r.item_id, &r.item_project, &r.item_project_id, &r.outcome),
        &r.category,
    )
}

/// The rows waiting for the writer; an identical read adds to its row.
#[derive(Default)]
struct Buffer {
    rows: Vec<GateRow>,
    /// Hash of a row's [`row_key`] → its place in `rows`.
    index: HashMap<u64, usize>,
    hasher: std::collections::hash_map::RandomState,
}

impl Buffer {
    fn len(&self) -> usize {
        self.rows.len()
    }

    fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Adds `r`, or counts it in the identical row already waiting; `false` when full.
    fn add(&mut self, r: GateRow) -> bool {
        let h = self.hasher.hash_one(row_key(&r));
        if let Some(&i) = self.index.get(&h)
            && row_key(&self.rows[i]) == row_key(&r)
        {
            let e = &mut self.rows[i];
            e.reads += 1;
            e.bytes = e.bytes.saturating_add(r.bytes);
            return true;
        }
        if self.rows.len() >= BUFFER_ROWS {
            return false;
        }
        // On a hash collision the first row keeps the index; the new one is a row of its own.
        self.index.entry(h).or_insert(self.rows.len());
        self.rows.push(r);
        true
    }

    fn take(&mut self) -> Vec<GateRow> {
        self.index.clear();
        std::mem::take(&mut self.rows)
    }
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
    buf: Mutex<Buffer>,
    later: Mutex<Vec<Later>>,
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

/// An answer whose items are worked out by the log's thread, off the answer's path.
struct Later {
    /// When the read was answered.
    at: String,
    aud: Audience,
    chat: Option<String>,
    items: Box<dyn FnOnce() -> Vec<Item> + Send>,
}

/// Answers waiting for [`GateLog::record_later`] at most; more are dropped (and counted).
pub const LATER_MAX: usize = 64;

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
        record_in(
            &self.shared,
            alice_core::ids::now_rfc3339(),
            aud,
            chat_project,
            items,
        );
    }

    /// [`record`](Self::record) for an answer whose items take work to find (a large JSON
    /// answer): `items` runs on the log's thread, not on the answer's path. At most
    /// [`LATER_MAX`] answers wait; one more is counted as a dropped row.
    pub fn record_later(
        &self,
        aud: &Audience,
        chat_project: Option<&str>,
        items: Box<dyn FnOnce() -> Vec<Item> + Send>,
    ) {
        let s = &self.shared;
        if !aud.logged() || s.off.lock().is_some() {
            return;
        }
        if s.paused.load(Ordering::Relaxed) {
            s.paused_rows.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let mut later = s.later.lock();
        if later.len() >= LATER_MAX {
            drop(later);
            s.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        later.push(Later {
            at: alice_core::ids::now_rfc3339(),
            aud: aud.clone(),
            chat: chat_project.map(str::to_string),
            items,
        });
        drop(later);
        wake(s);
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
        wake(&self.shared);
    }
}

/// Wakes the log's thread for something it does not find in the buffer (an answer recorded
/// later, the stop). The thread looks for those and goes to sleep under the buffer's lock, and
/// while nothing waits it sleeps with no deadline: taking the lock here means it either has
/// not looked yet, or sleeps already and is woken, so the call is never missed.
fn wake(s: &Shared) {
    let _buf = s.buf.lock();
    s.wake.notify_one();
}

fn run(s: &Shared, writer: &WriterHandle, free: &FreeSpace) {
    // When the window of the rows now waiting began; `None` while none waits.
    let mut window: Option<std::time::Instant> = None;
    loop {
        {
            let mut buf = s.buf.lock();
            loop {
                if s.stop.load(Ordering::Relaxed)
                    || buf.len() >= BUFFER_ROWS / 2
                    || !s.later.lock().is_empty()
                {
                    break;
                }
                // A paused log takes no row, so nothing would wake it: it keeps looking at the
                // disk once a window, to resume by itself.
                if buf.is_empty() && !s.paused.load(Ordering::Relaxed) {
                    // Nothing to write: asleep until a read, or the stop, wakes it.
                    window = None;
                    s.wake.wait(&mut buf);
                    continue;
                }
                let began = *window.get_or_insert_with(std::time::Instant::now);
                let left = FLUSH_EVERY.saturating_sub(began.elapsed());
                if left.is_zero() {
                    break;
                }
                s.wake.wait_for(&mut buf, left);
            }
        }
        resolve_later(s);
        let due = window.is_some_and(|began| began.elapsed() >= FLUSH_EVERY)
            || s.buf.lock().len() >= BUFFER_ROWS / 2
            || s.stop.load(Ordering::Relaxed);
        if !due {
            continue;
        }
        window = None;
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
            let n = s.buf.lock().take().len() + std::mem::take(&mut *s.later.lock()).len();
            let n = n as u64;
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

/// [`GateLog::record`].
fn record_in(s: &Shared, at: String, aud: &Audience, chat_project: Option<&str>, items: Vec<Item>) {
    if !aud.logged() || items.is_empty() || s.off.lock().is_some() {
        return;
    }
    if s.paused.load(Ordering::Relaxed) {
        s.paused_rows
            .fetch_add(items.len() as u64, Ordering::Relaxed);
        return;
    }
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
        category: i.category,
        bytes: i.bytes as u64,
        reads: 1,
    });
    let mut buf = s.buf.lock();
    let first = buf.is_empty();
    let mut lost = 0u64;
    for r in rows {
        if !buf.add(r) {
            lost += 1;
        }
    }
    let full = buf.len() >= BUFFER_ROWS / 2;
    drop(buf);
    if lost > 0 {
        s.dropped.fetch_add(lost, Ordering::Relaxed);
    }
    // The first row of a window wakes the sleeping thread, which then waits the window out.
    if first || full {
        s.wake.notify_one();
    }
}

/// Turns the answers waiting in [`GateLog::record_later`] into rows.
fn resolve_later(s: &Shared) {
    let later = std::mem::take(&mut *s.later.lock());
    for l in later {
        let items = (l.items)();
        record_in(s, l.at, &l.aud, l.chat.as_deref(), items);
    }
}

/// Hands the waiting rows to the writer, [`BATCH_ROWS`] per write, so that no write of the log
/// holds the writer longer than a small batch. Only the rows waiting when it starts.
fn flush(s: &Shared, writer: &WriterHandle) -> usize {
    resolve_later(s);
    let mut writes = 0;
    let mut waiting = s.buf.lock().take().into_iter();
    loop {
        let rows: Vec<GateRow> = waiting.by_ref().take(BATCH_ROWS).collect();
        if rows.is_empty() {
            break;
        }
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
           chat_project, item_id, item_project, outcome, category, bytes, reads)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
           COALESCE(?11, (SELECT slug FROM projects WHERE id = ?12)), ?13, ?14, ?15, ?16)",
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
            i64::try_from(r.reads).unwrap_or(i64::MAX),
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
           item_project, outcome, category, bytes, reads FROM gate_log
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
                reads: r.get::<_, i64>(14)?.max(1) as u64,
            })
        },
    )?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agent_shell_is_not_a_person() {
        assert!(!agent_shell([
            ("HOME", "/u"),
            ("TERM", "xterm"),
            ("CODEX_HOME", "/u/.codex")
        ]));
        assert!(
            !agent_shell([(LEVEL_ENV, "titles")]),
            "a person may see less"
        );
        assert!(!agent_shell([("CLAUDECODE", "")]), "empty is unset");
        for k in [
            "CLAUDECODE",
            "ALICE_AUDIENCE_CLI",
            "ALICE_AUDIENCE_SESSION",
            "ALULA_PANE",
            "CODEX_SANDBOX",
            "CODEX_THREAD_ID",
            "CLAUDE_CODE_ENTRYPOINT",
        ] {
            assert!(agent_shell([("HOME", "/u"), (k, "1")]), "{k}");
        }
    }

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
            reads: 1,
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
        let items = |from: usize, n: usize| {
            (from..from + n)
                .map(|i| Item::full(Path::P3, format!("M{i}"), None, 1))
                .collect::<Vec<_>>()
        };
        log.record(&a, None, items(0, BUFFER_ROWS - 1));
        log.record(&a, None, items(BUFFER_ROWS, 3));
        assert_eq!(log.shared.buf.lock().len(), BUFFER_ROWS);
        assert_eq!(log.status().dropped, 2);
        // A read already waiting still counts in its row.
        log.record(&a, None, items(0, 1));
        assert_eq!(log.status().dropped, 2);
        assert_eq!(log.shared.buf.lock().rows[0].reads, 2);
        // Alice's own reads are never recorded.
        log.record(&Audience::internal(), None, items(BUFFER_ROWS + 10, 1));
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

    /// T-4 c1: a client polling the same 270 memories every few milliseconds wrote ~17k rows a
    /// second, and every commit of them slowed the readers. Identical reads within one window
    /// are one row that counts them; anything that differs is a row of its own.
    #[test]
    fn identical_reads_are_one_row() {
        let (d, w) = gate_writer();
        let log = GateLog {
            shared: Arc::new(Shared::default()),
        };
        let a = Audience::new(Channel::Http);
        for _ in 0..100 {
            log.record(&a, Some("app"), items(270));
        }
        assert_eq!(log.shared.buf.lock().len(), 270);
        log.record(&a.clone().on(Channel::Mcp), Some("app"), items(1));
        log.record(&a, None, items(1));
        assert_eq!(log.shared.buf.lock().len(), 272);
        log.flush(&w);
        assert_eq!(log.status().written, 272);
        let c = alice_core::store::open_reader(&d.path().join("a.db")).unwrap();
        let all = |c: &rusqlite::Connection| {
            query(
                c,
                &GateLogQuery {
                    limit: Some(5_000),
                    ..Default::default()
                },
            )
            .unwrap()
        };
        let rows = all(&c);
        assert_eq!(rows.len(), 272);
        let m0: Vec<(String, Option<String>, u64, u64)> = rows
            .iter()
            .filter(|r| r.item_id.as_deref() == Some("M0"))
            .map(|r| (r.channel.clone(), r.chat_project.clone(), r.reads, r.bytes))
            .collect();
        assert_eq!(m0.len(), 3, "{m0:?}");
        assert!(m0.contains(&("http".into(), Some("app".into()), 100, 100)));
        assert!(m0.contains(&("mcp".into(), Some("app".into()), 1, 1)));
        assert!(m0.contains(&("http".into(), None, 1, 1)));
        // The next window starts rows of its own.
        log.record(&a, Some("app"), items(1));
        log.flush(&w);
        assert_eq!(all(&c).len(), 273);
    }

    /// An answer recorded later is worked out by the log (or a flush), keeps the time of the
    /// read, and at most [`LATER_MAX`] wait.
    #[test]
    fn answers_recorded_later_are_bounded_and_flushed() {
        let (d, w) = gate_writer();
        let log = GateLog {
            shared: Arc::new(Shared::default()),
        };
        let a = Audience::new(Channel::Http);
        for _ in 0..LATER_MAX + 3 {
            log.record_later(&a, Some("app"), Box::new(|| items(2)));
        }
        assert_eq!(log.status().dropped, 3);
        assert!(log.shared.buf.lock().is_empty(), "nothing worked out yet");
        let before = alice_core::ids::now_rfc3339();
        log.flush(&w);
        assert_eq!(
            log.status().written,
            2,
            "identical answers are one row each"
        );
        let c = alice_core::store::open_reader(&d.path().join("a.db")).unwrap();
        let rows = query(&c, &GateLogQuery::default()).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .all(|r| r.reads == LATER_MAX as u64 && r.at <= before)
        );
        // Alice's own reads and an off log take nothing.
        log.record_later(&Audience::internal(), None, Box::new(|| items(1)));
        log.turn_off("test".into());
        log.record_later(&a, None, Box::new(|| items(1)));
        assert!(log.shared.later.lock().is_empty());
    }

    /// A gate_log made before `reads` (a test build of A1) gets the column when it opens.
    #[test]
    fn a_table_without_reads_gets_the_column() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("a.db");
        let c = alice_core::store::open_writer(&db).unwrap();
        c.execute_batch(
            "DROP TABLE gate_log;
             CREATE TABLE gate_log (seq INTEGER PRIMARY KEY, at TEXT NOT NULL,
               channel TEXT NOT NULL, client TEXT, cli TEXT, provider TEXT, session TEXT,
               pane TEXT, path TEXT NOT NULL, chat_project TEXT, item_id TEXT,
               item_project TEXT, outcome TEXT NOT NULL, category TEXT, bytes INTEGER NOT NULL);
             INSERT INTO gate_log (at, channel, path, outcome, bytes)
               VALUES ('2026-11-29T00:00:00.000Z', 'mcp', 'P3', 'full', 5);",
        )
        .unwrap();
        drop(c);
        let c = alice_core::store::open_writer(&db).unwrap();
        insert_rows(&c, &[row("2026-11-30T00:00:00.000Z", "x")]).unwrap();
        let rows = query(&c, &GateLogQuery::default()).unwrap();
        assert_eq!(rows.iter().map(|r| r.reads).collect::<Vec<_>>(), vec![1, 1]);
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

    /// The log's thread on a disk with room, and how many rounds it made (it looks at the disk
    /// once a round).
    fn started(w: &WriterHandle) -> (GateLog, std::thread::JoinHandle<()>, Arc<AtomicU64>) {
        let rounds = Arc::new(AtomicU64::new(0));
        let r2 = rounds.clone();
        let (log, thread) = GateLog::start(
            w.clone(),
            Box::new(move || {
                r2.fetch_add(1, Ordering::Relaxed);
                Some(MIN_FREE_BYTES * 2)
            }),
        )
        .unwrap();
        (log, thread, rounds)
    }

    fn written(log: &GateLog, rows: u64, within: Duration) -> bool {
        let asked = std::time::Instant::now();
        while asked.elapsed() < within {
            if log.status().written >= rows {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    /// With nothing to write the thread sleeps: it made a round every [`FLUSH_EVERY`] in a
    /// daemon nobody read from (0.5 wakes a second). The first read starts a window, the
    /// identical reads inside it are its row, and the row is written when the window ends.
    #[test]
    fn an_idle_log_sleeps_and_a_read_is_written_one_window_later() {
        let (_d, w) = gate_writer();
        let (log, thread, rounds) = started(&w);
        std::thread::sleep(FLUSH_EVERY + Duration::from_millis(500));
        assert_eq!(rounds.load(Ordering::Relaxed), 0, "a round with no row");
        let a = Audience::new(Channel::Mcp);
        let asked = std::time::Instant::now();
        log.record(&a, None, items(1));
        std::thread::sleep(FLUSH_EVERY / 4);
        log.record(&a, None, items(1));
        assert!(written(&log, 1, FLUSH_EVERY * 3), "{:?}", log.status());
        assert!(
            asked.elapsed() >= FLUSH_EVERY,
            "written before its window ended"
        );
        assert_eq!(
            log.status().written,
            1,
            "the second read is the first one's row"
        );
        assert_eq!(rounds.load(Ordering::Relaxed), 1);
        // Asleep again.
        std::thread::sleep(FLUSH_EVERY + Duration::from_millis(500));
        assert_eq!(rounds.load(Ordering::Relaxed), 1, "a round with no row");
        log.stop();
        thread.join().unwrap();
    }

    /// The sleeping thread is woken by an answer recorded later, and by the stop, which still
    /// writes the rows that wait.
    #[test]
    fn a_sleeping_log_takes_a_late_answer_and_the_stop() {
        let (_d, w) = gate_writer();
        let (log, thread, _rounds) = started(&w);
        std::thread::sleep(Duration::from_millis(100));
        let a = Audience::new(Channel::Http);
        log.record_later(&a, None, Box::new(|| items(2)));
        assert!(written(&log, 2, FLUSH_EVERY * 3), "{:?}", log.status());
        std::thread::sleep(Duration::from_millis(100));
        log.record(&a, None, items(3));
        let asked = std::time::Instant::now();
        log.stop();
        thread.join().unwrap();
        assert!(
            asked.elapsed() < FLUSH_EVERY / 2,
            "the stop waited for a window"
        );
        assert_eq!(
            log.status().written,
            5,
            "rows waiting at the stop are written"
        );
    }

    /// Stopped while nothing waits, the thread ends at once.
    #[test]
    fn a_sleeping_log_with_no_row_ends_at_the_stop() {
        let (_d, w) = gate_writer();
        let (log, thread, rounds) = started(&w);
        std::thread::sleep(Duration::from_millis(100));
        let asked = std::time::Instant::now();
        log.stop();
        thread.join().unwrap();
        assert!(asked.elapsed() < FLUSH_EVERY / 2);
        assert_eq!(log.status().written, 0);
        assert!(rounds.load(Ordering::Relaxed) <= 1);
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
