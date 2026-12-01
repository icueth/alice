//! Read guard A2 (design `alice-read-guard` §2.1, §2.2, §2.6, §2.7, §2.10, §2.13): the gate
//! every answer passes on its way to a reader, and [`Released`], the only thing a responder
//! (MCP tool or resource, HTTP route, hook, `mempalace_*`, the CLI) accepts.
//!
//! ## How a read path is forced through the gate
//!
//! What the types enforce:
//! * Outside this crate nothing can make a [`Released<T>`]: its field is private, and
//!   [`Guard::release`], [`Guard::internal`] and [`Released::map`] are `pub(crate)`. Inside the
//!   crate one is made by a [`Guard`] (built per call from the reader's [`Audience`], the chat's
//!   project and the marks loaded for the call), or by [`released_by_daemon`] for an answer a
//!   daemon released already (`alice mcp` on stdio, the CLI's `DaemonClient`).
//! * Every `Service::*_for` read takes `&Audience` and returns `Released<…>`, and the responders'
//!   helpers that send stored content (`mcp::reply`, `http::Gated`, the CLI's client calls) take
//!   `Released<…>`.
//!
//! What the types do not enforce, and the tests do:
//! * The ungated reads (`Service::recall`, `get`, `facts`, `context`, …) stay `pub` (tests and
//!   `alice bench` use them), and `mcp::json`/`text` and axum's `Json` take any value. So a new
//!   responder could call one and send it. `responders_call_only_gated_reads`
//!   (`tests/read_guard_a2.rs`) scans the responders for such calls and fails on one that is not
//!   gated or listed with why.
//! * The tool, resource, route and command lists (`MCP_TOOLS`, `MCP_RESOURCES`, `HTTP_ROUTES`,
//!   `CLI_COMMANDS`) are checked against what is registered, and the sweep test calls each with
//!   marked canaries: a path that is registered but not mapped, or that leaks, fails.
//!
//! ## Deciding one item
//!
//! Only positive evidence holds an item (§2.2), top wins: the person's mark on the item
//! (`normal` releases it, `sensitive` holds it), then its project's mark (`outside`: held from a
//! chat of any other project, `global` and an unknown chat project included, and with
//! `--hide-titles` its labels show no title and no topics; `always`: held from every chat). A
//! reader that declares `titles` gets every item as a label (a normal one shows its title). An
//! error or a panic deciding an item holds that item with a minimal label (no title); marks that
//! cannot be read hold every item that way (fail closed, §2.10).

use super::{Audience, Channel, Outcome};
use alice_core::error::{AliceError, Result};
use alice_core::held::{self, Held, category, reason};
use alice_core::normalize::estimate_tokens;
use alice_core::settings::GateMode;
use alice_core::store::gate_labels::{ItemLevel, Marks, ProjectLevel};
use std::sync::Arc;

pub const LEVEL_HEADER: &str = "x-alice-level";
pub const FULL_HEADER: &str = "x-alice-full";
pub const LEVEL_ENV: &str = "ALICE_AUDIENCE_LEVEL";
/// The levels a reader may declare, as `ping` and `health` advertise them (§5.3).
pub const LEVELS: [&str; 3] = ["full", "titles", "off"];
/// The capability `ping` and `health` advertise.
pub const CAPABILITY: &str = "read-gate";

/// How much of Alice a reader may see (§2.13, §5.1). A declaration only tightens the gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Level {
    /// The normal gate (also for a reader that declares nothing, or something unknown).
    #[default]
    Full,
    /// Every item is a label; a normal one shows its title. Opening by id gives it whole.
    Titles,
    /// Reads are refused.
    Off,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Full => "full",
            Level::Titles => "titles",
            Level::Off => "off",
        }
    }

    /// A declared level; anything else is the normal gate.
    pub fn parse(s: &str) -> Self {
        match s.trim() {
            "titles" => Level::Titles,
            "off" => Level::Off,
            _ => Level::Full,
        }
    }
}

/// An answer that went through the gate: the only thing a responder sends to a reader.
#[derive(Debug, Clone, PartialEq)]
pub struct Released<T>(T);

