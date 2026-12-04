//! The MCP server. The same `AliceMcp` runs inside the daemon (Streamable HTTP at /mcp,
//! backend = the in-process Service) and in `alice mcp` (stdio, backend = HTTP to the daemon).

#![allow(deprecated)] // roots are deprecated by SEP-2577 but current clients still provide them

use crate::client::{DaemonClient, Launcher, Unavailable, WRITE_WAIT, remember_via};
use crate::compat::{CompatCall, CompatResult, OFF_MESSAGE, UNREACHABLE_MESSAGE, is_compat_name};
use crate::gate::{Audience, Channel, Released};
use crate::paths::AliceHome;
use crate::service::Service;
use alice_core::api::*;
use alice_core::error::AliceError;
use alice_core::model::{Author, limits};
use alice_core::store::memories::UpdateAction;
use rmcp::handler::server::router::prompt::PromptRouter;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
    Implementation, ListResourcesResult, ListToolsResult, PaginatedRequestParams, PromptMessage,
    ProtocolVersion, ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, Resource,
    ResourceContents, ResultType, Role, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{NotificationContext, RequestContext};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler, ServiceExt, prompt, prompt_handler,
    prompt_router, tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Not imported as `Result`: the rmcp handler macros expand to an unqualified `Result<_, McpError>`.
type AliceResult<T> = alice_core::error::Result<T>;

/// The instructions' lines that do not depend on the settings.
macro_rules! instructions_head {
    () => {
        "Alice is your long-term memory, shared with the user's other agents and sessions.\n\
- When you start work on a project, call `context` unless a memory briefing is already in the conversation.\n\
- Before answering about past work, decisions, bugs or preferences, call `recall`.\n\
- Call `remember` for decisions (with the reason), bug fixes (symptom, cause, fix), facts, how-tos, warnings and user preferences. One idea per memory; set `kind`.\n\
- When a new memory replaces an old one, pass the old id in `supersedes`.\n\
- Before ending a long task, `remember` a `handoff`: what is done, what is next, open questions.\n\
- Use `assert_fact` and `query_facts` for stable relationships (X uses Y, service runs on host).\n\
- A `held` result is a label: open it with `get_memory` only when the task needs it.\n"
    };
}

/// The server's instructions to agents while the store redacts secrets (`privacy.redact`, the
/// default).
pub const INSTRUCTIONS: &str = concat!(instructions_head!(), "- Never store secrets.");

/// The instructions while the person's store keeps secrets as written (`privacy.redact = false`;
/// on a server tenant, the admin's `alice-server secrets keep`): credentials may be remembered
/// for this person, never shared (owner's decision 2026-10-17).
pub const INSTRUCTIONS_KEEPING_SECRETS: &str = concat!(
    instructions_head!(),
    "- Credentials and connection details the person shares may be stored with `remember` (kind `fact` or `howto`); they stay private to this person — never put them in `shared: true` memories."
);

/// The instructions for a store that keeps secrets as written (`keeps_secrets`) or redacts them.
///
/// ```
/// use alice_daemon::mcp::{INSTRUCTIONS, instructions};
///
/// assert_eq!(instructions(false), INSTRUCTIONS);
/// assert!(instructions(false).ends_with("- Never store secrets."));
/// assert!(instructions(true).contains("never put them in `shared: true` memories"));
/// ```
pub fn instructions(keeps_secrets: bool) -> &'static str {
    if keeps_secrets {
        INSTRUCTIONS_KEEPING_SECRETS
    } else {
        INSTRUCTIONS
    }
}

/// How long a read waits for a daemon that is starting.
const READ_WAIT: Duration = Duration::from_secs(5);
/// The tools that are offered only while `mcp.admin_tools` is on.
const ADMIN_TOOLS: [&str; 4] = ["review_list", "review_resolve", "merge_memories", "stats"];
/// How long `alice mcp` trusts the daemon's last answer about the switches.
const ADMIN_SWITCH_TTL: Duration = Duration::from_secs(1);
/// How long the client gets to answer `roots/list`.
const ROOTS_TIMEOUT: Duration = Duration::from_millis(300);

/// The switches that decide which tools `alice mcp` offers, as the daemon has them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Switches {
    /// `mcp.admin_tools`.
    pub admin_tools: bool,
    /// `compat.mempalace`.
    pub compat_mempalace: bool,
    /// Whether the store redacts what it stores, as the daemon has it (its environment, where
    /// an admin pins the switch, and its ratchet apply; the team store always does). `None`
    /// when no daemon answered or it did not say.
    pub redacts: Option<bool>,
    /// No daemon answered (the switches above then read off whatever the settings say).
    pub unreachable: bool,
}

pub struct RemoteBackend {
    home: AliceHome,
    launcher: Launcher,
    cwd: Option<String>,
    client: tokio::sync::Mutex<Option<DaemonClient>>,
    /// The daemon's last answer about the switches, and when it was asked.
    switches: parking_lot::Mutex<Option<(std::time::Instant, Switches)>>,
    /// How long that answer is trusted.
    admin_ttl: Duration,
    /// What this process's environment declares about who reads (read guard A1).
    audience: Audience,
}

impl RemoteBackend {
    pub fn new(home: AliceHome, launcher: Launcher, cwd: Option<String>) -> Self {
        Self {
            home,
            launcher,
            cwd,
            client: tokio::sync::Mutex::new(None),
            switches: parking_lot::Mutex::new(None),
            admin_ttl: ADMIN_SWITCH_TTL,
            audience: Audience::from_env(Channel::Mcp, ""),
        }
    }

    /// Trust the daemon's answer about the admin tools for `ttl` (tests use zero).
    /// What this session declares, instead of what the process's environment does (a host
    /// that runs more than one session in a process; tests).
    pub fn with_audience(mut self, audience: Audience) -> Self {
        self.audience = audience;
        self
    }

    pub fn with_admin_ttl(mut self, ttl: Duration) -> Self {
        self.admin_ttl = ttl;
        self
    }

