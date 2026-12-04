//! Session labels and bounds (Alula design `alice-core` §1.6 items 2 and 3, task AL-2): what a
//! launcher declares about one agent session, and Alice applies and enforces for it.
//!
//! | What | HTTP / MCP header | Environment (stdio `alice mcp`, `alice hook`, the CLI) |
//! |---|---|---|
//! | session | `X-Alice-Session` | `ALICE_SESSION` (else `ALICE_AUDIENCE_SESSION`) |
//! | topics | `X-Alice-Topics` (comma-separated) | `ALICE_TOPICS` |
//! | read scope | `X-Alice-Read-Scope` (`project`, `project+global`, `all`) | `ALICE_READ_SCOPE` |
//! | writes | `X-Alice-Write` (`private`, `none`) | `ALICE_WRITE` |
//! | sharing | `X-Alice-Share` (`deny`, `allow`) | `ALICE_SHARE` |
//!
//! Nothing declared: nothing changes. A declaration only tightens:
//!
//! * A bound that is present but empty, unknown or unreadable is read as its strictest value
//!   (`project`, `none`, `deny`); a header sent more than once counts as its strictest value.
//! * Topics sent more than once are all applied. A topic that is not a short name
//!   ([`super::declared`]) is a fault: every write of the session is refused until the launcher
//!   fixes it, since a label that silently does not apply is worse than a refused write.
//! * The session and the topics are put on every memory the session writes. The agent cannot
//!   leave them out and cannot forge them: a topic it sends in the namespace of a declared one
//!   (`alula:bot:coder` reserves `alula-…`, as topics are stored as slugs) is dropped.
//!
//! The declaration comes from whoever launched the agent (the environment of `alice mcp`, the
//! headers of its MCP connection); the agent's tool arguments never change it. Like the rest of
//! the audience it is not proof of anything: a program that holds the daemon's token and calls
//! the HTTP API without the headers is not bound.

use alice_core::api::SessionDeclared;
use alice_core::error::{AliceError, Result};
use alice_core::model::limits;
use alice_core::normalize::normalize_topic;
use alice_core::store::session_bounds::SessionBounds;

pub const TOPICS_HEADER: &str = "x-alice-topics";
pub const READ_SCOPE_HEADER: &str = "x-alice-read-scope";
pub const WRITE_HEADER: &str = "x-alice-write";
pub const SHARE_HEADER: &str = "x-alice-share";

/// The session a launch declares for its writes (wins over `ALICE_AUDIENCE_SESSION`).
pub const SESSION_LABEL_ENV: &str = "ALICE_SESSION";
pub const TOPICS_ENV: &str = "ALICE_TOPICS";
pub const READ_SCOPE_ENV: &str = "ALICE_READ_SCOPE";
pub const WRITE_ENV: &str = "ALICE_WRITE";
pub const SHARE_ENV: &str = "ALICE_SHARE";
/// The label and bound variables (not settings: `alice config` and `doctor` leave them alone).
pub const BOUNDS_ENV: [&str; 5] = [
    SESSION_LABEL_ENV,
    TOPICS_ENV,
    READ_SCOPE_ENV,
    WRITE_ENV,
    SHARE_ENV,
];

/// The capability `ping` advertises: a launcher checks it before it relies on the bounds.
pub const SCOPE_CAPABILITY: &str = "session-scope";
/// A session declares at most this many topics.
pub const MAX_SESSION_TOPICS: usize = 8;
/// What `headers()` sends for topics that could not be read: not a valid topic, so the daemon
/// finds the same fault.
const FAULT_MARK: &str = "!";

/// The variable `name` of this process's environment, for a label or a bound. One that is set
/// but is not text is still declared: it is read as text that no known value and no name
/// matches, so it counts as the strictest (an unset variable alone declares nothing).
pub fn env_text(name: &str) -> Option<String> {
    std::env::var_os(name).map(|v| v.to_string_lossy().into_owned())
}

/// Which projects a session may read. Ordered: a later one is stricter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum ReadScope {
    /// Every project (also when nothing is declared).
    #[default]
    All,
    /// The project the session works in and the general memory (project `global`).
    ProjectGlobal,
    /// Only the project the session works in.
    Project,
}