impl<T> Released<T> {
    pub fn into_inner(self) -> T {
        self.0
    }

    pub fn get(&self) -> &T {
        &self.0
    }

    /// Reshapes what was released (packing, formatting). `f` sees only the released value.
    /// Inside the crate only: outside it, nothing can put new content in a `Released`.
    pub(crate) fn map<U>(self, f: impl FnOnce(T) -> U) -> Released<U> {
        Released(f(self.0))
    }
}

/// Reading what was released is free; only making one is not.
impl<T> std::ops::Deref for Released<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

/// An answer a daemon released already (its HTTP API gates every read): `alice mcp` on stdio
/// and the CLI pass it on as it came.
pub(crate) fn released_by_daemon<T>(t: T) -> Released<T> {
    Released(t)
}

/// The item one decision is about.
#[derive(Debug, Clone, Copy)]
pub struct Subject<'a> {
    /// A memory or chunk id (a team memory as `team:<id>`).
    pub id: &'a str,
    /// Its project's slug.
    pub project: &'a str,
    pub title: &'a str,
    /// Its topics (a label without a title shows them), if known.
    pub topics: &'a [String],
    /// The size of its full content, in tokens.
    pub full_tokens: usize,
}

impl<'a> Subject<'a> {
    pub fn new(id: &'a str, project: &'a str, title: &'a str, content: &str) -> Self {
        Self {
            id,
            project,
            title,
            topics: &[],
            full_tokens: estimate_tokens(content),
        }
    }

    pub fn topics(mut self, topics: &'a [String]) -> Self {
        self.topics = topics;
        self
    }
}

/// What the gate does with one item.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// Released as stored.
    Release,
    /// Held: the reader gets the label.
    Hold(Held),
    /// Shadow mode: it would be held (logged so), and is released as stored.
    Shadow(Held),
    /// It would be held, and the reader asked for it whole (the CLI on a terminal or with
    /// `--full`; logged so).
    Requested(Held),
}

impl Verdict {
    /// The label to show instead of the item, if it is held.
    pub fn held(self) -> Option<Held> {
        match self {
            Verdict::Hold(h) => Some(h),
            _ => None,
        }
    }

    /// The read log's outcome and category for the item.
    pub fn log(&self) -> (Outcome, Option<String>) {
        match self {
            Verdict::Release => (Outcome::Full, None),
            Verdict::Hold(h) | Verdict::Shadow(h) => (Outcome::Held, Some(h.category.clone())),
            Verdict::Requested(h) => (Outcome::Full, Some(format!("requested:{}", h.category))),
        }
    }
}

/// The gate for one call: the reader, the chat's project and the marks loaded for the call.
/// Cheap to clone (into a reading closure).
#[derive(Clone)]
pub struct Guard {
    inner: Arc<Inner>,
}

struct Inner {
    /// `false` for Alice's own reads and with `gate.mode = off`: everything is released.
    on: bool,
    shadow: bool,
    level: Level,
    full: bool,
    chat: Option<String>,
    marks: std::result::Result<Marks, String>,
    fault: Option<String>,
}

impl Guard {
    /// The gate of a call by `aud` from a chat of `chat` (a slug, `None` when the call does not
    /// say), with the marks the call loaded (an `Err` when they could not be read).
    pub fn new(
        mode: GateMode,
        aud: &Audience,
        chat: Option<String>,
        marks: std::result::Result<Marks, String>,
    ) -> Self {
        let internal = aud.channel == Channel::Internal;
        Self {
            inner: Arc::new(Inner {
                on: !internal && mode != GateMode::Off,
                shadow: mode == GateMode::Shadow,
                level: if internal { Level::Full } else { aud.level },
                // Only the CLI asks for whole answers (a terminal, or `--full`).
                full: aud.full && aud.channel == Channel::Cli,
                chat,
                marks,
                fault: None,
            }),
        }
    }

    /// Alice's own reads: everything released, nothing checked. Inside the crate only.
    pub(crate) fn internal() -> Self {
        Self::new(
            GateMode::Off,
            &Audience::internal(),
            None,
            Ok(Marks::default()),
        )
    }