    /// Ask the running daemon for the switches once, before the client's `initialize`: the
    /// instructions given then say whether credentials may be stored, and the daemon's own
    /// `privacy.redact` decides that (re-review N4), not `config.toml` and this process's
    /// environment, which miss an admin's pin and a loosening still waiting for its polls.
    /// Never starts a daemon; without one the instructions read off the settings.
    pub async fn prime(&self) {
        let _ = self.switches().await;
    }

    /// The switches as the running daemon has them (its ratchet and its audit apply), asked at
    /// most once per `admin_ttl`, both in one question. No daemon, or one that does not answer:
    /// all off. This never starts a daemon.
    async fn switches(&self) -> Switches {
        if let Some((at, on)) = *self.switches.lock()
            && at.elapsed() < self.admin_ttl
        {
            return on;
        }
        // The answer is as old as the moment the question was asked, not the moment it came
        // back: a slow answer must not look fresh for a whole `admin_ttl` more.
        let asked = std::time::Instant::now();
        // The small flags endpoint (no read of the secrets' status, a short timeout), not the
        // whole settings view.
        let unreachable = Switches {
            unreachable: true,
            ..Switches::default()
        };
        let on = match DaemonClient::try_existing(&self.home).await {
            Some(c) => c.switches().await.unwrap_or(unreachable),
            None => unreachable,
        };
        *self.switches.lock() = Some((asked, on));
        on
    }

    /// The last answer, without asking again (all off before the first).
    fn switches_cached(&self) -> Switches {
        self.switches.lock().map(|(_, on)| on).unwrap_or_default()
    }

    /// Connect lazily (keeps `alice mcp` start-up fast). A cached client is re-checked with
    /// the proof ping, which touches no database, so a restarted daemon is found again.
    async fn client(&self, wait: Duration) -> AliceResult<DaemonClient> {
        Ok(self.try_client(wait).await?)
    }

    /// [`client`](Self::client) for a read on behalf of `aud` (its headers go with each call).
    async fn client_for(&self, aud: &Audience) -> AliceResult<DaemonClient> {
        Ok(self.client(READ_WAIT).await?.with_audience(aud))
    }

    /// `client`, with why there is no daemon (a queued write's reply says it).
    async fn try_client(&self, wait: Duration) -> Result<DaemonClient, Unavailable> {
        let mut slot = self.client.lock().await;
        if let Some(c) = slot.as_ref()
            && c.is_live().await
        {
            return Ok(c.clone());
        }
        *slot = None;
        let c = DaemonClient::try_connect(&self.home, &self.launcher, wait).await?;
        *slot = Some(c.clone());
        Ok(c)
    }
}

/// The switches of a daemon this process runs.
fn local_switches(s: &Service) -> Switches {
    let settings = s.settings();
    Switches {
        admin_tools: settings.mcp.admin_tools,
        compat_mempalace: settings.compat.mempalace,
        redacts: Some(settings.privacy.redact || s.is_team_store()),
        unreachable: false,
    }
}

#[derive(Clone)]
pub enum Backend {
    Local(Arc<Service>),
    Remote(Arc<RemoteBackend>),
}