impl ReadScope {
    pub fn as_str(self) -> &'static str {
        match self {
            ReadScope::All => "all",
            ReadScope::ProjectGlobal => "project+global",
            ReadScope::Project => "project",
        }
    }

    /// A declared scope; anything unknown (an empty value too) is the strictest.
    ///
    /// ```
    /// use alice_daemon::gate::ReadScope;
    /// assert_eq!(ReadScope::parse("all"), ReadScope::All);
    /// assert_eq!(ReadScope::parse(" Project+Global "), ReadScope::ProjectGlobal);
    /// assert_eq!(ReadScope::parse("project"), ReadScope::Project);
    /// assert_eq!(ReadScope::parse(""), ReadScope::Project);
    /// assert_eq!(ReadScope::parse("everything"), ReadScope::Project);
    /// ```
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "all" => ReadScope::All,
            "project+global" => ReadScope::ProjectGlobal,
            _ => ReadScope::Project,
        }
    }
}

/// Where a session's writes may go. Ordered: a later one is stricter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum WriteScope {
    /// As without a declaration: this person's store, and the team's with `shared: true`.
    #[default]
    Any,
    /// This person's store only.
    Private,
    /// Nowhere: the session writes nothing.
    Nothing,
}

impl WriteScope {
    pub fn as_str(self) -> &'static str {
        match self {
            WriteScope::Any => "any",
            WriteScope::Private => "private",
            WriteScope::Nothing => "none",
        }
    }

    /// A value as [`Bounds::to_stored`] keeps it: `any` is read back, anything unknown is
    /// `none`.
    fn from_stored(s: &str) -> Self {
        match s {
            "any" => WriteScope::Any,
            other => Self::parse(other),
        }
    }

    /// A declared value; anything unknown (an empty value too) is `none`. There is no value
    /// that loosens: only an absent declaration is [`WriteScope::Any`].
    ///
    /// ```
    /// use alice_daemon::gate::WriteScope;
    /// assert_eq!(WriteScope::parse("private"), WriteScope::Private);
    /// assert_eq!(WriteScope::parse("none"), WriteScope::Nothing);
    /// assert_eq!(WriteScope::parse(""), WriteScope::Nothing);
    /// assert_eq!(WriteScope::parse("any"), WriteScope::Nothing);
    /// ```
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "private" => WriteScope::Private,
            _ => WriteScope::Nothing,
        }
    }
}

/// Whether a session may write to the shared team memory. Ordered: a later one is stricter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Share {
    #[default]
    Allow,
    Deny,
}

impl Share {
    pub fn as_str(self) -> &'static str {
        match self {
            Share::Allow => "allow",
            Share::Deny => "deny",
        }
    }

    /// A declared value; anything but `allow` (an empty value too) is `deny`.
    ///
    /// ```
    /// use alice_daemon::gate::Share;
    /// assert_eq!(Share::parse("allow"), Share::Allow);
    /// assert_eq!(Share::parse("deny"), Share::Deny);
    /// assert_eq!(Share::parse(""), Share::Deny);
    /// assert_eq!(Share::parse("yes"), Share::Deny);
    /// ```
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "allow" => Share::Allow,
            _ => Share::Deny,
        }
    }
}

/// What a launch declares for one session besides who reads (see the module).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Bounds {
    pub read: ReadScope,
    pub write: WriteScope,
    pub share: Share,
    /// The session's topics as declared (each a [`super::declared`] name), in order, no repeats.
    pub topics: Vec<String>,
    /// Why the declared topics cannot be applied; every write of the session is refused.
    pub fault: Option<String>,
}

/// The strictest of the values a bound was declared with; `None` when it was not declared.
fn strictest<T: Ord>(
    values: impl Iterator<Item = Option<String>>,
    parse: fn(&str) -> T,
) -> Option<T>
where
    T: Copy,
{
    values
        // A value that cannot be read as text is unknown: the strictest (parse of "" is).
        .map(|v| parse(v.as_deref().unwrap_or("")))
        .max()
}