    /// The gate with a decision that panics for item `id`, or for an item whose title holds
    /// it (failure-injection tests).
    pub fn with_fault(self, id: Option<String>) -> Self {
        let Some(id) = id else { return self };
        let i = &self.inner;
        Self {
            inner: Arc::new(Inner {
                on: i.on,
                shadow: i.shadow,
                level: i.level,
                full: i.full,
                chat: i.chat.clone(),
                marks: i.marks.clone(),
                fault: Some(id),
            }),
        }
    }

    /// Refuses every read of a reader that declared level `off`.
    pub fn check(&self) -> Result<()> {
        if self.inner.level == Level::Off {
            return Err(AliceError::invalid(
                "reads from Alice are off for this chat (it declared X-Alice-Level: off, or ALICE_AUDIENCE_LEVEL=off); nothing was read",
            ));
        }
        Ok(())
    }

    /// Whether no item can be held in this call: the gate is off, or there is no mark at all and
    /// the reader declared nothing (every answer is then exactly what is stored).
    pub fn passes_all(&self) -> bool {
        let i = &self.inner;
        !i.on
            || (i.fault.is_none()
                && i.level == Level::Full
                && matches!(&i.marks, Ok(m) if m.is_empty()))
    }

    /// Whether marks are on a project (only then does a call's chat project matter).
    pub fn has_project_marks(&self) -> bool {
        matches!(&self.inner.marks, Ok(m) if !m.projects.is_empty())
    }

    /// Whether `project` is marked `always` (its labels show no title).
    pub fn is_always(&self, project: &str) -> bool {
        matches!(&self.inner.marks, Ok(m) if m.projects.get(project) == Some(&ProjectLevel::Always))
    }

    /// The projects whose topics this call may not show in an overview (`mempalace_status` and
    /// `mempalace_list_rooms` rooms): those marked `outside --hide-titles`, unless the chat is
    /// theirs. `None` when the marks could not be read: no topic may be shown (fail closed).
    /// Empty when nothing is held (the gate is off, shadow mode, the CLI asked for whole
    /// answers).
    pub fn hidden_topic_projects(&self) -> Option<Vec<String>> {
        let i = &self.inner;
        if !i.on || i.shadow || i.full {
            return Some(Vec::new());
        }
        let m = i.marks.as_ref().ok()?;
        Some(
            m.projects
                .iter()
                .filter(|(p, l)| {
                    **l == ProjectLevel::OutsideHidden && i.chat.as_deref() != Some(p.as_str())
                })
                .map(|(p, _)| p.clone())
                .collect(),
        )
    }

    /// Why the marks could not be read, if they could not.
    pub fn marks_error(&self) -> Option<&str> {
        self.inner.marks.as_ref().err().map(String::as_str)
    }

    pub fn chat(&self) -> Option<&str> {
        self.inner.chat.as_deref()
    }