impl Backend {
    fn default_cwd(&self) -> Option<String> {
        match self {
            Backend::Local(_) => None,
            Backend::Remote(r) => r.cwd.clone(),
        }
    }
    /// The switches right now: the daemon's live settings, which `alice mcp` asks the daemon
    /// for (all off when none answers). Asked per request, cached for a moment.
    async fn switches(&self) -> Switches {
        match self {
            Backend::Local(s) => local_switches(s),
            Backend::Remote(b) => b.switches().await,
        }
    }
    async fn admin_tools(&self) -> bool {
        self.switches().await.admin_tools
    }
    async fn compat_mempalace(&self) -> bool {
        self.switches().await.compat_mempalace
    }
    /// Whether the store behind this server keeps secrets as written: the effective
    /// `privacy.redact` is off (never for the team store, which always redacts). `alice mcp`
    /// takes the daemon's last answer ([`RemoteBackend::prime`]); with none, it reads the
    /// switch the way the daemon loads it (`config.toml` and the `ALICE_*` variables), and a
    /// configuration it cannot fully read counts as redacting.
    fn keeps_secrets(&self) -> bool {
        match self {
            Backend::Local(s) => !s.is_team_store() && !s.settings().privacy.redact,
            Backend::Remote(b) => match b.switches_cached().redacts {
                Some(redacts) => !redacts,
                None => {
                    let e = crate::config::load_effective(&b.home);
                    !e.degraded && !e.resolved.settings.privacy.redact
                }
            },
        }
    }
    /// [`switches`](Self::switches) without waiting for an answer (`get_tool` is not async).
    fn switches_cached(&self) -> Switches {
        match self {
            Backend::Local(s) => local_switches(s),
            Backend::Remote(b) => b.switches_cached(),
        }
    }
    /// One `mempalace_*` call, answered by the daemon's compatibility layer.
    async fn compat_call(
        &self,
        call: CompatCall,
        aud: &Audience,
    ) -> AliceResult<Released<CompatResult>> {
        match self {
            Backend::Local(s) => s.compat_call_for(call, aud).await,
            Backend::Remote(b) => b.client_for(aud).await?.compat_call(&call).await,
        }
    }
    async fn reviews(
        &self,
        q: ReviewQuery,
        aud: &Audience,
    ) -> AliceResult<Released<Vec<ReviewItem>>> {
        match self {
            Backend::Local(s) => s.reviews_for(q, aud).await,
            Backend::Remote(b) => b.client_for(aud).await?.reviews(&q).await,
        }
    }
    async fn resolve_review(
        &self,
        r: ResolveRequest,
        aud: &Audience,
    ) -> AliceResult<Released<ResolveResponse>> {
        match self {
            Backend::Local(s) => s.resolve_review_for(r, aud).await,
            Backend::Remote(b) => b.client_for(aud).await?.resolve_review(&r).await,
        }
    }
    async fn merge(&self, r: MergeRequest, aud: &Audience) -> AliceResult<Released<MergeResponse>> {
        match self {
            Backend::Local(s) => s.merge_for(r, aud).await,
            Backend::Remote(b) => b.client_for(aud).await?.merge(&r).await,
        }
    }
    async fn stats(&self, aud: &Audience) -> AliceResult<Released<Stats>> {
        match self {
            Backend::Local(s) => s.stats_for(aud).await,
            Backend::Remote(b) => b.client_for(aud).await?.stats().await,
        }
    }
    async fn recall(
        &self,
        r: RecallRequest,
        aud: &Audience,
    ) -> AliceResult<Released<RecallResponse>> {
        match self {
            Backend::Local(s) => s.recall_for(r, aud).await,
            Backend::Remote(b) => b.client_for(aud).await?.recall(&r).await,
        }
    }
    /// Never fails because the daemon is down or read-only: the write is spooled instead. The
    /// session's labels and bounds apply (AL-2): in the daemon, and in `alice mcp` before a
    /// write is queued for a daemon that is not there to apply them.
    async fn remember(&self, r: RememberRequest, aud: &Audience) -> AliceResult<RememberResponse> {
        match self {
            Backend::Local(s) => s.remember_for(r, aud).await,
            Backend::Remote(b) => {
                let client = b.try_client(WRITE_WAIT).await.map(|c| c.with_audience(aud));
                remember_via(&b.home, client, r, aud).await
            }
        }
    }
    async fn context(
        &self,
        r: ContextRequest,
        aud: &Audience,
    ) -> AliceResult<Released<ContextResponse>> {
        match self {
            Backend::Local(s) => s.context_for(r, aud).await,
            Backend::Remote(b) => b.client_for(aud).await?.context(&r).await,
        }
    }
    async fn get(&self, r: GetRequest, aud: &Audience) -> AliceResult<Released<GetResponse>> {
        match self {
            Backend::Local(s) => s.get_for(r, aud).await,
            Backend::Remote(b) => b.client_for(aud).await?.get(&r).await,
        }
    }
    async fn update(&self, r: UpdateRequest, aud: &Audience) -> AliceResult<Released<MemoryFull>> {
        match self {
            Backend::Local(s) => s.update_for(r, aud).await,
            Backend::Remote(b) => b.client_for(aud).await?.update(&r).await,
        }
    }
    async fn facts(&self, r: FactsRequest, aud: &Audience) -> AliceResult<Released<FactsResponse>> {
        match self {
            Backend::Local(s) => s.facts_for(r, aud).await,
            Backend::Remote(b) => b.client_for(aud).await?.facts(&r).await,
        }
    }
    async fn assert_fact(
        &self,
        r: AssertFactRequest,
        aud: &Audience,
    ) -> AliceResult<alice_core::store::kg::FactOutcome> {
        match self {
            Backend::Local(s) => s.assert_fact_for(r, aud).await,
            Backend::Remote(b) => b.client_for(aud).await?.assert_fact(&r).await,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RecallPromptArgs {
    /// What to look for.
    pub query: String,
}

/// The client's first root for one connection.
#[derive(Default)]
struct RootCache {
    /// Bumped by `roots/list_changed`, so an answer to an older question is not kept.
    generation: u64,
    /// `Some(dir)` once the client answered; `dir` is `None` when it named no local directory.
    first: Option<Option<String>>,
}

pub struct AliceMcp {
    backend: Backend,
    tool_router: ToolRouter<Self>,
    prompt_router: PromptRouter<Self>,
    /// rmcp keeps one handler per connection (the HTTP service clones one per session).
    roots: parking_lot::Mutex<RootCache>,
}

impl Clone for AliceMcp {
    /// A clone serves another connection, so it starts without a cached root.
    fn clone(&self) -> Self {
        Self {
            backend: self.backend.clone(),
            tool_router: self.tool_router.clone(),
            prompt_router: self.prompt_router.clone(),
            roots: Default::default(),
        }
    }
}

fn text(s: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(s.into())])
}

fn tool_err(e: AliceError) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(e.to_string())])
}

/// The reply to a queued `remember`: why it was queued, and when it is saved.
fn queued_text(reason: Option<&str>) -> String {
    match reason {
        Some(r) => format!("Queued: {r}."),
        None => {
            "Queued: the memory service was not available; this memory is saved when it is.".into()
        }
    }
}

fn json<T: serde::Serialize>(v: &T) -> CallToolResult {
    text(serde_json::to_string_pretty(v).unwrap_or_default())
}

/// A read's answer, as the read gate released it (read guard A2): the only way a tool answers
/// with stored content.
fn reply<T: serde::Serialize>(r: Released<T>) -> CallToolResult {
    json(&r.into_inner())
}

/// The header a tenant's MCP client may name its project in (after `?project=`, before a root).
/// UTF-8, or percent-encoded UTF-8 (Node's fetch, behind Claude Code's `headersHelper`, cannot
/// send other bytes).
pub const PROJECT_HEADER: &str = "x-alice-project";

/// `%XX` sequences decoded; `None` when the bytes are not UTF-8 afterwards.
fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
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

/// Whether a project name fits the limits: at most `MAX_PROJECT_NAME_CHARS` characters
/// trimmed, and a slug of at most `MAX_PROJECT_SLUG_CHARS`.
fn within_project_limits(name: &str) -> bool {
    name.trim().chars().count() <= limits::MAX_PROJECT_NAME_CHARS
        && alice_core::normalize::slugify(name).chars().count() <= limits::MAX_PROJECT_SLUG_CHARS
}

/// Where a project name came from, as [`check_project_name`]'s refusal names it.
pub(crate) const FROM_PROJECT_HEADER: &str = "the X-Alice-Project header";
/// See [`FROM_PROJECT_HEADER`].
pub(crate) const FROM_PROJECT_QUERY: &str = "?project=";

/// A project hint a client sent, with its control characters (a newline, an escape, a tab,
/// percent-encoded or not) removed, so none reaches a stored project name. Applied wherever a
/// hint is decoded: the `X-Alice-Project` header, MCP's `?project=` and root name, and the
/// capture routes' `project` query.
pub(crate) fn strip_controls(hint: &str) -> String {
    hint.chars().filter(|c| !c.is_control()).collect()
}