impl Bounds {
    /// What a request's headers declare. Every value of a header sent more than once counts.
    pub fn from_headers(h: &axum::http::HeaderMap) -> Self {
        let all = |name: &'static str| {
            h.get_all(name)
                .iter()
                .map(|v| v.to_str().ok().map(str::to_string))
        };
        let mut out = Self {
            read: strictest(all(READ_SCOPE_HEADER), ReadScope::parse).unwrap_or_default(),
            write: strictest(all(WRITE_HEADER), WriteScope::parse).unwrap_or_default(),
            share: strictest(all(SHARE_HEADER), Share::parse).unwrap_or_default(),
            ..Self::default()
        };
        for v in all(TOPICS_HEADER) {
            match v {
                Some(v) => out.add_topics(&v, "the X-Alice-Topics header"),
                None => out.fault("the X-Alice-Topics header", "is not text"),
            }
        }
        out
    }

    /// What the variables read by `var` declare.
    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Self {
        let mut out = Self {
            read: strictest(var(READ_SCOPE_ENV).map(Some).into_iter(), ReadScope::parse)
                .unwrap_or_default(),
            write: strictest(var(WRITE_ENV).map(Some).into_iter(), WriteScope::parse)
                .unwrap_or_default(),
            share: strictest(var(SHARE_ENV).map(Some).into_iter(), Share::parse)
                .unwrap_or_default(),
            ..Self::default()
        };
        if let Some(v) = var(TOPICS_ENV) {
            out.add_topics(&v, "ALICE_TOPICS");
        }
        out
    }

    fn fault(&mut self, from: &str, why: &str) {
        // The first fault is the one reported; the value itself is never repeated.
        self.fault.get_or_insert_with(|| {
            format!(
                "the session's topics ({from}) {why}: nothing is written for this session until its launcher declares at most {MAX_SESSION_TOPICS} comma-separated short names (letters, digits and . _ : # % + -)"
            )
        });
    }

    /// Adds the comma-separated topics of one declared value.
    fn add_topics(&mut self, value: &str, from: &str) {
        for raw in value.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            let ok = super::declared(raw).filter(|t| normalize_topic(t).is_some());
            let Some(t) = ok else {
                self.fault(from, "hold a value that is not a short name");
                continue;
            };
            if self.topics.contains(&t) {
                continue;
            }
            if self.topics.len() >= MAX_SESSION_TOPICS {
                self.fault(from, "are too many");
                continue;
            }
            self.topics.push(t);
        }
    }

    /// What a hook's notice says its session's launcher declared ([`SessionDeclared`]), read
    /// as the environment it was taken from is.
    pub fn from_declared(d: &SessionDeclared) -> Self {
        Self::from_vars(|k| match k {
            TOPICS_ENV => d.topics.clone(),
            READ_SCOPE_ENV => d.read_scope.clone(),
            WRITE_ENV => d.write.clone(),
            SHARE_ENV => d.share.clone(),
            _ => None,
        })
    }

    /// What the variables read by `var` declare, as a hook's notice carries it; `None` when
    /// none of them is set.
    pub fn declared_vars(var: impl Fn(&str) -> Option<String>) -> Option<SessionDeclared> {
        let d = SessionDeclared {
            session: var(SESSION_LABEL_ENV),
            topics: var(TOPICS_ENV),
            read_scope: var(READ_SCOPE_ENV),
            write: var(WRITE_ENV),
            share: var(SHARE_ENV),
        };
        (d != SessionDeclared::default()).then_some(d)
    }

    /// Whether the launcher declared anything: a bound, labels, or labels that cannot be
    /// applied.
    pub fn declared(&self) -> bool {
        self.bounded() || self.labelled()
    }

    /// Both declarations of one session together: each bound at its strictest, the topics of
    /// both (these first, as many as a session may declare), a fault of either.
    pub fn tightened(&self, other: &Bounds) -> Bounds {
        let mut topics = self.topics.clone();
        for t in &other.topics {
            if topics.len() < MAX_SESSION_TOPICS && !topics.contains(t) {
                topics.push(t.clone());
            }
        }
        Bounds {
            read: self.read.max(other.read),
            write: self.write.max(other.write),
            share: self.share.max(other.share),
            topics,
            fault: self.fault.clone().or_else(|| other.fault.clone()),
        }
    }

    /// The declaration as it is kept for a captured session
    /// ([`alice_core::store::session_bounds`]), with the session its launcher named. Labels
    /// that cannot be applied are kept as a session that writes nothing: what Alice writes
    /// for it later would lack them.
    pub fn to_stored(&self, label: Option<String>) -> SessionBounds {
        let write = match self.fault {
            Some(_) => WriteScope::Nothing,
            None => self.write,
        };
        SessionBounds {
            label,
            topics: self.topics.clone(),
            read_scope: self.read.as_str().to_string(),
            write_scope: write.as_str().to_string(),
            share: self.share.as_str().to_string(),
        }
    }

    /// The declaration kept for a captured session; no row is no declaration. A value this
    /// build does not know is the strictest, and a topic that is not a name is a fault.
    pub fn from_stored(row: Option<&SessionBounds>) -> Self {
        let Some(row) = row else {
            return Self::default();
        };
        let mut out = Self {
            read: ReadScope::parse(&row.read_scope),
            write: WriteScope::from_stored(&row.write_scope),
            share: Share::parse(&row.share),
            ..Self::default()
        };
        out.add_topics(&row.topics.join(","), "as they were recorded");
        out
    }

    /// Whether any bound is declared (labels alone do not bound a session).
    pub fn bounded(&self) -> bool {
        self.read != ReadScope::All || self.write != WriteScope::Any || self.share == Share::Deny
    }

    /// Whether the session's reads are limited to its project.
    pub fn reads_bounded(&self) -> bool {
        self.read != ReadScope::All
    }

    /// Whether the session declares labels (or tried to).
    pub fn labelled(&self) -> bool {
        !self.topics.is_empty() || self.fault.is_some()
    }

    /// The headers that declare these bounds to a daemon.
    pub fn headers(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if self.read != ReadScope::All {
            out.push((READ_SCOPE_HEADER, self.read.as_str().to_string()));
        }
        if self.write != WriteScope::Any {
            out.push((WRITE_HEADER, self.write.as_str().to_string()));
        }
        if self.share != Share::Allow {
            out.push((SHARE_HEADER, self.share.as_str().to_string()));
        }
        if self.fault.is_some() {
            out.push((TOPICS_HEADER, FAULT_MARK.to_string()));
        } else if !self.topics.is_empty() {
            out.push((TOPICS_HEADER, self.topics.join(",")));
        }
        out
    }

    /// Refuses a write (`what`: "remember", "update_memory", …) the session may not make at
    /// all: it writes nothing, or its labels cannot be applied.
    pub fn check_write(&self, what: &str) -> Result<()> {
        if self.write == WriteScope::Nothing {
            return Err(AliceError::invalid(format!(
                "this session may not write to Alice (its launcher declared X-Alice-Write / ALICE_WRITE = none, or a value Alice does not know): {what} was refused and nothing was saved"
            )));
        }
        match &self.fault {
            Some(why) => Err(AliceError::invalid(format!("{what} was refused: {why}"))),
            None => Ok(()),
        }
    }

    /// Whether the session may write to the shared team memory.
    pub fn may_share(&self) -> bool {
        self.write == WriteScope::Any && self.share == Share::Allow
    }

    /// Refuses a write to the shared team memory the session may not make.
    pub fn check_shared(&self, what: &str) -> Result<()> {
        if self.may_share() {
            return Ok(());
        }
        Err(AliceError::invalid(format!(
            "this session may not write to the shared team memory (its launcher declared X-Alice-Share / ALICE_SHARE = deny, or X-Alice-Write / ALICE_WRITE = private): {what} was refused and nothing was shared. Save it without `shared`, and let the user share it"
        )))
    }

    /// The declared topics as they are stored (slugs), in order.
    pub fn stored_topics(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for t in self.topics.iter().filter_map(|t| normalize_topic(t)) {
            if !out.contains(&t) {
                out.push(t);
            }
        }
        out
    }

    /// Whether a topic (as the agent sent it) falls in the namespace the session's labels
    /// reserve: a declared topic itself, or one that shares a declared topic's part before its
    /// first `:` (`alula:bot:coder` reserves `alula` and `alula-…`).
    pub fn reserves(&self, topic: &str) -> bool {
        let Some(t) = normalize_topic(topic) else {
            return false;
        };
        self.topics.iter().any(|d| {
            if normalize_topic(d).as_deref() == Some(t.as_str()) {
                return true;
            }
            let Some((ns, _)) = d.split_once(':') else {
                return false;
            };
            match normalize_topic(ns) {
                Some(ns) => t == ns || t.starts_with(&format!("{ns}-")),
                None => false,
            }
        })
    }

    /// The topics of a memory the session writes: the session's own first, then the agent's
    /// that are outside the reserved namespace, as many as fit the limit.
    pub fn stamp_topics(&self, sent: &[String]) -> Vec<String> {
        if self.topics.is_empty() {
            return sent.to_vec();
        }
        let mut out = self.stored_topics();
        for t in sent {
            if out.len() >= limits::MAX_TOPICS {
                break;
            }
            if !self.reserves(t) && !out.contains(t) {
                out.push(t.clone());
            }
        }
        out
    }

    /// The topics an edit by the session leaves on a memory that had `stored`: what the agent
    /// sent outside the reserved namespace, and the reserved ones the memory had (the agent can
    /// neither add nor remove a label).
    pub fn edit_topics(&self, sent: &[String], stored: &[String]) -> Vec<String> {
        if self.topics.is_empty() {
            return sent.to_vec();
        }
        let mut out: Vec<String> = stored
            .iter()
            .filter(|t| self.reserves(t))
            .cloned()
            .collect();
        for t in sent {
            if out.len() >= limits::MAX_TOPICS {
                break;
            }
            if !self.reserves(t) && !out.contains(t) {
                out.push(t.clone());
            }
        }
        out
    }
}