    /// What the gate does with `s`. Never fails and never panics: a failure holds the item with
    /// a minimal label (§2.10).
    pub fn decide(&self, s: &Subject<'_>) -> Verdict {
        if !self.inner.on {
            return Verdict::Release;
        }
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.decide_inner(s)));
        match r {
            Ok(Ok(v)) => v,
            Ok(Err(why)) => {
                tracing::warn!(id = s.id, %why, "the read gate could not decide an item; it is held");
                Verdict::Hold(minimal(s))
            }
            Err(_) => {
                tracing::error!(
                    id = s.id,
                    "the read gate panicked deciding an item; it is held"
                );
                Verdict::Hold(minimal(s))
            }
        }
    }

    /// The verdict on an item the gate could not learn enough about (a side read failed): held
    /// with a minimal label, whatever its marks (fail closed, §2.10). Released when the gate is
    /// off.
    pub fn fail(&self, s: &Subject<'_>) -> Verdict {
        if !self.inner.on {
            return Verdict::Release;
        }
        Verdict::Hold(minimal(s))
    }

    /// [`decide`](Self::decide) for an item asked for by id (`get_memory`, `memory://m/<id>`,
    /// `mempalace_get_drawer`, §2.7): released whole, whatever its marks; only a failure of the
    /// gate on it holds it (no body).
    pub fn decide_explicit(&self, s: &Subject<'_>) -> Verdict {
        if !self.inner.on {
            return Verdict::Release;
        }
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if self.faults(s) {
                panic!("injected gate fault");
            }
        }));
        match r {
            Ok(()) => Verdict::Release,
            Err(_) => Verdict::Hold(minimal(s)),
        }
    }

    fn decide_inner(&self, s: &Subject<'_>) -> std::result::Result<Verdict, String> {
        let i = &self.inner;
        if self.faults(s) {
            panic!("injected gate fault");
        }
        let marks = i
            .marks
            .as_ref()
            .map_err(|e| format!("marks unreadable: {e}"))?;
        let own = marks.items.get(s.id);
        let project_mark = marks.projects.get(s.project).copied();
        let by_mark: Option<&'static str> = match own.map(|m| m.level) {
            Some(ItemLevel::Sensitive) => Some(category::PERSON),
            Some(ItemLevel::Normal) => None,
            None => match project_mark {
                Some(ProjectLevel::Always) => Some(category::PROJECT_ALWAYS),
                Some(ProjectLevel::Outside | ProjectLevel::OutsideHidden)
                    if i.chat.as_deref() != Some(s.project) =>
                {
                    Some(category::PROJECT_OUTSIDE)
                }
                _ => None,
            },
        };
        let person_label = own.and_then(|m| m.label.clone());
        // `outside --hide-titles`: a label of the project shows neither its title nor its topics,
        // in any chat; a person's own label text still wins.
        let bare = person_label.is_none() && project_mark == Some(ProjectLevel::OutsideHidden);
        let held = match by_mark {
            Some(cat) => {
                let label = match person_label {
                    Some(l) => held::label_text(&l),
                    None if bare => String::new(),
                    // `always`: the whole project is sensitive, its titles too (§2.6).
                    None if cat == category::PROJECT_ALWAYS || self.is_always(s.project) => {
                        topics_label(cat, s.topics)
                    }
                    None => held::label_text(s.title),
                };
                Held {
                    reason: reason::SENSITIVE.into(),
                    category: cat.into(),
                    full_tokens: s.full_tokens,
                    matched_terms: Vec::new(),
                    label,
                    bare,
                }
            }
            None if i.level == Level::Titles => Held {
                reason: reason::TITLES.into(),
                category: category::TITLES.into(),
                full_tokens: s.full_tokens,
                matched_terms: Vec::new(),
                label: match person_label {
                    Some(l) => held::label_text(&l),
                    None if bare => String::new(),
                    None if self.is_always(s.project) => topics_label(category::TITLES, s.topics),
                    None => held::label_text(s.title),
                },
                bare,
            },
            None => return Ok(Verdict::Release),
        };
        Ok(if held.reason == reason::TITLES {
            // The reader's own choice: shadow mode and `--full` do not undo it.
            if i.full {
                Verdict::Requested(held)
            } else {
                Verdict::Hold(held)
            }
        } else if i.full {
            Verdict::Requested(held)
        } else if i.shadow {
            Verdict::Shadow(held)
        } else {
            Verdict::Hold(held)
        })
    }

    /// Whether the injected fault is on `s`: its id, or its title holding the fault's text.
    fn faults(&self, s: &Subject<'_>) -> bool {
        self.inner
            .fault
            .as_deref()
            .is_some_and(|f| s.id == f || (!f.is_empty() && s.title.contains(f)))
    }

    /// Wraps an answer every item of which was decided by this guard (each held one replaced by
    /// its label). Callers live in the service; the decisions are theirs to have made.
    pub(crate) fn release<T>(&self, t: T) -> Released<T> {
        Released(t)
    }
}