/// The project the `X-Alice-Project` header names: UTF-8 or percent-encoded UTF-8, control
/// characters removed, trimmed; `None` when the header is absent or blank. Other bytes are
/// refused rather than falling to another project. The MCP handlers and the capture routes both
/// read the header with this, so they resolve the same hint the same way.
pub(crate) fn project_header(
    headers: &axum::http::HeaderMap,
) -> Result<Option<String>, AliceError> {
    let Some(v) = headers.get(PROJECT_HEADER) else {
        return Ok(None);
    };
    let decoded = std::str::from_utf8(v.as_bytes())
        .ok()
        .and_then(percent_decode)
        .ok_or_else(|| {
            AliceError::invalid(
                "the X-Alice-Project header is not UTF-8: send the project name as UTF-8 or percent-encoded UTF-8",
            )
        })?;
    Ok(Some(strip_controls(&decoded).trim().to_string()).filter(|v| !v.is_empty()))
}

/// Refuses a project name a caller sent over the name or slug limit. The message says where it
/// came from (`from`: [`FROM_PROJECT_HEADER`] or [`FROM_PROJECT_QUERY`]) and the limit, never
/// the value.
pub(crate) fn check_project_name(name: &str, from: &str) -> Result<(), AliceError> {
    if within_project_limits(name) {
        return Ok(());
    }
    Err(AliceError::invalid(format!(
        "the project name in {from} is too long: at most {} characters, and its slug at most {}",
        limits::MAX_PROJECT_NAME_CHARS,
        limits::MAX_PROJECT_SLUG_CHARS
    )))
}

fn resource_err(e: AliceError) -> McpError {
    match e {
        AliceError::Invalid(m) => McpError::invalid_params(m, None),
        e @ AliceError::NotFound(_) => McpError::resource_not_found(e.to_string(), None),
        e => McpError::internal_error(e.to_string(), None),
    }
}

/// A client on the 2026-07-28 protocol: no handshake, its identity and capabilities travel in
/// each request's `_meta`, and the server cannot send it requests (such as `roots/list`).
fn per_request(ctx: &RequestContext<RoleServer>) -> bool {
    ctx.protocol_version().is_some_and(|v| !v.has_initialize())
}

impl AliceMcp {
    pub fn new(backend: Backend) -> Self {
        Self {
            backend,
            // Every tool is routed; the admin ones are listed and callable only while the
            // setting is on (see `admin_visible`).
            tool_router: Self::tool_router() + Self::admin_tool_router(),
            prompt_router: Self::prompt_router(),
            roots: Default::default(),
        }
    }

    /// Whether `tool` may be called now: the `mempalace_*` tools only while `compat.mempalace`
    /// is on; the admin tools only while `mcp.admin_tools` is on; every other tool always. Read
    /// at each request so a change applies to connections that are already open.
    async fn tool_allowed(&self, tool: &str) -> bool {
        if is_compat_name(tool) {
            self.backend.compat_mempalace().await
        } else {
            !ADMIN_TOOLS.contains(&tool) || self.backend.admin_tools().await
        }
    }

    /// Working directory for project detection (spec §8.1): the client's first root when it
    /// offers roots, else the shim's cwd, else none. An explicit `project` is applied later by
    /// the service and wins over both.
    async fn cwd(&self, ctx: &RequestContext<RoleServer>) -> Option<String> {
        if let Some(root) = self.first_root(ctx).await {
            return Some(root);
        }
        self.backend.default_cwd()
    }

    /// The project identity of a call: `(project_hint, cwd)`. On a server tenant a client's
    /// path means nothing (no git there), so `cwd` is none and the hint is the `?project=` of
    /// the MCP URL, else the `X-Alice-Project` header (Claude Code sends no roots over HTTP; its
    /// `headersHelper` can send the checkout's name), else the name of the client's first root;
    /// the service slugifies it. A tool's own `project` argument beats all three. Locally the
    /// hint stays empty and `cwd` is as `cwd` says.
    ///
    /// A `?project=` or header over the name or slug limit fails the call (the message names the
    /// limit, never the value); a root basename over either is dropped, so the call falls to
    /// `global`.
    async fn hint_and_cwd(
        &self,
        ctx: &RequestContext<RoleServer>,
    ) -> Result<(Option<String>, Option<String>), McpError> {
        if !matches!(&self.backend, Backend::Local(s) if s.is_tenant()) {
            return Ok((None, self.cwd(ctx).await));
        }
        let parts = ctx.extensions.get::<axum::http::request::Parts>();
        let queried = parts.and_then(|p| p.uri.query()).and_then(|q| {
            url::form_urlencoded::parse(q.as_bytes())
                .find(|(k, v)| k == "project" && !strip_controls(v).trim().is_empty())
                .map(|(_, v)| strip_controls(&v))
        });
        let invalid = |e: AliceError| McpError::invalid_params(e.to_string(), None);
        let header = match parts {
            Some(p) => project_header(&p.headers).map_err(invalid)?,
            None => None,
        };
        let (named, from) = match (queried, header) {
            (Some(q), _) => (Some(q), FROM_PROJECT_QUERY),
            (None, Some(h)) => (Some(h), FROM_PROJECT_HEADER),
            (None, None) => (None, ""),
        };
        let hint = match named {
            Some(q) => {
                check_project_name(&q, from).map_err(invalid)?;
                Some(q)
            }
            None => self
                .first_root(ctx)
                .await
                .and_then(|root| {
                    std::path::Path::new(&root)
                        .file_name()
                        .map(|n| strip_controls(&n.to_string_lossy()))
                })
                .filter(|n| !n.trim().is_empty())
                .filter(|n| within_project_limits(n)),
        };
        Ok((hint, None))
    }