/// The projects a session with bounded reads may see: the one it works in, and `global` when
/// its scope says so. Compared by slug (what an answer's items carry) and by id (what a query
/// filters on).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reach {
    /// The slug of the project the session works in.
    pub home: String,
    /// Its id, when the store holds it.
    pub home_id: Option<String>,
    /// Whether the general memory (project `global`) is in reach.
    pub global: bool,
}

/// The slug of the general memory.
pub const GLOBAL_SLUG: &str = "global";

impl Reach {
    /// Whether an item of the project `slug` is in reach. An item whose project is unknown
    /// (an empty slug) never is.
    pub fn allows(&self, slug: &str) -> bool {
        !slug.is_empty() && (slug == self.home || (self.global && slug == GLOBAL_SLUG))
    }

    /// Whether a project the agent named is in reach, by the name as it sent it: checked before
    /// the name is looked up, so the answer is the same for a project that exists and one that
    /// does not.
    pub fn allows_named(&self, named: &str) -> bool {
        self.allows(&alice_core::normalize::slugify(named))
    }

    /// The ids of the stored projects in reach.
    pub fn ids(&self) -> Vec<String> {
        let mut out: Vec<String> = self.home_id.iter().cloned().collect();
        let global = alice_core::store::projects::GLOBAL_ID.to_string();
        if (self.global || self.home == GLOBAL_SLUG) && !out.contains(&global) {
            out.push(global);
        }
        out
    }