/// The label of an item the gate failed on: no title, nothing of its content (§2.10).
fn minimal(s: &Subject<'_>) -> Held {
    Held {
        reason: reason::GATE_ERROR.into(),
        category: category::GATE_ERROR.into(),
        full_tokens: s.full_tokens,
        matched_terms: Vec::new(),
        label: String::new(),
        bare: true,
    }
}

/// A label without a title: the category and the topics.
fn topics_label(cat: &str, topics: &[String]) -> String {
    if topics.is_empty() {
        held::label_text(cat)
    } else {
        held::label_text(&format!("{cat} · topics: {}", topics.join(", ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alice_core::store::gate_labels::ItemMark;

    fn marks() -> Marks {
        let mut m = Marks::default();
        m.items.insert(
            "P1".into(),
            ItemMark {
                level: ItemLevel::Sensitive,
                label: Some("bank runbook".into()),
            },
        );
        m.items.insert(
            "N1".into(),
            ItemMark {
                level: ItemLevel::Normal,
                label: None,
            },
        );
        m.projects.insert("bank".into(), ProjectLevel::Outside);
        m.projects.insert("vault".into(), ProjectLevel::Always);
        m
    }

    fn guard(mode: GateMode, chat: Option<&str>) -> Guard {
        Guard::new(
            mode,
            &Audience::new(Channel::Mcp),
            chat.map(String::from),
            Ok(marks()),
        )
    }

    fn s<'a>(id: &'a str, project: &'a str) -> Subject<'a> {
        Subject::new(id, project, "the title", "a body of some words")
    }

    fn held_cat(v: Verdict) -> Option<String> {
        v.held().map(|h| h.category)
    }

    #[test]
    fn marks_decide_top_down() {
        let g = guard(GateMode::Enforce, Some("app"));
        assert_eq!(
            held_cat(g.decide(&s("X", "app"))),
            None,
            "no mark: released"
        );
        assert_eq!(
            held_cat(g.decide(&s("P1", "app"))).as_deref(),
            Some("person")
        );
        assert_eq!(
            g.decide(&s("P1", "app")).held().unwrap().label,
            "bank runbook"
        );
        assert_eq!(
            held_cat(g.decide(&s("X", "bank"))).as_deref(),
            Some("project-outside")
        );
        assert_eq!(g.decide(&s("X", "bank")).held().unwrap().label, "the title");
        // A person's `normal` beats the project.
        assert_eq!(held_cat(g.decide(&s("N1", "bank"))), None);
        // `outside` from the project's own chat: released; `always`: held, no title.
        let own = guard(GateMode::Enforce, Some("bank"));
        assert_eq!(held_cat(own.decide(&s("X", "bank"))), None);
        let v = guard(GateMode::Enforce, Some("vault")).decide(&s("X", "vault"));
        let h = v.held().unwrap();
        assert_eq!(h.category, "project-always");
        assert!(!h.label.contains("the title"), "{}", h.label);
        // A chat in global, or of no known project, is another project.
        assert!(
            guard(GateMode::Enforce, Some("global"))
                .decide(&s("X", "bank"))
                .held()
                .is_some()
        );
        assert!(
            guard(GateMode::Enforce, None)
                .decide(&s("X", "bank"))
                .held()
                .is_some()
        );
    }

    /// `outside --hide-titles`: held from other chats like `outside`, and its labels have no
    /// title and no topics, in any chat and at level `titles` too; a person's label still wins.
    #[test]
    fn hidden_titles_give_bare_labels() {
        let mut m = marks();
        m.projects
            .insert("kbank".into(), ProjectLevel::OutsideHidden);
        m.items.insert(
            "L1".into(),
            ItemMark {
                level: ItemLevel::Sensitive,
                label: Some("my words".into()),
            },
        );
        let topics = vec!["credential".to_string()];
        let subject = |id: &'static str| {
            Subject::new(id, "kbank", "K BIZ Credential Extraction", "body").topics(&topics)
        };
        let at = |chat: Option<&str>, level: Level| {
            let mut a = Audience::new(Channel::Mcp);
            a.level = level;
            Guard::new(GateMode::Enforce, &a, chat.map(String::from), Ok(m.clone()))
        };
        for chat in [Some("app"), Some("global"), None] {
            let h = at(chat, Level::Full).decide(&subject("X")).held().unwrap();
            assert_eq!(h.category, "project-outside");
            assert_eq!(h.label, "");
            assert!(h.bare && h.hides_topics());
        }
        // Its own chat: whole; at level `titles` a label without its title.
        assert_eq!(
            at(Some("kbank"), Level::Full).decide(&subject("X")),
            Verdict::Release
        );
        let h = at(Some("kbank"), Level::Titles)
            .decide(&subject("X"))
            .held()
            .unwrap();
        assert!(h.label.is_empty() && h.bare, "{h:?}");
        // A person's own label text still wins, and the person's `normal` releases.
        let h = at(Some("app"), Level::Full)
            .decide(&subject("L1"))
            .held()
            .unwrap();
        assert_eq!((h.label.as_str(), h.bare), ("my words", false));
        assert_eq!(
            at(Some("app"), Level::Full).decide(&subject("N1")),
            Verdict::Release
        );
        // Plain `outside` keeps its title.
        let h = guard(GateMode::Enforce, Some("app"))
            .decide(&s("X", "bank"))
            .held()
            .unwrap();
        assert!(!h.bare && h.label == "the title");
    }

    #[test]
    fn shadow_and_off_release_and_internal_reads_are_never_gated() {
        let v = guard(GateMode::Shadow, Some("app")).decide(&s("P1", "app"));
        assert!(matches!(v, Verdict::Shadow(_)));
        assert_eq!(v.log().0, Outcome::Held);
        assert_eq!(
            guard(GateMode::Off, Some("app")).decide(&s("P1", "app")),
            Verdict::Release
        );
        let g = Guard::new(GateMode::Enforce, &Audience::internal(), None, Ok(marks()));
        assert_eq!(g.decide(&s("P1", "app")), Verdict::Release);
        assert!(g.passes_all());
    }

    #[test]
    fn levels_tighten_and_the_cli_may_ask_for_full() {
        let mut a = Audience::new(Channel::Mcp);
        a.level = Level::Titles;
        let g = Guard::new(GateMode::Enforce, &a, None, Ok(Marks::default()));
        assert!(!g.passes_all());
        let h = g.decide(&s("X", "app")).held().unwrap();
        assert_eq!(
            (h.reason.as_str(), h.label.as_str()),
            ("titles", "the title")
        );
        a.level = Level::Off;
        assert!(
            Guard::new(GateMode::Enforce, &a, None, Ok(Marks::default()))
                .check()
                .is_err()
        );
        // `full` counts on the CLI only.
        let mut cli = Audience::new(Channel::Cli);
        cli.full = true;
        let v = Guard::new(GateMode::Enforce, &cli, None, Ok(marks())).decide(&s("P1", "app"));
        assert!(matches!(v, Verdict::Requested(_)), "{v:?}");
        let mut mcp = Audience::new(Channel::Mcp);
        mcp.full = true;
        let v = Guard::new(GateMode::Enforce, &mcp, None, Ok(marks())).decide(&s("P1", "app"));
        assert!(matches!(v, Verdict::Hold(_)));
    }

    #[test]
    fn failures_hold_with_a_minimal_label() {
        let g = guard(GateMode::Enforce, Some("app")).with_fault(Some("X".into()));
        let h = g.decide(&s("X", "app")).held().unwrap();
        assert_eq!((h.reason.as_str(), h.label.as_str()), ("gate-error", ""));
        assert_eq!(
            g.decide(&s("Y", "app")),
            Verdict::Release,
            "others unaffected"
        );
        assert!(g.decide_explicit(&s("X", "app")).held().is_some());
        assert_eq!(g.decide_explicit(&s("P1", "app")), Verdict::Release);
        let broken = Guard::new(
            GateMode::Enforce,
            &Audience::new(Channel::Mcp),
            None,
            Err("no table".into()),
        );
        assert!(!broken.passes_all());
        assert_eq!(
            broken.decide(&s("Y", "app")).held().unwrap().reason,
            "gate-error"
        );
    }
}