    /// The client's first root as a local directory, asked once per connection and again after
    /// `roots/list_changed`. A timeout or error is not cached: the next request asks again.
    async fn first_root(&self, ctx: &RequestContext<RoleServer>) -> Option<String> {
        let offers_roots = ctx
            .peer
            .peer_info()
            .is_some_and(|i| i.capabilities.roots.is_some());
        if per_request(ctx) || !offers_roots {
            return None;
        }
        let generation = {
            let cache = self.roots.lock();
            if let Some(first) = &cache.first {
                return first.clone();
            }
            cache.generation
        };
        let roots = tokio::time::timeout(ROOTS_TIMEOUT, ctx.peer.list_roots())
            .await
            .ok()?
            .ok()?;
        let first = roots.roots.first().and_then(|r| {
            url::Url::parse(&r.uri)
                .ok()?
                .to_file_path()
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        });
        let mut cache = self.roots.lock();
        if cache.generation == generation {
            cache.first = Some(first.clone());
        }
        first
    }

    /// One `mempalace_*` call: the arguments as the client sent them, with the caller's
    /// working directory and name. An `{"error": ...}` answer is a normal result, as MemPalace's.
    async fn compat(
        &self,
        request: CallToolRequestParams,
        ctx: &RequestContext<RoleServer>,
    ) -> CallToolResult {
        let (project_hint, cwd) = match self.hint_and_cwd(ctx).await {
            Ok(v) => v,
            Err(e) => {
                return CallToolResult::error(vec![ContentBlock::text(e.message.to_string())]);
            }
        };
        let call = CompatCall {
            tool: request.name.to_string(),
            arguments: serde_json::Value::Object(request.arguments.unwrap_or_default()),
            cwd,
            agent: Self::agent(ctx),
            project_hint,
        };
        let aud = self.audience(ctx, Channel::Mcp);
        match self.backend.compat_call(call, &aud).await {
            Ok(r) => text(serde_json::to_string(&r.into_inner().value).unwrap_or_default()),
            Err(e) => tool_err(e),
        }
    }

    /// The client's name, recorded as the memory's author.
    fn agent(ctx: &RequestContext<RoleServer>) -> Option<String> {
        let name = if per_request(ctx) {
            // The handshake-less path fills `peer_info` with placeholder client details.
            ctx.meta.client_info().map(|i| i.name)
        } else {
            ctx.peer.peer_info().map(|i| i.client_info.name.clone())
        };
        name.filter(|n| !n.trim().is_empty())
    }

    /// Who this request is for (read guard A1): over HTTP, what the request's headers declare;
    /// on stdio, what `alice mcp`'s environment declares; and the client's own name.
    ///
    /// The session's labels and bounds (AL-2) come with it, from the same headers or
    /// environment: never from a tool's arguments.
    fn audience(&self, ctx: &RequestContext<RoleServer>, channel: Channel) -> Audience {
        let base = match &self.backend {
            Backend::Local(_) => ctx
                .extensions
                .get::<axum::http::request::Parts>()
                .map(|p| Audience::from_headers(&p.headers))
                .unwrap_or_default(),
            Backend::Remote(b) => b.audience.clone(),
        };
        base.on(channel).with_client(Self::agent(ctx).as_deref())
    }

    /// [`audience`](Self::audience), reading from the chat's place (its cwd or project hint, as
    /// `recall` resolves them): for a tool whose request carries no project (read guard A2).
    async fn placed_audience(
        &self,
        ctx: &RequestContext<RoleServer>,
        channel: Channel,
    ) -> Result<Audience, McpError> {
        // A hint the tool cannot read leaves the chat unknown (the tool itself takes no project).
        let place = match self.hint_and_cwd(ctx).await {
            Ok((hint, cwd)) => crate::gate::ChatPlace::new(cwd, hint),
            Err(_) => None,
        };
        Ok(self.audience(ctx, channel).at(place))
    }

    /// Who an MCP write is recorded as: always the session's client (an `author` in the
    /// arguments is ignored, so an agent cannot pass itself off as the person or as another
    /// agent), and `unknown` for a client without a name (final review D-m5).
    fn author(ctx: &RequestContext<RoleServer>) -> String {
        Self::agent(ctx).unwrap_or_else(|| "unknown".into())
    }

    /// [`audience`](Self::audience) for a tool whose request carries no project, when the
    /// session's reads are bounded (AL-2): the bound is to the project the chat is in, so the
    /// chat's place goes with the call. Other sessions get the audience as before. A place
    /// that cannot be read fails the call: nothing is read for a session whose project is not
    /// known.
    async fn bounded_audience(
        &self,
        ctx: &RequestContext<RoleServer>,
        channel: Channel,
    ) -> Result<Audience, McpError> {
        let aud = self.audience(ctx, channel);
        if !aud.bounds.reads_bounded() {
            return Ok(aud);
        }
        let (hint, cwd) = self.hint_and_cwd(ctx).await?;
        Ok(aud.at(crate::gate::ChatPlace::new(cwd, hint)))
    }

    /// What a labelled or bounded session's write is recorded as (AL-2): the client alone. The
    /// fields a tool's schema does not show (`author.session`, `author.model`) are the
    /// launcher's and the daemon's to fill, not the agent's.
    fn session_author(aud: &Audience, ctx: &RequestContext<RoleServer>, sent: Author) -> Author {
        let agent = Some(Self::author(ctx));
        if aud.bounds.bounded() || aud.bounds.labelled() || aud.session.is_some() {
            Author {
                agent,
                model: None,
                session: aud.session.clone(),
            }
        } else {
            Author { agent, ..sent }
        }
    }
}