    /// The refusal for a project outside the reach. It names what is in reach, never whether
    /// the other project exists.
    pub fn refusal(&self, what: &str) -> AliceError {
        let also = if self.global && self.home != GLOBAL_SLUG {
            " and the general memory (project \"global\")"
        } else {
            ""
        };
        AliceError::invalid(format!(
            "this session reads and writes only project \"{}\"{also} (its launcher declared X-Alice-Read-Scope / ALICE_READ_SCOPE): {what} names a project outside that. Omit `project`",
            self.home
        ))
    }
}

/// The refusal of a call a bounded session cannot make at all (it spans every project, or it
/// changes what other sessions see).
pub fn refuse_bounded(bounds: &Bounds, what: &str) -> Result<()> {
    if !bounds.bounded() {
        return Ok(());
    }
    Err(AliceError::invalid(format!(
        "{what} is not available to this session: its launcher bounded it (X-Alice-Read-Scope, X-Alice-Write or X-Alice-Share; ALICE_READ_SCOPE, ALICE_WRITE or ALICE_SHARE), and a bounded session has recall, context, get_memory, query_facts, remember, update_memory and assert_fact only"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, HeaderValue};

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(*k, HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn nothing_declared_bounds_nothing() {
        for b in [
            Bounds::from_headers(&HeaderMap::new()),
            Bounds::from_vars(|_| None),
        ] {
            assert_eq!(b, Bounds::default());
            assert!(!b.bounded() && !b.reads_bounded() && !b.labelled() && b.may_share());
            assert!(b.headers().is_empty());
            assert!(b.check_write("remember").is_ok() && b.check_shared("remember").is_ok());
            let sent = vec!["alula-bot-x".to_string(), "b".to_string()];
            assert_eq!(b.stamp_topics(&sent), sent, "topics are left alone");
            assert_eq!(b.edit_topics(&sent, &["z".to_string()]), sent);
        }
    }

    #[test]
    fn an_empty_or_unknown_bound_is_the_strictest() {
        for v in ["", " ", "ALL-OF-IT", "project,all", "*"] {
            let b = Bounds::from_headers(&headers(&[
                (READ_SCOPE_HEADER, v),
                (WRITE_HEADER, v),
                (SHARE_HEADER, v),
            ]));
            assert_eq!(
                (b.read, b.write, b.share),
                (ReadScope::Project, WriteScope::Nothing, Share::Deny),
                "{v:?}"
            );
            let e = Bounds::from_vars(|k| {
                [READ_SCOPE_ENV, WRITE_ENV, SHARE_ENV]
                    .contains(&k)
                    .then(|| v.to_string())
            });
            assert_eq!(
                (e.read, e.write, e.share),
                (ReadScope::Project, WriteScope::Nothing, Share::Deny),
                "{v:?}"
            );
        }
        // Bytes that are not text are unknown too.
        let mut h = HeaderMap::new();
        h.insert(
            READ_SCOPE_HEADER,
            HeaderValue::from_bytes(b"\xffall").unwrap(),
        );
        assert_eq!(Bounds::from_headers(&h).read, ReadScope::Project);
    }

    #[test]
    fn a_header_sent_twice_counts_as_its_strictest_value() {
        for pair in [["all", "project"], ["project", "all"]] {
            let b = Bounds::from_headers(&headers(&[
                (READ_SCOPE_HEADER, pair[0]),
                (READ_SCOPE_HEADER, pair[1]),
            ]));
            assert_eq!(b.read, ReadScope::Project, "{pair:?}");
        }
        let b = Bounds::from_headers(&headers(&[
            (READ_SCOPE_HEADER, "all"),
            (READ_SCOPE_HEADER, "project+global"),
            (WRITE_HEADER, "private"),
            (WRITE_HEADER, "none"),
            (SHARE_HEADER, "allow"),
            (SHARE_HEADER, "deny"),
            (SHARE_HEADER, "allow"),
        ]));
        assert_eq!(
            (b.read, b.write, b.share),
            (ReadScope::ProjectGlobal, WriteScope::Nothing, Share::Deny)
        );
        // An empty repeat does not loosen either.
        let b = Bounds::from_headers(&headers(&[
            (READ_SCOPE_HEADER, "all"),
            (READ_SCOPE_HEADER, ""),
        ]));
        assert_eq!(b.read, ReadScope::Project);
    }

    #[test]
    fn bounds_travel_as_headers_and_come_back_the_same() {
        let vars = |k: &str| match k {
            READ_SCOPE_ENV => Some("project+global".to_string()),
            WRITE_ENV => Some("private".to_string()),
            SHARE_ENV => Some("deny".to_string()),
            TOPICS_ENV => Some("alula:bot:coder, alula:pane:179".to_string()),
            _ => None,
        };
        let b = Bounds::from_vars(vars);
        assert!(b.bounded() && b.reads_bounded() && b.labelled() && !b.may_share());
        let sent = b.headers();
        let pairs: Vec<(&'static str, &str)> = sent.iter().map(|(k, v)| (*k, v.as_str())).collect();
        assert_eq!(Bounds::from_headers(&headers(&pairs)), b);
        // A fault travels too: the daemon refuses the writes as `alice mcp` does.
        let bad = Bounds::from_vars(|k| (k == TOPICS_ENV).then(|| "ok, not a name".to_string()));
        assert!(bad.fault.is_some());
        let sent = bad.headers();
        let pairs: Vec<(&'static str, &str)> = sent.iter().map(|(k, v)| (*k, v.as_str())).collect();
        assert!(Bounds::from_headers(&headers(&pairs)).fault.is_some());
    }

    #[test]
    fn topics_are_joined_deduplicated_and_checked() {
        let b = Bounds::from_headers(&headers(&[
            (TOPICS_HEADER, "alula:bot:coder,alula:pane:7"),
            (TOPICS_HEADER, " alula:bot:coder , team-x ,, "),
        ]));
        assert_eq!(b.topics, ["alula:bot:coder", "alula:pane:7", "team-x"]);
        assert_eq!(b.fault, None);
        assert_eq!(
            b.stored_topics(),
            ["alula-bot-coder", "alula-pane-7", "team-x"]
        );
        // Empty: no topics, no fault.
        let e = Bounds::from_headers(&headers(&[(TOPICS_HEADER, ""), (TOPICS_HEADER, " , ")]));
        assert!(e.topics.is_empty() && e.fault.is_none() && !e.labelled());
        // Not a short name, a credential, too long, too many: a fault, and writes are refused.
        let many = (0..=MAX_SESSION_TOPICS)
            .map(|i| format!("t{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let long = "x".repeat(65);
        for bad in [
            "two words",
            "https://x.example/a",
            "sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "---",
            long.as_str(),
            many.as_str(),
        ] {
            let b = Bounds::from_headers(&headers(&[(TOPICS_HEADER, bad)]));
            let why = b.fault.clone().unwrap_or_else(|| panic!("{bad}: no fault"));
            assert!(!why.contains(bad), "the value is not repeated: {why}");
            let e = b.check_write("remember").unwrap_err().to_string();
            assert!(e.contains("remember was refused"), "{e}");
        }
    }

    #[test]
    fn write_and_share_checks() {
        let none = Bounds {
            write: WriteScope::Nothing,
            ..Bounds::default()
        };
        assert!(none.check_write("remember").is_err());
        let private = Bounds {
            write: WriteScope::Private,
            ..Bounds::default()
        };
        assert!(private.check_write("remember").is_ok());
        assert!(private.check_shared("remember").is_err());
        let deny = Bounds {
            share: Share::Deny,
            ..Bounds::default()
        };
        assert!(deny.bounded());
        assert!(deny.check_write("remember").is_ok());
        assert!(deny.check_shared("remember").is_err());
    }

    #[test]
    fn labels_are_added_and_the_agent_cannot_forge_or_remove_them() {
        let b = Bounds::from_vars(|k| {
            (k == TOPICS_ENV).then(|| "alula:bot:coder,alula:pane:7,team-x".to_string())
        });
        let sent: Vec<String> = [
            "rate-limit",
            "alula:bot:reviewer",
            "Alula Bot Reviewer",
            "alula-task-t-9",
            "alula",
            "team-x",
            "team-xy",
            "alulab",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            b.stamp_topics(&sent),
            [
                "alula-bot-coder",
                "alula-pane-7",
                "team-x",
                "rate-limit",
                "team-xy",
                "alulab"
            ]
        );
        // An edit keeps the labels the memory had and takes none from the agent.
        let stored: Vec<String> = ["alula-bot-debugger", "alula-task-t-3", "old"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            b.edit_topics(&sent, &stored),
            [
                "alula-bot-debugger",
                "alula-task-t-3",
                "rate-limit",
                "team-xy",
                "alulab"
            ]
        );
        // The limit: the session's topics stay, the agent's are cut.
        let lots: Vec<String> = (0..limits::MAX_TOPICS).map(|i| format!("t{i}")).collect();
        let out = b.stamp_topics(&lots);
        assert_eq!(out.len(), limits::MAX_TOPICS);
        assert_eq!(&out[..3], ["alula-bot-coder", "alula-pane-7", "team-x"]);
    }

    #[test]
    fn reach_allows_the_home_project_and_global_only_when_declared() {
        let r = Reach {
            home: "app".into(),
            home_id: Some("P1".into()),
            global: false,
        };
        assert!(r.allows("app") && !r.allows("global") && !r.allows("other") && !r.allows(""));
        assert!(r.allows_named(" App ") && !r.allows_named("other") && !r.allows_named(""));
        assert_eq!(r.ids(), ["P1"]);
        let g = Reach {
            global: true,
            ..r.clone()
        };
        assert!(g.allows("global") && g.allows_named("Global") && !g.allows("other"));
        assert_eq!(g.ids(), ["P1", alice_core::store::projects::GLOBAL_ID]);
        // A project the store never saw: nothing of its own, global only when declared.
        let unstored = Reach {
            home_id: None,
            ..r.clone()
        };
        assert!(unstored.ids().is_empty());
        // A session that works in no project works in `global`.
        let home_global = Reach {
            home: "global".into(),
            home_id: Some(alice_core::store::projects::GLOBAL_ID.into()),
            global: false,
        };
        assert!(home_global.allows("global") && !home_global.allows("app"));
        assert_eq!(home_global.ids(), [alice_core::store::projects::GLOBAL_ID]);
        let e = g.refusal("recall").to_string();
        assert!(
            e.contains("\"app\"") && e.contains("global") && !e.contains("other"),
            "{e}"
        );
    }

    #[test]
    fn a_declaration_is_kept_and_read_back_and_only_tightens() {
        // Nothing kept: nothing declared.
        assert_eq!(Bounds::from_stored(None), Bounds::default());
        let none = Bounds::default().to_stored(None);
        assert_eq!(
            (
                none.read_scope.as_str(),
                none.write_scope.as_str(),
                none.share.as_str()
            ),
            ("all", "any", "allow")
        );
        assert_eq!(Bounds::from_stored(Some(&none)), Bounds::default());
        let b = Bounds::from_declared(&SessionDeclared {
            session: Some("pane-7".into()),
            topics: Some("alula:bot:coder,alula:pane:7".into()),
            read_scope: Some("project+global".into()),
            write: Some("private".into()),
            share: Some("deny".into()),
        });
        assert!(b.declared() && b.fault.is_none());
        let kept = b.to_stored(Some("pane-7".into()));
        assert_eq!(kept.label.as_deref(), Some("pane-7"));
        assert_eq!(Bounds::from_stored(Some(&kept)), b);
        // A value another build wrote and this one does not know: the strictest.
        let odd = SessionBounds {
            read_scope: "galaxy".into(),
            write_scope: "everywhere".into(),
            share: "maybe".into(),
            ..kept.clone()
        };
        let read = Bounds::from_stored(Some(&odd));
        assert_eq!(
            (read.read, read.write, read.share),
            (ReadScope::Project, WriteScope::Nothing, Share::Deny)
        );
        // Labels that cannot be applied are kept as a session that writes nothing.
        let faulty = Bounds::from_declared(&SessionDeclared {
            topics: Some("not a name".into()),
            ..Default::default()
        });
        assert!(faulty.declared());
        let kept = faulty.to_stored(None);
        assert_eq!(kept.write_scope, "none");
        assert!(Bounds::from_stored(Some(&kept)).check_write("x").is_err());
        // Two declarations of one session: the strictest of each, the topics of both.
        let later = Bounds {
            read: ReadScope::All,
            write: WriteScope::Nothing,
            share: Share::Allow,
            topics: vec!["alula:pane:9".into(), "alula:bot:coder".into()],
            fault: None,
        };
        for both in [b.tightened(&later), later.tightened(&b)] {
            assert_eq!(
                (both.read, both.write, both.share),
                (ReadScope::ProjectGlobal, WriteScope::Nothing, Share::Deny)
            );
            assert_eq!(both.topics.len(), 3, "{:?}", both.topics);
        }
        assert_eq!(
            b.tightened(&Bounds::default()),
            b,
            "nothing declared loosens nothing"
        );
        assert_eq!(
            b.tightened(&later).topics,
            ["alula:bot:coder", "alula:pane:7", "alula:pane:9"]
        );
        // The topics of both stay within what one session may declare.
        let many = Bounds {
            topics: (0..MAX_SESSION_TOPICS).map(|i| format!("t{i}")).collect(),
            ..Bounds::default()
        };
        assert_eq!(many.tightened(&b).topics, many.topics);
    }

    #[test]
    fn a_notice_carries_what_the_environment_declares() {
        assert_eq!(Bounds::declared_vars(|_| None), None);
        // Variables that are not labels or bounds are not a declaration.
        assert_eq!(
            Bounds::declared_vars(|k| (k == "ALICE_AUDIENCE_SESSION").then(|| "s".to_string())),
            None
        );
        let d = Bounds::declared_vars(|k| match k {
            SESSION_LABEL_ENV => Some("pane-7".into()),
            WRITE_ENV => Some(String::new()),
            _ => None,
        })
        .unwrap();
        assert_eq!(d.session.as_deref(), Some("pane-7"));
        assert_eq!(d.write.as_deref(), Some(""), "set and empty is declared");
        assert_eq!(Bounds::from_declared(&d).write, WriteScope::Nothing);
        assert_eq!(
            Bounds::from_declared(&SessionDeclared::default()),
            Bounds::default()
        );
    }

    #[test]
    fn only_a_bounded_session_is_refused_the_wide_calls() {
        assert!(refuse_bounded(&Bounds::default(), "stats").is_ok());
        let labelled = Bounds::from_vars(|k| (k == TOPICS_ENV).then(|| "a:b".to_string()));
        assert!(refuse_bounded(&labelled, "stats").is_ok());
        for b in [
            Bounds {
                read: ReadScope::ProjectGlobal,
                ..Bounds::default()
            },
            Bounds {
                write: WriteScope::Private,
                ..Bounds::default()
            },
            Bounds {
                share: Share::Deny,
                ..Bounds::default()
            },
        ] {
            let e = refuse_bounded(&b, "stats").unwrap_err().to_string();
            assert!(e.starts_with("stats is not available"), "{e}");
        }
    }
}