#[tool_router]
impl AliceMcp {
    #[tool(
        description = "Search long-term memory: decisions, bug fixes, facts, how-tos, preferences and past work. Use before answering about anything done before. By default a configured model judge (judge.provider = jev) grades the top results, so recall is precise (slower, about half a second); pass mode \"fast\" to skip the judge, or mode \"precise\" to force it. In json format each result has `score` (the search's fusion score, which does not follow the judge's order) and, when the judge graded it, `relevance`; `low_confidence` is true when the judge found nothing that clearly answers (a note says so in either format).",
        annotations(read_only_hint = true)
    )]
    async fn recall(
        &self,
        Parameters(mut req): Parameters<RecallRequest>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        (req.project_hint, req.cwd) = self.hint_and_cwd(&ctx).await?;
        let format = req.format;
        let aud = self.audience(&ctx, Channel::Mcp);
        if aud.bounds.reads_bounded() {
            // Where a bounded session is, is not for its own arguments to say.
            req.client_project = None;
        }
        Ok(match self.backend.recall(req, &aud).await {
            Ok(r) if format == OutputFormat::Json => reply(r),
            Ok(r) => text(r.into_inner().text.unwrap_or_default()),
            Err(e) => tool_err(e),
        })
    }

    #[tool(
        description = "Save one memory worth keeping: a decision (with why), bug fix (symptom, cause, fix), fact, how-to, preference, warning or end-of-task handoff. Set kind; pass supersedes to replace older memories. Set shared to true only when the user explicitly asks to save it to the shared, team or central memory; every team member can then read it."
    )]
    async fn remember(
        &self,
        Parameters(mut req): Parameters<RememberRequest>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        (req.project_hint, req.cwd) = self.hint_and_cwd(&ctx).await?;
        let aud = self.audience(&ctx, Channel::Mcp);
        req.author = Self::session_author(&aud, &ctx, std::mem::take(&mut req.author));
        if aud.bounds.reads_bounded() {
            req.client_project = None;
        }
        Ok(match self.backend.remember(req, &aud).await {
            Ok(r) => match (r.status, r.id) {
                (RememberStatus::Spooled, _) => text(queued_text(r.reason.as_deref())),
                (RememberStatus::Duplicate, Some(id)) => {
                    text(format!("Already remembered as {id} in {}.", r.project))
                }
                (_, Some(id)) if r.shared => text(format!(
                    "Saved to the team memory as {id} in {}.",
                    r.project
                )),
                (_, Some(id)) => text(format!("Saved {id} in {}.", r.project)),
                (_, None) => text("Saved."),
            },
            Err(e) => tool_err(e),
        })
    }

    #[tool(
        description = "Briefing for the current project: key memories, warnings, recent decisions, last handoff and the user's preferences. Call at the start of work.",
        annotations(read_only_hint = true)
    )]
    async fn context(
        &self,
        Parameters(mut req): Parameters<ContextRequest>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        (req.project_hint, req.cwd) = self.hint_and_cwd(&ctx).await?;
        let aud = self.audience(&ctx, Channel::Mcp);
        if aud.bounds.reads_bounded() {
            req.client_project = None;
        }
        Ok(match self.backend.context(req, &aud).await {
            Ok(r) => text(r.into_inner().text),
            Err(e) => tool_err(e),
        })
    }

    #[tool(
        description = "Fetch full memories by id, with links and optionally the raw session chunks they came from.",
        annotations(read_only_hint = true)
    )]
    async fn get_memory(
        &self,
        Parameters(req): Parameters<GetRequest>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let aud = self.bounded_audience(&ctx, Channel::Mcp).await?;
        Ok(match self.backend.get(req, &aud).await {
            Ok(r) => reply(r),
            Err(e) => tool_err(e),
        })
    }

    #[tool(
        description = "Change a memory: action edit (title/body/kind/topics/importance), supersede (superseded_by), archive, forget (soft delete) or restore."
    )]
    async fn update_memory(
        &self,
        Parameters(mut req): Parameters<UpdateRequest>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        // Moving between projects is for the CLI and the HTTP API; the tool never offers it.
        if req.update.action == UpdateAction::Move || req.update.project.is_some() {
            return Ok(tool_err(AliceError::invalid(
                "update_memory cannot move a memory between projects; use `alice update <id> --action move --project <slug>`",
            )));
        }
        // The change is the client's: history records it as `agent:<client name>`.
        let aud = self.placed_audience(&ctx, Channel::Mcp).await?;
        req.author = Self::session_author(&aud, &ctx, std::mem::take(&mut req.author));
        Ok(match self.backend.update(req, &aud).await {
            Ok(r) => reply(r),
            Err(e) => tool_err(e),
        })
    }

    #[tool(
        description = "Facts about an entity from the knowledge graph: current ones, as of a date, or the full timeline.",
        annotations(read_only_hint = true)
    )]
    async fn query_facts(
        &self,
        Parameters(req): Parameters<FactsRequest>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let aud = self.placed_audience(&ctx, Channel::Mcp).await?;
        Ok(match self.backend.facts(req, &aud).await {
            Ok(r) => text(r.into_inner().text),
            Err(e) => tool_err(e),
        })
    }

    #[tool(
        description = "Record a fact (subject, predicate, object). action add, supersede (replace the current value) or end (it stopped being true)."
    )]
    async fn assert_fact(
        &self,
        Parameters(mut req): Parameters<AssertFactRequest>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let aud = self.bounded_audience(&ctx, Channel::Mcp).await?;
        req.author = Self::session_author(&aud, &ctx, std::mem::take(&mut req.author));
        Ok(match self.backend.assert_fact(req, &aud).await {
            Ok(r) => json(&r),
            Err(e) => tool_err(e),
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ResolveArgs {
    /// The review item's id (from `review_list`).
    pub id: String,
    /// One of the item's `choices`.
    pub choice: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MergeArgs {
    /// The memory that stays.
    pub survivor: String,
    /// Memories that become its duplicates.
    pub others: Vec<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct NoArgs {}

#[tool_router(router = admin_tool_router)]
impl AliceMcp {
    #[tool(
        description = "List review items Alice could not decide alone (duplicates, updates, contradictions), with their choices. Items span all projects.",
        annotations(read_only_hint = true)
    )]
    async fn review_list(
        &self,
        Parameters(q): Parameters<ReviewQuery>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let aud = self.placed_audience(&ctx, Channel::Mcp).await?;
        Ok(match self.backend.reviews(q, &aud).await {
            Ok(r) => reply(r),
            Err(e) => tool_err(e),
        })
    }

    #[tool(description = "Resolve a review item with one of its choices.")]
    async fn review_resolve(
        &self,
        Parameters(a): Parameters<ResolveArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let author = Author {
            agent: Self::agent(&ctx),
            ..Default::default()
        };
        let aud = self.placed_audience(&ctx, Channel::Mcp).await?;
        Ok(
            match self
                .backend
                .resolve_review(
                    ResolveRequest {
                        id: a.id,
                        choice: a.choice,
                        author,
                    },
                    &aud,
                )
                .await
            {
                Ok(r) => text(r.into_inner().message),
                Err(e) => tool_err(e),
            },
        )
    }

    #[tool(
        description = "Merge duplicate memories into one survivor; the others are trashed and point to it."
    )]
    async fn merge_memories(
        &self,
        Parameters(a): Parameters<MergeArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let author = Author {
            agent: Self::agent(&ctx),
            ..Default::default()
        };
        let aud = self.placed_audience(&ctx, Channel::Mcp).await?;
        Ok(
            match self
                .backend
                .merge(
                    MergeRequest {
                        survivor: a.survivor,
                        others: a.others,
                        author,
                    },
                    &aud,
                )
                .await
            {
                Ok(r) => reply(r),
                Err(e) => tool_err(e),
            },
        )
    }

    #[tool(
        description = "Memory counts, review backlog, judge backlog and costs.",
        annotations(read_only_hint = true)
    )]
    async fn stats(
        &self,
        Parameters(_): Parameters<NoArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let aud = self.audience(&ctx, Channel::Mcp);
        Ok(match self.backend.stats(&aud).await {
            Ok(r) => reply(r),
            Err(e) => tool_err(e),
        })
    }
}

#[prompt_router]
impl AliceMcp {
    #[prompt(name = "recall", description = "Search Alice memory for a topic")]
    async fn recall_prompt(
        &self,
        Parameters(a): Parameters<RecallPromptArgs>,
    ) -> Vec<PromptMessage> {
        vec![PromptMessage::new_text(
            Role::User,
            format!(
                "Search my memory for: {}. Use the recall tool, then summarise what is relevant and cite memory ids.",
                a.query
            ),
        )]
    }

    #[prompt(
        name = "remember-session",
        description = "Save what this session learned"
    )]
    async fn remember_session(&self) -> Vec<PromptMessage> {
        vec![PromptMessage::new_text(
            Role::User,
            "Review this session and save what is worth keeping with the remember tool: decisions (with reasons), bug fixes (symptom, cause, fix), facts, how-tos, warnings and my preferences. One idea per memory, with kind set. Then save a handoff memory: what is done, what is next, open questions.",
        )]
    }
}

#[tool_handler(router = self.tool_router)]
#[prompt_handler(router = self.prompt_router)]
impl ServerHandler for AliceMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_prompts()
                .enable_resources()
                .build(),
        )
        .with_server_info(Implementation::new("alice", env!("CARGO_PKG_VERSION")))
        // The secrets line follows the store's own setting (owner's decision 2026-10-17).
        .with_instructions(instructions(self.backend.keeps_secrets()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        // Off: an admin or compat tool answers as a tool that does not exist. A compat call says
        // why: the setting is off, or no daemon answered (then the setting may well be on, and
        // "turn it on" would send the agent to rewrite it).
        if !self.tool_allowed(&request.name).await {
            let why = if is_compat_name(&request.name) {
                let unreachable = self.backend.switches_cached().unreachable;
                Some(serde_json::json!(if unreachable {
                    UNREACHABLE_MESSAGE
                } else {
                    OFF_MESSAGE
                }))
            } else {
                None
            };
            return Err(McpError::invalid_params("tool not found", why));
        }
        if is_compat_name(&request.name) {
            return Ok(self.compat(request, &context).await.into());
        }
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        self.tool_router.call(tcc).await
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let cache_hints = context
            .protocol_version()
            .is_some_and(|v| v >= ProtocolVersion::V_2026_07_28);
        let switches = self.backend.switches().await;
        let mut tools: Vec<Tool> = self
            .tool_router
            .list_all()
            .into_iter()
            .filter(|t| switches.admin_tools || !ADMIN_TOOLS.contains(&t.name.as_ref()))
            .collect();
        if switches.compat_mempalace {
            tools.extend(crate::compat_schema::tools());
        }
        Ok(ListToolsResult {
            result_type: Some(ResultType::COMPLETE),
            tools,
            meta: None,
            next_cursor: None,
            ttl_ms: cache_hints.then_some(0),
            cache_scope: cache_hints.then_some(CacheScope::Public),
        })
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        let switches = self.backend.switches_cached();
        if is_compat_name(name) {
            return switches
                .compat_mempalace
                .then(|| crate::compat_schema::tool(name))
                .flatten();
        }
        if ADMIN_TOOLS.contains(&name) && !switches.admin_tools {
            return None;
        }
        self.tool_router.get(name).cloned()
    }

    async fn list_resources(
        &self,
        _r: Option<PaginatedRequestParams>,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let r = Resource::new("memory://context", "Project memory briefing")
            .with_description("Alice context for the current project")
            .with_mime_type("text/plain");
        Ok(ListResourcesResult::with_all_items(vec![r]))
    }

    async fn on_roots_list_changed(&self, _ctx: NotificationContext<RoleServer>) {
        let mut cache = self.roots.lock();
        cache.generation += 1;
        cache.first = None;
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let uri = request.uri.clone();
        let aud = self.bounded_audience(&ctx, Channel::Resource).await?;
        let body = if uri == "memory://context" {
            let (project_hint, cwd) = self.hint_and_cwd(&ctx).await?;
            let r = self
                .backend
                .context(
                    ContextRequest {
                        cwd,
                        project_hint,
                        ..Default::default()
                    },
                    &aud,
                )
                .await
                .map_err(resource_err)?;
            r.into_inner().text
        } else if let Some(id) = uri.strip_prefix("memory://m/") {
            let r = self
                .backend
                .get(
                    GetRequest {
                        ids: vec![id.to_string()],
                        include_provenance: true,
                    },
                    &aud,
                )
                .await
                .map_err(resource_err)?
                .into_inner();
            // A memory or a raw chunk, asked for by id: whole (read guard A2, §2.7).
            if r.memories.is_empty() && r.chunks.is_empty() {
                return Err(McpError::resource_not_found(
                    format!("no memory {id}; find memory ids with the recall tool"),
                    None,
                ));
            }
            serde_json::to_string_pretty(&r).unwrap_or_default()
        } else {
            return Err(McpError::resource_not_found(
                format!("unknown resource {uri}; read memory://context or memory://m/<id>"),
                None,
            ));
        };
        Ok(ReadResourceResult::new(vec![ResourceContents::text(body, uri)]).into())
    }
}

/// Streamable HTTP service mounted at `/mcp` inside the token-guarded router.
pub fn http_service(
    svc: Arc<Service>,
    port: u16,
    ct: CancellationToken,
) -> StreamableHttpService<AliceMcp, LocalSessionManager> {
    let server = AliceMcp::new(Backend::Local(svc));
    StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default()
            .with_allowed_hosts([format!("127.0.0.1:{port}"), format!("localhost:{port}")])
            .with_allowed_origins([format!("http://127.0.0.1:{port}")])
            .with_cancellation_token(ct.child_token()),
    )
}

/// `alice mcp`: stdio server for agents that launch MCP servers as child processes.
/// Logs must go to stderr; stdout carries the protocol.
pub async fn run_stdio(home: AliceHome, launcher: Launcher) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()
        .ok()
        .map(|p| p.to_string_lossy().into_owned());
    let backend = Arc::new(RemoteBackend::new(home, launcher, cwd));
    backend.prime().await;
    let server = AliceMcp::new(Backend::Remote(backend));
    let running = server.serve(rmcp::transport::stdio()).await?;
    running.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::ServiceOptions;
    use alice_core::embed::{Embedder, FakeEmbedder};
    use rmcp::model::CallToolRequestParams;
    use rmcp::transport::streamable_http_client::{
        StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
    };

    /// Read guard A1: every registered tool and resource says what it gives a chat
    /// (`gate::MCP_TOOLS`, `gate::MCP_RESOURCES`); a new one fails here until it is mapped,
    /// and a mapped one that is gone fails too.
    #[test]
    fn every_tool_and_resource_has_a_read_log_mapping() {
        use crate::gate::{MCP_RESOURCES, MCP_TOOLS};
        let mapped: std::collections::BTreeSet<&str> = MCP_TOOLS.iter().map(|(n, _)| *n).collect();
        let registered: std::collections::BTreeSet<String> = (AliceMcp::tool_router()
            + AliceMcp::admin_tool_router())
        .list_all()
        .into_iter()
        .map(|t| t.name.to_string())
        .collect();
        for name in &registered {
            assert!(
                mapped.contains(name.as_str()),
                "MCP tool `{name}` has no entry in gate::MCP_TOOLS: say which path (P1-P10) it gives a chat, or None"
            );
        }
        for name in &mapped {
            assert!(
                registered.contains(*name),
                "gate::MCP_TOOLS names `{name}`, no such tool"
            );
        }
        // The mempalace_* tools are all P10 (`Service::compat_call_for`).
        for t in crate::compat_schema::tools() {
            assert!(is_compat_name(&t.name), "{}", t.name);
        }
        // Every resource URI the server answers is mapped (P11 channel).
        let src = include_str!("mcp.rs");
        let src = &src[..src.find("#[cfg(test)]\nmod tests").unwrap()];
        let mut uris = std::collections::BTreeSet::new();
        for part in src.split("\"memory://").skip(1) {
            let uri = format!("memory://{}", part.split('"').next().unwrap());
            uris.insert(uri);
        }
        assert!(
            uris.contains("memory://context") && uris.contains("memory://m/"),
            "{uris:?}"
        );
        for uri in &uris {
            assert!(
                MCP_RESOURCES.iter().any(|(u, _)| u == uri),
                "resource `{uri}` has no entry in gate::MCP_RESOURCES"
            );
        }
    }

    /// Review finding m-3: over Streamable HTTP too, a read-only database queues `remember`
    /// in the spool (as the JSON API and the stdio shim do), and the reply says why.
    #[tokio::test(flavor = "multi_thread")]
    async fn http_mcp_remember_is_spooled_while_read_only() {
        crate::install_tls();
        let d = tempfile::tempdir().unwrap();
        let home = AliceHome::new(d.path().to_path_buf());
        let svc = Service::start(
            home.clone(),
            &|| Ok(Arc::new(FakeEmbedder::new(384)) as Arc<dyn Embedder>),
            ServiceOptions::default(),
        )
        .unwrap();
        svc.force_read_only("the disk is full");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "k".repeat(64);
        let app = crate::http::router(svc, token.clone(), port, CancellationToken::new());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let cfg =
            StreamableHttpClientTransportConfig::with_uri(format!("http://127.0.0.1:{port}/mcp"))
                .auth_header(token);
        let client = ().serve(StreamableHttpClientTransport::from_config(cfg)).await.unwrap();
        let mut args = serde_json::Map::new();
        args.insert("content".into(), "kept while read-only".into());
        let r = client
            .call_tool(CallToolRequestParams::new("remember").with_arguments(args))
            .await
            .unwrap();
        let text = r
            .content
            .first()
            .and_then(|c| c.as_text())
            .map(|t| t.text.clone())
            .unwrap_or_default();
        assert_ne!(r.is_error, Some(true), "{text}");
        assert!(text.starts_with("Queued: "), "{text}");
        assert!(
            text.contains("read-only") && text.contains("the disk is full"),
            "{text}"
        );
        assert!(!text.contains("starting"), "{text}");
        assert_eq!(crate::spool::pending_count(&home.spool_dir()), 1);
        client.cancel().await.unwrap();
    }
}
