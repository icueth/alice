//! Token-budgeted briefing for a project: what an agent should know at the start of a session.

use crate::error::Result;
use crate::model::{Memory, Origin};
use crate::normalize::{estimate_tokens, truncate_chars};
use crate::search::pack::AUTO_MARK;
use crate::store::memories::{get_by_seqs, judged_sql};
use crate::store::projects::{GLOBAL_ID, ResolvedProject};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rusqlite::{Connection, ToSql};

/// Memories an agent should see. New memories stay `pending` until the embedding worker
/// activates them, so they count as live.
const LIVE: &str = "status IN ('active','pending')";
/// Longest detail, and longest headline taken from the body, of a one-line entry in characters.
/// A title is never cut.
const LINE_CHARS: usize = 120;
/// Longest handoff text in characters.
const HANDOFF_CHARS: usize = 600;
/// Decisions created within this many days are recent.
const RECENT_DAYS: i64 = 14;

/// What a section selects and how it is ordered; see `section_sql`.
type Select = (&'static str, &'static str);
const BY_IMPORTANCE: &str = "importance DESC, updated_at DESC";
const LAST_HANDOFF: Select = ("kind = 'handoff'", "created_at DESC");
const WARNINGS: Select = ("kind = 'warning'", BY_IMPORTANCE);
/// Keep `importance >= 4` literal: the partial index `memories_project_importance` applies only then.
const KEY_MEMORIES: Select = (
    "importance >= 4 AND kind NOT IN ('handoff','diary')",
    BY_IMPORTANCE,
);
/// What stands in for the key memories of a project that has none of importance 4 and up (an
/// imported project: its runbooks and decisions came in at 3). The recent decisions have a
/// section of their own. Distilled memories are never key memories (SP2 spec §6.6).
const FALLBACK_KEY_MEMORIES: Select = (
    "importance >= 3 AND kind NOT IN ('handoff','diary') AND NOT (kind = 'decision' AND created_at >= ?2) AND origin <> 'distill'",
    BY_IMPORTANCE,
);
/// Most memories the fallback shows.
const FALLBACK_KEY_CAP: usize = 3;
const RECENT_DECISIONS: Select = ("kind = 'decision' AND created_at >= ?2", "created_at DESC");
/// The recent decisions an agent or a person wrote, listed first (SP2 spec §6.6). Distilled ones
/// fill the places they leave from `RECENT_DECISIONS`: by then every explicit one is picked, so
/// the rest of it is distilled. Two index-ordered queries, never a sort of the whole window.
const RECENT_EXPLICIT_DECISIONS: Select = (
    "kind = 'decision' AND created_at >= ?2 AND origin <> 'distill'",
    "created_at DESC",
);
const PREFERENCES: Select = ("kind = 'preference'", BY_IMPORTANCE);
/// Live diary entries except auto-save checkpoints (a title ending `: checkpoint`, or the topic).
const RECENT_DIARY: Select = (
    "kind = 'diary' AND title NOT LIKE '%: checkpoint' AND NOT EXISTS \
     (SELECT 1 FROM memory_topics t WHERE t.memory_id = memories.id AND t.topic = 'checkpoint')",
    "created_at DESC",
);
/// More open review items than this are not worth asking the user about at session start.
const REVIEW_ASK_MAX: u64 = 10;

/// A section's query: `seq` of live (and judged) memories in display order, `?1` the project,
/// the row limit bound last. `seq DESC` breaks ties, so the newest of equals wins and the output
/// is stable. A distilled memory is shown once its judge stage is over (SP2 spec §6.6).
fn section_sql((filter, order): Select) -> String {
    format!(
        "SELECT seq FROM memories WHERE project_id = ?1 AND {filter} AND {LIVE} AND {} ORDER BY {order}, seq DESC LIMIT ?",
        judged_sql("")
    )
}

fn any_live_sql() -> String {
    format!("SELECT EXISTS(SELECT 1 FROM memories WHERE project_id = ?1 AND {LIVE})")
}

/// The body's first line and the text after it, both trimmed.
fn split_first_line(body: &str) -> (&str, &str) {
    let body = body.trim();
    let (first, rest) = body.split_once('\n').unwrap_or((body, ""));
    (first.trim(), rest.trim())
}

/// [`AUTO_MARK`] after a memory distilled from a captured session (SP2 spec §6.6).
fn auto_mark(m: &Memory) -> &'static str {
    if m.origin == Origin::Distill {
        AUTO_MARK
    } else {
        ""
    }
}

/// `- [kind] headline — detail (id)`, and ` (auto)` for a distilled memory.
///
/// When the body's first line starts with the title (a title derived from that line, cut at 80
/// characters and maybe mid-word, or a short label for it), the line itself is the headline and
/// the next line is the detail, so nothing is cut unmarked or shown twice. Otherwise the title
/// is the headline and the body's first line is the detail.
fn line(m: &Memory) -> String {
    let (first, rest) = split_first_line(&m.body);
    let (head, detail) = if first.starts_with(m.title.as_str()) {
        // Cut the line, never the title within it.
        let cap = LINE_CHARS.max(m.title.chars().count());
        (
            truncate_chars(first, cap),
            rest.lines().next().unwrap_or(""),
        )
    } else {
        (m.title.clone(), first)
    };
    let detail = match detail.trim() {
        "" => String::new(),
        d => format!(" — {}", truncate_chars(d, LINE_CHARS)),
    };
    format!(
        "- [{}] {head}{detail} ({}){}\n",
        m.kind.as_str(),
        m.id,
        auto_mark(m)
    )
}

/// The latest handoff in full (up to 600 characters): date, author and id (and ` (auto)`) on one
/// line, then the text, preceded by the title unless the text already starts with it.
fn handoff(m: &Memory) -> String {
    // Imported memories keep their original timestamp, which need not be RFC 3339.
    let date: String = m.created_at.chars().take(10).collect();
    let by = match m.author.agent.as_deref() {
        Some(agent) if !agent.is_empty() => format!(" · {agent}"),
        _ => String::new(),
    };
    let body = m.body.trim();
    let text = if split_first_line(body).0.starts_with(m.title.as_str()) {
        truncate_chars(body, HANDOFF_CHARS)
    } else {
        truncate_chars(&format!("{}\n{body}", m.title), HANDOFF_CHARS)
    };
    format!("{date}{by} ({}){}\n{text}\n", m.id, auto_mark(m))
}

struct Briefing<'c> {
    conn: &'c Connection,
    max_tokens: usize,
    out: String,
    /// Tokens in `out`, counted piece by piece; never less than `estimate_tokens(&out)`.
    used: usize,
    shown: Vec<i64>,
    /// What each shown memory put in the text, in order.
    items: Vec<ContextItem>,
    /// The read guard's say on each memory before it is shown (read guard A2).
    hold: Hold<'c>,
}

/// What the read guard says of a memory the briefing is about to show: `Some` holds it back,
/// and the briefing shows a one-line label in its place (read guard A2, §2.6).
pub type Hold<'a> = &'a dyn Fn(&Memory) -> Option<crate::held::Held>;

/// Holds nothing back.
pub fn hold_none(_: &Memory) -> Option<crate::held::Held> {
    None
}

/// A memory the briefing shows: its id, its project's slug and the bytes of its entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextItem {
    pub id: String,
    pub project: String,
    pub bytes: usize,
    /// The category of a memory shown as a held label.
    pub held: Option<String>,
    /// Characters a held label's line has over the entry it replaced (0 but for an entry
    /// shorter than a bare label line, [`crate::held::context_line_within`]).
    pub grown: usize,
}

impl Briefing<'_> {
    /// Append a section with up to `cap` memories that are not shown yet, as many as fit.
    /// `args` bind the query's parameters before the row limit.
    fn section(
        &mut self,
        title: &str,
        select: Select,
        args: &[&dyn ToSql],
        cap: usize,
        render: fn(&Memory) -> String,
    ) -> Result<()> {
        self.section_in_turn(title, &[select], args, cap, render)
    }

    /// [`section`](Self::section) filled from `selects` in turn: each one fills the places the
    /// ones before it left. They all take `args`.
    fn section_in_turn(
        &mut self,
        title: &str,
        selects: &[Select],
        args: &[&dyn ToSql],
        cap: usize,
        render: fn(&Memory) -> String,
    ) -> Result<()> {
        let heading = format!("\n## {title}\n");
        let mut cost = estimate_tokens(&heading);
        if self.used + cost > self.max_tokens {
            return Ok(());
        }
        // Rows already shown in an earlier section are skipped, so fetch that many more. A later
        // select may return rows an earlier one picked: each of those leaves one place fewer to
        // fill, so the same limit still reaches the rows that fill the places left.
        let limit = i64::try_from(cap + self.shown.len()).unwrap_or(i64::MAX);
        let mut params = args.to_vec();
        params.push(&limit);
        let mut fresh: Vec<i64> = Vec::new();
        for select in selects {
            if fresh.len() == cap {
                break;
            }
            let mut stmt = self.conn.prepare_cached(&section_sql(*select))?;
            let found: Vec<i64> = stmt
                .query_map(params.as_slice(), |r| r.get(0))?
                .collect::<std::result::Result<_, _>>()?;
            for s in found {
                if fresh.len() == cap {
                    break;
                }
                if !self.shown.contains(&s) && !fresh.contains(&s) {
                    fresh.push(s);
                }
            }
        }
        let mut body = String::new();
        for (seq, m) in get_by_seqs(self.conn, &fresh)? {
            let entry = render(&m);
            let entry_cost = estimate_tokens(&entry);
            if self.used + cost + entry_cost > self.max_tokens {
                break;
            }
            cost += entry_cost;
            // A held memory keeps its place and the budget its entry had (§2.1, §2.6), so the
            // rest of the briefing is what it would be without the gate.
            // Its line is no longer than the entry's (review N3), so a cut of the text by
            // characters (the SessionStart briefing) keeps every line it kept without the gate.
            let held = (self.hold)(&m);
            let (entry, grown) = match &held {
                Some(h) => crate::held::context_line_within(
                    &m.id,
                    m.kind.as_str(),
                    h,
                    entry.chars().count(),
                ),
                None => (entry, 0),
            };
            self.items.push(ContextItem {
                id: m.id.clone(),
                project: m.project.clone(),
                bytes: entry.len(),
                held: held.map(|h| h.category),
                grown,
            });
            body.push_str(&entry);
            self.shown.push(seq);
        }
        if !body.is_empty() {
            self.out.push_str(&heading);
            self.out.push_str(&body);
            self.used += cost;
        }
        Ok(())
    }

    /// Append a section of plain text, if it fits the budget.
    fn text_section(&mut self, title: &str, text: &str) {
        let section = format!("\n## {title}\n{text}\n");
        let cost = estimate_tokens(&section);
        if self.used + cost <= self.max_tokens {
            self.out.push_str(&section);
            self.used += cost;
        }
    }
}

/// Briefing for `project`: the last handoff in full, then warnings, key memories (importance 4
/// and up), decisions from the last 14 days and the global preferences, one line each, no
/// memory twice, then the five newest diary entries that are not auto-save checkpoints. The whole text stays within `max_tokens` (as `estimate_tokens` counts), except
/// that the heading line, and for a project without live memories a hint, are always included.
/// When review items wait for a decision, a last section says how many (and, up to ten, to ask
/// the user). A distilled memory is marked `(auto)` and shown only once judged (SP2 spec §6.6).
pub fn build(
    conn: &Connection,
    project: &ResolvedProject,
    max_tokens: usize,
    now: DateTime<Utc>,
) -> Result<String> {
    Ok(build_with_items(conn, project, max_tokens, now)?.0)
}

/// [`build`], with the memories the text shows (for the read log).
pub fn build_with_items(
    conn: &Connection,
    project: &ResolvedProject,
    max_tokens: usize,
    now: DateTime<Utc>,
) -> Result<(String, Vec<ContextItem>)> {
    build_gated(conn, project, max_tokens, now, &hold_none)
}

/// [`build_with_items`] with the read guard's `hold` asked about each memory before it is
/// shown.
pub fn build_gated(
    conn: &Connection,
    project: &ResolvedProject,
    max_tokens: usize,
    now: DateTime<Utc>,
    hold: Hold<'_>,
) -> Result<(String, Vec<ContextItem>)> {
    build_bounded(conn, project, max_tokens, now, hold, Parts::default())
}

/// The parts of a briefing that come from outside its project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Parts {
    /// "Your preferences": the preferences of the general memory (project `global`).
    pub preferences: bool,
    /// "Review": how many review items wait, over every project.
    pub reviews: bool,
}

impl Default for Parts {
    fn default() -> Self {
        Self {
            preferences: true,
            reviews: true,
        }
    }
}

/// [`build_gated`] with only the `parts` from outside the project that the reader may see (a
/// session whose reads are bounded to its project).
pub fn build_bounded(
    conn: &Connection,
    project: &ResolvedProject,
    max_tokens: usize,
    now: DateTime<Utc>,
    hold: Hold<'_>,
    parts: Parts,
) -> Result<(String, Vec<ContextItem>)> {
    let pid = project.id.as_str();
    let is_global = pid == GLOBAL_ID;
    let mut out = format!("# Context · {}\n", project.slug);
    if !is_global {
        let any_live: bool = conn
            .prepare_cached(&any_live_sql())?
            .query_row([pid], |r| r.get(0))?;
        if !any_live {
            out.push_str(&format!(
                "No memories yet for {}. Save decisions, fixes and lessons with remember; use recall to search everything.\n",
                project.slug
            ));
        }
    }
    let since = (now - Duration::days(RECENT_DAYS)).to_rfc3339_opts(SecondsFormat::Millis, true);
    let mut b = Briefing {
        conn,
        max_tokens,
        used: estimate_tokens(&out),
        out,
        shown: Vec::new(),
        items: Vec::new(),
        hold,
    };
    b.section("Last handoff", LAST_HANDOFF, &[&pid], 1, handoff)?;
    b.section("Warnings", WARNINGS, &[&pid], 5, line)?;
    // Key memories that would render empty (none of importance 4 and up, or the warnings took
    // them all) are replaced by the project's best of importance 3.
    let before = b.out.len();
    b.section("Key memories", KEY_MEMORIES, &[&pid], 8, line)?;
    if b.out.len() == before {
        b.section(
            "Key memories",
            FALLBACK_KEY_MEMORIES,
            &[&pid, &since],
            FALLBACK_KEY_CAP,
            line,
        )?;
    }
    // Explicit decisions first; distilled ones fill the places left (SP2 spec §6.6).
    b.section_in_turn(
        "Recent decisions",
        &[RECENT_EXPLICIT_DECISIONS, RECENT_DECISIONS],
        &[&pid, &since],
        5,
        line,
    )?;
    if !is_global && parts.preferences {
        b.section("Your preferences", PREFERENCES, &[&GLOBAL_ID], 8, line)?;
    }
    b.section("Recent diary", RECENT_DIARY, &[&pid], 5, line)?;
    let open = if parts.reviews {
        crate::store::reviews::count_open(conn)?
    } else {
        0
    };
    if open > REVIEW_ASK_MAX {
        b.text_section(
            "Review",
            &format!("{open} decisions wait in `alice review` (handle them when convenient)."),
        );
    } else if open > 0 {
        b.text_section(
            "Review",
            &format!(
                "{open} item(s) wait for a decision (duplicates, updates or contradictions Alice was not sure about). Run `alice review`, or ask the user."
            ),
        );
    }
    Ok((b.out, b.items))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Author, Kind, Status};
    use crate::normalize::estimate_tokens;
    use crate::project::ProjectRef;
    use crate::store::{memories, open_writer, projects};

    fn add(
        c: &rusqlite::Connection,
        p: &projects::ResolvedProject,
        kind: Kind,
        imp: u8,
        text: &str,
    ) {
        let m = memories::prepare(
            memories::NewMemoryInput {
                content: text.into(),
                kind: Some(kind),
                importance: Some(imp),
                ..Default::default()
            },
            p,
            "h".into(),
        )
        .unwrap();
        memories::insert(c, &m).unwrap();
    }

    #[test]
    fn briefing_has_sections_in_order_and_respects_budget() {
        let d = tempfile::tempdir().unwrap();
        let c = open_writer(&d.path().join("a.db")).unwrap();
        let app = projects::upsert_project(
            &c,
            &ProjectRef {
                key: "k".into(),
                slug: "app".into(),
                name: "app".into(),
                root: None,
                remote: None,
            },
        )
        .unwrap();
        let global = projects::upsert_project(&c, &ProjectRef::global()).unwrap();
        add(
            &c,
            &app,
            Kind::Handoff,
            3,
            "Handoff: M1 tasks 1-5 done\nnext: vector index",
        );
        add(&c, &app, Kind::Warning, 4, "Never commit alice.db to git");
        add(&c, &app, Kind::Decision, 5, "Rust single binary");
        add(&c, &app, Kind::Decision, 3, "FTS trigram for Thai");
        add(&c, &global, Kind::Preference, 4, "Reply in Thai");
        add(&c, &app, Kind::Note, 1, "trivial note");
        let text = build(&c, &app, 1_200, chrono::Utc::now()).unwrap();
        let pos = |s: &str| {
            text.find(s)
                .unwrap_or_else(|| panic!("missing {s}:\n{text}"))
        };
        assert!(pos("Last handoff") < pos("Warnings"));
        assert!(pos("Warnings") < pos("Key memories"));
        assert!(pos("Key memories") < pos("Recent decisions"));
        assert!(pos("Recent decisions") < pos("Your preferences"));
        assert!(text.contains("Reply in Thai"));
        assert!(!text.contains("trivial note"));
        let small = build(&c, &app, 60, chrono::Utc::now()).unwrap();
        assert!(estimate_tokens(&small) <= 75, "{small}");
    }

    /// A reader bounded to its project gets no part from outside it: no preferences of the
    /// general memory, no count of the review items of every project.
    #[test]
    fn a_bounded_briefing_leaves_out_the_parts_from_outside_the_project() {
        let d = tempfile::tempdir().unwrap();
        let c = open_writer(&d.path().join("a.db")).unwrap();
        let global = projects::upsert_project(&c, &ProjectRef::global()).unwrap();
        let app = projects::upsert_project(
            &c,
            &ProjectRef {
                key: "k".into(),
                slug: "app".into(),
                name: "app".into(),
                root: None,
                remote: None,
            },
        )
        .unwrap();
        add(&c, &app, Kind::Decision, 5, "Rust single binary");
        add(&c, &global, Kind::Preference, 4, "Reply in Thai");
        review_items(&c, "r", 2);
        let now = chrono::Utc::now();
        let whole = build_gated(&c, &app, 1_200, now, &hold_none).unwrap().0;
        assert!(
            whole.contains("Reply in Thai") && whole.contains("## Review"),
            "{whole}"
        );
        let (same, _) = build_bounded(&c, &app, 1_200, now, &hold_none, Parts::default()).unwrap();
        assert_eq!(same, whole, "the default parts are the briefing of before");
        let none = Parts {
            preferences: false,
            reviews: false,
        };
        let (text, items) = build_bounded(&c, &app, 1_200, now, &hold_none, none).unwrap();
        assert!(text.contains("Rust single binary"), "{text}");
        assert!(
            !text.contains("Reply in Thai") && !text.contains("Review"),
            "{text}"
        );
        assert!(items.iter().all(|i| i.project == "app"), "{items:?}");
        let prefs = Parts {
            preferences: true,
            reviews: false,
        };
        let (text, _) = build_bounded(&c, &app, 1_200, now, &hold_none, prefs).unwrap();
        assert!(
            text.contains("Reply in Thai") && !text.contains("## Review"),
            "{text}"
        );
    }

    #[test]
    fn empty_project_gets_a_hint() {
        let d = tempfile::tempdir().unwrap();
        let c = open_writer(&d.path().join("a.db")).unwrap();
        let p = projects::upsert_project(
            &c,
            &ProjectRef {
                key: "k".into(),
                slug: "new".into(),
                name: "new".into(),
                root: None,
                remote: None,
            },
        )
        .unwrap();
        assert!(
            build(&c, &p, 1_200, chrono::Utc::now())
                .unwrap()
                .contains("No memories yet")
        );
    }

    // ---- Beyond the brief: statuses, windows, layout, caps and budget edges. ----

    fn setup(
        slug: &str,
    ) -> (
        tempfile::TempDir,
        rusqlite::Connection,
        projects::ResolvedProject,
    ) {
        let d = tempfile::tempdir().unwrap();
        let c = open_writer(&d.path().join("a.db")).unwrap();
        let p = project(&c, slug);
        (d, c, p)
    }

    fn project(c: &rusqlite::Connection, slug: &str) -> projects::ResolvedProject {
        projects::upsert_project(
            c,
            &ProjectRef {
                key: format!("k/{slug}"),
                slug: slug.into(),
                name: slug.into(),
                root: None,
                remote: None,
            },
        )
        .unwrap()
    }

    /// Insert and return (id, seq).
    fn put(
        c: &rusqlite::Connection,
        p: &projects::ResolvedProject,
        input: memories::NewMemoryInput,
    ) -> (String, i64) {
        let m = memories::prepare(input, p, "h".into()).unwrap();
        match memories::insert(c, &m).unwrap() {
            memories::InsertOutcome::New { id, seq } => (id, seq),
            other => panic!("expected a new memory, got {other:?}"),
        }
    }

    fn input(kind: Kind, imp: u8, text: &str) -> memories::NewMemoryInput {
        memories::NewMemoryInput {
            content: text.into(),
            kind: Some(kind),
            importance: Some(imp),
            ..Default::default()
        }
    }

    fn at(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .with_timezone(&Utc)
    }

    const NOW: &str = "2026-10-13T12:00:00.000Z";

    /// Read guard A2: a held memory is one line with its id in its old section and place; the
    /// rest of the briefing is byte for byte what it is without the gate.
    #[test]
    fn a_held_memory_is_one_line_in_its_place() {
        let (_d, c, p) = setup("app");
        put(
            &c,
            &p,
            input(
                Kind::Warning,
                5,
                "never restart the CANARY primary by hand\nit loses the queue",
            ),
        );
        put(
            &c,
            &p,
            input(Kind::Warning, 4, "the staging token rotates on mondays"),
        );
        let (secret, _) = put(
            &c,
            &p,
            input(Kind::Fact, 5, "CANARY bank login steps\nuser and the rest"),
        );
        put(&c, &p, input(Kind::Fact, 4, "the build uses cargo nextest"));
        for budget in [60, 120, 400, 1200] {
            let (plain, _) = build_with_items(&c, &p, budget, at(NOW)).unwrap();
            let hold = |m: &Memory| {
                (m.id == secret || m.body.contains("restart the CANARY")).then(|| {
                    crate::held::Held {
                        reason: crate::held::reason::SENSITIVE.into(),
                        category: crate::held::category::PERSON.into(),
                        label: "bank runbook".into(),
                        ..Default::default()
                    }
                })
            };
            let (gated, items) = build_gated(&c, &p, budget, at(NOW), &hold).unwrap();
            assert!(!gated.contains("CANARY"), "{budget}: {gated}");
            let (a, b): (Vec<&str>, Vec<&str>) = (plain.lines().collect(), gated.lines().collect());
            assert_eq!(
                a.len(),
                b.len(),
                "{budget}: same lines, same places\n{plain}\n{gated}"
            );
            for (x, y) in a.iter().zip(&b) {
                if x.contains("CANARY") {
                    assert!(y.contains("· held: sensitive · bank runbook ("), "{y}");
                } else {
                    assert_eq!(x, y);
                }
            }
            for i in &items {
                assert_eq!(
                    i.held.is_some(),
                    i.id == secret
                        || gated.contains(&format!("· held: sensitive · bank runbook ({})", i.id))
                );
            }
        }
    }

    /// Review N3: the SessionStart briefing is this text cut to a number of characters at a
    /// line end. Held lines are no longer than the entries they replace (over by `grown` at
    /// most), so a cut moved by `grown` keeps every normal line the cut kept without the gate,
    /// whole, wherever it falls.
    #[test]
    fn a_cut_by_characters_keeps_every_normal_line_it_kept_without_the_gate() {
        let (_d, c, p) = setup("app");
        let (tiny, _) = put(&c, &p, input(Kind::Warning, 5, "CANARY"));
        let (long, _) = put(
            &c,
            &p,
            input(
                Kind::Fact,
                5,
                "CANARY bank login steps for the quarterly run",
            ),
        );
        put(
            &c,
            &p,
            input(Kind::Warning, 4, "the staging token rotates on mondays"),
        );
        put(&c, &p, input(Kind::Fact, 4, "the build uses cargo nextest"));
        let label = "ขั้นตอนเข้าระบบธนาคารรอบไตรมาสพร้อมรายชื่อผู้อนุมัติทั้งหมด".repeat(2);
        let hold = |m: &Memory| {
            (m.id == tiny || m.id == long).then(|| crate::held::Held {
                reason: crate::held::reason::SENSITIVE.into(),
                category: crate::held::category::PERSON.into(),
                label: label.clone(),
                ..Default::default()
            })
        };
        let (plain, _) = build_with_items(&c, &p, 1200, at(NOW)).unwrap();
        let (gated, items) = build_gated(&c, &p, 1200, at(NOW), &hold).unwrap();
        assert!(!gated.contains("CANARY"), "{gated}");
        let grown: usize = items.iter().map(|i| i.grown).sum();
        assert!(
            grown > 0,
            "the tiny entry is shorter than a bare label line"
        );
        assert!(gated.chars().count() <= plain.chars().count() + grown);
        // `cut_at_line_end` of the daemon.
        let cut = |t: &str, max: usize| -> String {
            let Some((end, _)) = t.char_indices().nth(max) else {
                return t.to_string();
            };
            if t[end..].starts_with('\n') {
                return t[..end].to_string();
            }
            match t[..end].rfind('\n') {
                Some(nl) => t[..=nl].to_string(),
                None => t[..end].to_string(),
            }
        };
        for max in 0..=plain.chars().count() {
            let (a, b) = (cut(&plain, max), cut(&gated, max + grown));
            let kept: Vec<&str> = b.lines().collect();
            for line in a.lines().filter(|l| !l.contains("CANARY")) {
                // A line cut at its end without its newline is not whole: the next cut has it.
                if a.ends_with(line) && !plain.contains(&format!("{line}\n")) {
                    continue;
                }
                assert!(kept.contains(&line), "{max}: {line:?} lost\n{a}\n--\n{b}");
            }
        }
    }

    #[test]
    fn only_live_memories_appear_and_pending_counts_as_live() {
        let (_d, c, app) = setup("app");
        put(&c, &app, input(Kind::Warning, 3, "pending warning"));
        for (text, status) in [
            ("active warning", Status::Active),
            ("superseded warning", Status::Superseded),
            ("archived warning", Status::Archived),
            ("trashed warning", Status::Trashed),
        ] {
            let (_, seq) = put(&c, &app, input(Kind::Warning, 3, text));
            memories::set_status_by_seq(&c, seq, status).unwrap();
        }
        let text = build(&c, &app, 1_200, at(NOW)).unwrap();
        for live in ["pending warning", "active warning"] {
            assert!(text.contains(live), "missing {live}:\n{text}");
        }
        for gone in ["superseded warning", "archived warning", "trashed warning"] {
            assert!(!text.contains(gone), "{gone} shown:\n{text}");
        }
        assert!(!text.contains("No memories yet"), "{text}");

        // A project whose only memory was forgotten is empty again.
        let other = project(&c, "other");
        let (_, seq) = put(&c, &other, input(Kind::Note, 5, "forgotten"));
        memories::set_status_by_seq(&c, seq, Status::Trashed).unwrap();
        let text = build(&c, &other, 1_200, at(NOW)).unwrap();
        assert!(text.contains("No memories yet for other"), "{text}");
        assert!(!text.contains("forgotten"), "{text}");
    }

    #[test]
    fn recent_decisions_cover_fourteen_days_newest_first() {
        let (_d, c, app) = setup("app");
        for (text, created) in [
            // Half a day either side of the cut-off, so a window of 13 or 15 days fails.
            ("decision from 14.5 days ago", "2026-09-29T00:00:00.000Z"),
            ("decision from 13.5 days ago", "2026-09-30T00:00:00.000Z"),
            ("decision from yesterday", "2026-10-12T12:00:00.000Z"),
        ] {
            // Importance 2: below the key-memories fallback, so only the window decides.
            let mut i = input(Kind::Decision, 2, text);
            i.created_at = Some(created.into());
            put(&c, &app, i);
        }
        let text = build(&c, &app, 1_200, at(NOW)).unwrap();
        let pos = |s: &str| {
            text.find(s)
                .unwrap_or_else(|| panic!("missing {s}:\n{text}"))
        };
        assert!(pos("## Recent decisions") < pos("decision from yesterday"));
        assert!(pos("decision from yesterday") < pos("decision from 13.5 days ago"));
        assert!(!text.contains("decision from 14.5 days ago"), "{text}");
    }

    #[test]
    fn latest_handoff_is_shown_in_full_with_its_id_and_without_a_repeated_title() {
        let (_d, c, app) = setup("app");
        let mut old = input(Kind::Handoff, 3, "Handoff: old state\nold next step");
        old.created_at = Some("2026-10-01T09:00:00.000Z".into());
        put(&c, &app, old);
        let mut new = input(
            Kind::Handoff,
            3,
            "Handoff: wired the daemon\nnext: CLI\nthen: docs",
        );
        new.created_at = Some("2026-10-10T09:00:00.000Z".into());
        new.author = Author {
            agent: Some("codex".into()),
            ..Default::default()
        };
        let (id, _) = put(&c, &app, new);
        let text = build(&c, &app, 1_200, at(NOW)).unwrap();
        let block = format!(
            "\n## Last handoff\n2026-10-10 · codex ({id})\nHandoff: wired the daemon\nnext: CLI\nthen: docs\n"
        );
        assert!(text.contains(&block), "{text}");
        assert_eq!(
            text.matches("Handoff: wired the daemon").count(),
            1,
            "{text}"
        );
        assert!(!text.contains("old state"), "{text}");

        // An explicit title the text does not start with comes first; no author, no separator.
        let other = project(&c, "other");
        let mut titled = input(Kind::Handoff, 3, "Merged Task 8\nnext: Task 9");
        titled.title = Some("Session end".into());
        titled.created_at = Some("2026-10-11T09:00:00.000Z".into());
        let (id, _) = put(&c, &other, titled);
        let text = build(&c, &other, 1_200, at(NOW)).unwrap();
        let block = format!(
            "\n## Last handoff\n2026-10-11 ({id})\nSession end\nMerged Task 8\nnext: Task 9\n"
        );
        assert!(text.contains(&block), "{text}");

        // Long handoffs are cut at 600 characters, marked.
        let third = project(&c, "third");
        put(&c, &third, input(Kind::Handoff, 3, &"step ".repeat(300)));
        let text = build(&c, &third, 1_200, at(NOW)).unwrap();
        let shown = text.split('\n').find(|l| l.starts_with("step")).unwrap();
        assert_eq!(shown.chars().count(), 601, "{shown}");
        assert!(shown.ends_with('…'));
    }

    #[test]
    fn odd_creation_dates_do_not_panic() {
        let (_d, c, app) = setup("app");
        // Imports keep the original creation time as given; it may be short or non-ASCII.
        let mut short = input(Kind::Handoff, 3, "short date handoff");
        short.created_at = Some("2026".into());
        put(&c, &app, short);
        let text = build(&c, &app, 1_200, at(NOW)).unwrap();
        assert!(text.contains("\n2026 ("), "{text}");

        let other = project(&c, "other");
        let mut thai = input(Kind::Handoff, 3, "thai date handoff");
        thai.created_at = Some("๒๕๖๙-๑๐-๑๓T00:00:00Z".into());
        put(&c, &other, thai);
        let text = build(&c, &other, 1_200, at(NOW)).unwrap();
        assert!(text.contains("\n๒๕๖๙-๑๐-๑๓ ("), "{text}");
    }

    #[test]
    fn entries_show_the_text_after_the_title() {
        let (_d, c, app) = setup("app");
        // A title derived from a short first line: the next line is the detail.
        let (wal, _) = put(
            &c,
            &app,
            input(
                Kind::Decision,
                4,
                "Use WAL mode\nreaders must not block the writer",
            ),
        );
        // An explicit title: the body's first line is the detail, not dropped.
        let mut port = input(
            Kind::Fact,
            4,
            "listens on 8080\nset ALICE_PORT to change it",
        );
        port.title = Some("API port".into());
        let (port, _) = put(&c, &app, port);
        // A title cut mid-word at 80 characters: the whole first line is shown, once.
        let long_first = format!("{}bcdef more words after the cut", "a".repeat(78));
        let (cut, _) = put(
            &c,
            &app,
            input(Kind::Warning, 4, &format!("{long_first}\nsecond line")),
        );
        // A first line over 120 characters is cut there, marked.
        let (huge, _) = put(&c, &app, input(Kind::Note, 4, &"z".repeat(300)));
        let text = build(&c, &app, 5_000, at(NOW)).unwrap();
        for want in [
            format!("- [decision] Use WAL mode — readers must not block the writer ({wal})\n"),
            format!("- [fact] API port — listens on 8080 ({port})\n"),
            format!("- [warning] {long_first} — second line ({cut})\n"),
            format!("- [note] {}… ({huge})\n", "z".repeat(120)),
        ] {
            assert!(text.contains(&want), "missing {want:?}:\n{text}");
        }
        assert_eq!(text.matches(&"a".repeat(78)).count(), 1, "{text}");
    }

    #[test]
    fn section_caps_count_only_memories_not_shown_yet() {
        let (_d, c, app) = setup("app");
        for i in 0..5 {
            put(&c, &app, input(Kind::Warning, 5, &format!("warning {i}")));
        }
        // Newest, but least important: the five places go to the important ones.
        put(&c, &app, input(Kind::Warning, 2, "minor warning"));
        for i in 0..9 {
            put(&c, &app, input(Kind::Note, 4, &format!("key note {i}")));
        }
        let text = build(&c, &app, 5_000, at(NOW)).unwrap();
        for i in 0..5 {
            assert_eq!(text.matches(&format!("warning {i} (")).count(), 1, "{text}");
        }
        assert!(!text.contains("minor warning"), "{text}");
        // The five warnings rank first for Key memories too; they must not use up its eight places.
        assert_eq!(text.matches("key note ").count(), 8, "{text}");

        // Shown memories that a later section does not select must not widen its cap.
        let other = project(&c, "other");
        for i in 0..5 {
            put(
                &c,
                &other,
                input(Kind::Warning, 3, &format!("low warning {i}")),
            );
        }
        for i in 0..14 {
            put(&c, &other, input(Kind::Note, 4, &format!("key note {i}")));
        }
        let text = build(&c, &other, 5_000, at(NOW)).unwrap();
        assert_eq!(text.matches("low warning ").count(), 5, "{text}");
        assert_eq!(text.matches("key note ").count(), 8, "{text}");
    }

    #[test]
    fn a_project_without_important_memories_shows_its_best_ones_under_key_memories() {
        let (_d, c, app) = setup("app");
        put(&c, &app, input(Kind::Howto, 3, "runbook three"));
        put(&c, &app, input(Kind::Decision, 3, "decision three"));
        put(&c, &app, input(Kind::Fact, 3, "fact three"));
        put(&c, &app, input(Kind::Fact, 3, "fact four"));
        put(&c, &app, input(Kind::Note, 2, "minor note"));
        put(&c, &app, input(Kind::Diary, 3, "diary three"));
        let text = build(&c, &app, 2_000, at(NOW)).unwrap();
        let (_, rest) = text.split_once("## Key memories").unwrap();
        let key = rest.split("\n## ").next().unwrap();
        // Up to three, newest first among equals; nothing below importance 3, no diary.
        assert_eq!(
            key.lines().filter(|l| l.starts_with("- ")).count(),
            3,
            "{text}"
        );
        assert!(!text.contains("minor note"), "{text}");
        assert!(!key.contains("diary three"), "{text}");
        assert!(
            key.contains("fact four") && key.contains("fact three"),
            "{text}"
        );
    }

    #[test]
    fn a_project_with_important_memories_keeps_the_usual_key_memories() {
        let (_d, c, app) = setup("app");
        put(&c, &app, input(Kind::Fact, 4, "key fact"));
        put(&c, &app, input(Kind::Howto, 3, "runbook three"));
        let text = build(&c, &app, 2_000, at(NOW)).unwrap();
        assert!(text.contains("key fact"), "{text}");
        assert!(!text.contains("runbook three"), "{text}");
    }

    #[test]
    fn key_memories_leave_out_handoffs_and_diaries() {
        let (_d, c, app) = setup("app");
        let mut older = input(Kind::Handoff, 5, "older handoff");
        older.created_at = Some("2026-10-01T09:00:00.000Z".into());
        put(&c, &app, older);
        put(&c, &app, input(Kind::Handoff, 3, "latest handoff"));
        put(&c, &app, input(Kind::Diary, 5, "diary entry"));
        put(&c, &app, input(Kind::Fact, 4, "key fact"));
        let text = build(&c, &app, 1_200, at(NOW)).unwrap();
        assert!(
            text.contains("latest handoff") && text.contains("key fact"),
            "{text}"
        );
        assert!(!text.contains("older handoff"), "{text}");
        // The diary has its own section, after the key memories.
        let (before_diary, in_diary) = text.split_once("## Recent diary").unwrap();
        assert!(!before_diary.contains("diary entry"), "{text}");
        assert!(in_diary.contains("diary entry"), "{text}");
    }

    #[test]
    fn budget_is_a_hard_cap_beyond_the_heading() {
        let (_d, c, app) = setup("app");
        let global = projects::upsert_project(&c, &ProjectRef::global()).unwrap();
        put(
            &c,
            &app,
            input(
                Kind::Handoff,
                3,
                &format!("Handoff: state\n{}", "detail ".repeat(60)),
            ),
        );
        for i in 0..6 {
            put(
                &c,
                &app,
                input(Kind::Warning, 4, &format!("warning number {i}\nwhy {i}")),
            );
            put(&c, &app, input(Kind::Fact, 5, &format!("key fact {i}")));
            put(&c, &app, input(Kind::Decision, 3, &format!("decision {i}")));
            put(
                &c,
                &global,
                input(Kind::Preference, 3, &format!("preference {i}")),
            );
        }
        // The decisions were created just now, so judge "recent" from the real clock.
        let now = chrono::Utc::now();
        let heading = "# Context · app\n";
        assert_eq!(build(&c, &app, 0, now).unwrap(), heading);
        for budget in (0..=600).step_by(7) {
            let text = build(&c, &app, budget, now).unwrap();
            assert!(text.starts_with(heading), "{text}");
            let cost = estimate_tokens(&text);
            assert!(
                cost <= budget.max(estimate_tokens(heading)),
                "{budget}: {cost}\n{text}"
            );
        }
        let full = build(&c, &app, 1_200, now).unwrap();
        for section in [
            "Last handoff",
            "Warnings",
            "Key memories",
            "Recent decisions",
            "Your preferences",
        ] {
            assert!(full.contains(&format!("\n## {section}\n")), "{full}");
        }
        assert!(estimate_tokens(&full) <= 1_200);
    }

    #[test]
    fn global_briefing_has_no_hint_and_no_preferences_section() {
        let d = tempfile::tempdir().unwrap();
        let c = open_writer(&d.path().join("a.db")).unwrap();
        let global = projects::upsert_project(&c, &ProjectRef::global()).unwrap();
        assert_eq!(
            build(&c, &global, 1_200, at(NOW)).unwrap(),
            "# Context · global\n"
        );
        put(&c, &global, input(Kind::Preference, 4, "Reply in Thai"));
        // Below Key memories' cut-off: only a preferences section could show it.
        put(&c, &global, input(Kind::Preference, 3, "Short answers"));
        let text = build(&c, &global, 1_200, at(NOW)).unwrap();
        assert!(
            text.contains("## Key memories\n- [preference] Reply in Thai"),
            "{text}"
        );
        assert!(!text.contains("Your preferences"), "{text}");
        assert!(!text.contains("Short answers"), "{text}");
    }

    fn query_plan(c: &rusqlite::Connection, sql: &str) -> String {
        let mut st = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let unbound = std::iter::repeat_n("x", st.parameter_count());
        st.query_map(rusqlite::params_from_iter(unbound), |r| {
            r.get::<_, String>(3)
        })
        .unwrap()
        .map(|step| step.unwrap())
        .collect::<Vec<_>>()
        .join("; ")
    }

    #[test]
    fn context_queries_read_an_index_in_order() {
        // Session-start latency must not grow with the project: each query walks an index and
        // stops at its limit. Ordered by importance, the index order is the display order, so
        // nothing is sorted. The handoff and recent-decision plans keep a sort step: `status IN
        // (2 values)` gives two `created_at`-ordered index ranges, which SQLite merges and leaves
        // once the limit is reached (see `context_query_work_does_not_grow_with_the_project`).
        let (_d, c, _) = setup("app");
        let mut wrong = Vec::new();
        for (name, sql, index, merges) in [
            ("any live", any_live_sql(), "memories_project_kind", false),
            (
                "last handoff",
                section_sql(LAST_HANDOFF),
                "memories_project_kind",
                true,
            ),
            (
                "warnings",
                section_sql(WARNINGS),
                "memories_project_kind_importance",
                false,
            ),
            (
                "key memories",
                section_sql(KEY_MEMORIES),
                "memories_project_importance",
                false,
            ),
            (
                "recent decisions",
                section_sql(RECENT_DECISIONS),
                "memories_project_kind",
                true,
            ),
            (
                "recent explicit decisions",
                section_sql(RECENT_EXPLICIT_DECISIONS),
                "memories_project_kind",
                true,
            ),
            (
                "preferences",
                section_sql(PREFERENCES),
                "memories_project_kind_importance",
                false,
            ),
        ] {
            let plan = query_plan(&c, &sql);
            if !plan.contains(&format!("INDEX {index} ("))
                || (!merges && plan.contains("TEMP B-TREE"))
            {
                wrong.push(format!("{name}: {plan}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// Virtual-machine steps for one run of `sql`, which must return rows.
    fn vm_steps(c: &rusqlite::Connection, sql: &str, args: &[&dyn ToSql]) -> i32 {
        let mut st = c.prepare(sql).unwrap();
        let rows = st.query_map(args, |r| r.get::<_, i64>(0)).unwrap().count();
        assert!(rows > 0, "no rows: {sql}");
        st.get_status(rusqlite::StatementStatus::VmStep)
    }

    #[test]
    fn context_query_work_does_not_grow_with_the_project() {
        let (_d, c, small) = setup("small");
        let large = project(&c, "large");
        c.execute_batch("BEGIN").unwrap();
        for (p, per_kind) in [(&small, 10), (&large, 300)] {
            for i in 0..per_kind {
                for kind in [
                    Kind::Handoff,
                    Kind::Warning,
                    Kind::Decision,
                    Kind::Preference,
                    Kind::Note,
                ] {
                    // Every importance and both live statuses, in the same mix in both projects.
                    let imp = u8::try_from(i % 5 + 1).unwrap();
                    let (_, seq) = put(&c, p, input(kind, imp, &format!("{} {i}", kind.as_str())));
                    if i % 2 == 0 {
                        memories::set_status_by_seq(&c, seq, Status::Active).unwrap();
                    }
                }
            }
        }
        c.execute_batch("COMMIT").unwrap();
        let (since, limit) = ("2000-01-01T00:00:00.000Z", 10_i64);
        let mut counts = Vec::new();
        let mut grows = false;
        for (name, sql) in [
            ("any live", any_live_sql()),
            ("last handoff", section_sql(LAST_HANDOFF)),
            ("warnings", section_sql(WARNINGS)),
            ("key memories", section_sql(KEY_MEMORIES)),
            ("recent decisions", section_sql(RECENT_DECISIONS)),
            (
                "recent explicit decisions",
                section_sql(RECENT_EXPLICIT_DECISIONS),
            ),
            ("preferences", section_sql(PREFERENCES)),
        ] {
            let steps = |p: &projects::ResolvedProject| {
                let pid = p.id.as_str();
                match (sql.contains("?2"), sql.contains("LIMIT")) {
                    (true, _) => vm_steps(&c, &sql, &[&pid, &since, &limit]),
                    (false, true) => vm_steps(&c, &sql, &[&pid, &limit]),
                    (false, false) => vm_steps(&c, &sql, &[&pid]),
                }
            };
            let (few, many) = (steps(&small), steps(&large));
            // 30 times the rows: reading or sorting all of them would take about 30 times the steps.
            grows |= many > 2 * few;
            counts.push(format!(
                "{name}: {few} steps for 50 memories, {many} for 1,500"
            ));
        }
        assert!(!grows, "{}", counts.join("\n"));
    }

    #[test]
    fn open_review_items_add_a_last_section_and_none_adds_nothing() {
        let (_d, c, app) = setup("app");
        put(&c, &app, input(Kind::Decision, 5, "Rust single binary"));
        let none = build(&c, &app, 1_200, at(NOW)).unwrap();
        assert!(!none.contains("## Review"), "{none}");
        for key in ["a", "b"] {
            crate::store::reviews::create(
                &c,
                &crate::store::reviews::NewReview {
                    kind: crate::store::reviews::ReviewType::Merge,
                    payload: serde_json::json!({}),
                    confidence: None,
                    dedupe_key: Some(key.into()),
                },
            )
            .unwrap();
        }
        let text = build(&c, &app, 1_200, at(NOW)).unwrap();
        assert!(text.contains("2 item(s) wait for a decision"), "{text}");
        assert!(
            text.trim_end()
                .lines()
                .rev()
                .nth(1)
                .unwrap()
                .starts_with("## Review"),
            "the Review section comes last:\n{text}"
        );
        // A budget too small for it leaves it out rather than overrun.
        let tiny = build(&c, &app, 30, at(NOW)).unwrap();
        assert!(!tiny.contains("## Review"), "{tiny}");
    }

    /// A distilled memory (SP2 spec §6.5); `judged`: its judge stage is over.
    fn distilled(
        c: &rusqlite::Connection,
        p: &projects::ResolvedProject,
        mut i: memories::NewMemoryInput,
        judged: bool,
    ) -> String {
        i.origin = Origin::Distill;
        let (id, seq) = put(c, p, i);
        if judged {
            c.execute(
                "UPDATE memories SET judge_state = 'done' WHERE seq = ?1",
                [seq],
            )
            .unwrap();
        }
        id
    }

    /// SP2 spec §6.6: explicit decisions come first, distilled ones fill the places left, newest
    /// first, marked `(auto)`. A distilled memory the judge has not finished is not shown.
    #[test]
    fn recent_decisions_list_agent_decisions_first() {
        let (_d, c, app) = setup("app");
        let decision = |text: &str, created: &str| {
            // Importance 2: below the key-memories fallback, so only this section shows it.
            let mut i = input(Kind::Decision, 2, text);
            i.created_at = Some(created.into());
            i
        };
        let mut auto = Vec::new();
        for (n, day) in [(1, "05"), (2, "08"), (3, "11"), (4, "12")] {
            auto.push(distilled(
                &c,
                &app,
                decision(
                    &format!("auto decision {n}"),
                    &format!("2026-10-{day}T09:00:00.000Z"),
                ),
                true,
            ));
        }
        distilled(
            &c,
            &app,
            decision("unjudged auto decision", "2026-10-13T09:00:00.000Z"),
            false,
        );
        let (old, _) = put(
            &c,
            &app,
            decision("explicit decision old", "2026-10-02T09:00:00.000Z"),
        );
        let (newer, _) = put(
            &c,
            &app,
            decision("explicit decision new", "2026-10-06T09:00:00.000Z"),
        );
        let text = build(&c, &app, 2_000, at(NOW)).unwrap();
        let (_, section) = text.split_once("## Recent decisions\n").unwrap();
        let lines: Vec<&str> = section
            .lines()
            .take_while(|l| l.starts_with("- "))
            .collect();
        let want = [
            format!("- [decision] explicit decision new ({newer})"),
            format!("- [decision] explicit decision old ({old})"),
            format!("- [decision] auto decision 4 ({}) (auto)", auto[3]),
            format!("- [decision] auto decision 3 ({}) (auto)", auto[2]),
            format!("- [decision] auto decision 2 ({}) (auto)", auto[1]),
        ];
        assert_eq!(lines, want, "{text}");
        assert!(!text.contains("auto decision 1"), "five at most:\n{text}");
        assert!(!text.contains("unjudged"), "{text}");

        // Explicit decisions that fill the section leave no place for distilled ones.
        let other = project(&c, "other");
        distilled(
            &c,
            &other,
            decision("auto decision newest", "2026-10-13T10:00:00.000Z"),
            true,
        );
        for n in 0..5 {
            put(
                &c,
                &other,
                decision(&format!("explicit {n}"), "2026-10-03T09:00:00.000Z"),
            );
        }
        let text = build(&c, &other, 2_000, at(NOW)).unwrap();
        assert_eq!(text.matches("- [decision] explicit ").count(), 5, "{text}");
        assert!(!text.contains("auto decision newest"), "{text}");

        // An explicit decision already shown under Key memories is skipped, by both queries:
        // the newest decision of all, it uses up a row of each, and the places it leaves are
        // still filled (the limit counts the rows shown earlier).
        let third = project(&c, "third");
        let mut key = decision("key decision", "2026-10-12T09:00:00.000Z");
        key.importance = Some(5);
        let (key, _) = put(&c, &third, key);
        let (e2, _) = put(
            &c,
            &third,
            decision("explicit two", "2026-10-11T09:00:00.000Z"),
        );
        let (e1, _) = put(
            &c,
            &third,
            decision("explicit one", "2026-10-10T09:00:00.000Z"),
        );
        let mut auto = Vec::new();
        for (n, day) in [(4, "09"), (3, "08"), (2, "07"), (1, "06")] {
            auto.push(distilled(
                &c,
                &third,
                decision(
                    &format!("auto pick {n}"),
                    &format!("2026-10-{day}T09:00:00.000Z"),
                ),
                true,
            ));
        }
        let text = build(&c, &third, 2_000, at(NOW)).unwrap();
        let (_, keys) = text.split_once("## Key memories\n").unwrap();
        assert!(
            keys.starts_with(&format!("- [decision] key decision ({key})\n")),
            "{text}"
        );
        let (_, section) = text.split_once("## Recent decisions\n").unwrap();
        let lines: Vec<&str> = section
            .lines()
            .take_while(|l| l.starts_with("- "))
            .collect();
        let want = [
            format!("- [decision] explicit two ({e2})"),
            format!("- [decision] explicit one ({e1})"),
            format!("- [decision] auto pick 4 ({}) (auto)", auto[0]),
            format!("- [decision] auto pick 3 ({}) (auto)", auto[1]),
            format!("- [decision] auto pick 2 ({}) (auto)", auto[2]),
        ];
        assert_eq!(lines, want, "{text}");
        assert_eq!(text.matches(&key).count(), 1, "{text}");
    }

    /// SP2 spec §6.6: the key-memories fallback (importance 3) is the explicit memories' own;
    /// every other section shows a judged distilled memory, marked, and hides an unjudged one.
    #[test]
    fn the_briefing_marks_distilled_memories_and_hides_unjudged_ones() {
        let (_d, c, app) = setup("app");
        let auto_fact = distilled(&c, &app, input(Kind::Fact, 3, "auto fact three"), true);
        put(&c, &app, input(Kind::Fact, 3, "explicit fact three"));
        let warning = distilled(
            &c,
            &app,
            input(Kind::Warning, 2, "auto warning\nwhy it matters"),
            true,
        );
        distilled(&c, &app, input(Kind::Warning, 2, "hidden warning"), false);
        let handoff = distilled(
            &c,
            &app,
            input(Kind::Handoff, 2, "Handoff: auto state\nnext: more"),
            true,
        );
        let text = build(&c, &app, 2_000, at(NOW)).unwrap();
        let (_, key) = text.split_once("## Key memories").unwrap();
        let key = key.split("\n## ").next().unwrap();
        assert!(key.contains("explicit fact three"), "{text}");
        assert!(!text.contains("auto fact three"), "{text}");
        assert!(!text.contains(&auto_fact), "{text}");
        assert!(
            text.contains(&format!(
                "- [warning] auto warning — why it matters ({warning}) (auto)\n"
            )),
            "{text}"
        );
        assert!(!text.contains("hidden warning"), "{text}");
        // The last handoff stays the newest, distilled or not, marked on its first line.
        assert!(
            text.contains(&format!("({handoff}) (auto)\nHandoff: auto state")),
            "{text}"
        );
        // A project whose only memory waits for the judge is not empty: it is only not shown.
        let other = project(&c, "other");
        distilled(&c, &other, input(Kind::Note, 2, "a waiting note"), false);
        let text = build(&c, &other, 2_000, at(NOW)).unwrap();
        assert!(!text.contains("No memories yet"), "{text}");
        assert!(!text.contains("a waiting note"), "{text}");
    }

    fn diary(c: &rusqlite::Connection, p: &projects::ResolvedProject, title: &str, created: &str) {
        let mut i = input(Kind::Diary, 3, &format!("{title}\nwhat happened that day"));
        i.title = Some(title.into());
        i.created_at = Some(created.into());
        put(c, p, i);
    }

    fn review_items(c: &rusqlite::Connection, prefix: &str, n: usize) {
        for key in 0..n {
            crate::store::reviews::create(
                c,
                &crate::store::reviews::NewReview {
                    kind: crate::store::reviews::ReviewType::Merge,
                    payload: serde_json::json!({}),
                    confidence: None,
                    dedupe_key: Some(format!("{prefix}{key}")),
                },
            )
            .unwrap();
        }
    }

    #[test]
    fn recent_diary_lists_the_newest_non_checkpoint_entries() {
        let (_d, c, app) = setup("app");
        for day in 1..=7 {
            diary(
                &c,
                &app,
                &format!("Diary 2026-10-0{day}: topic{day}"),
                &format!("2026-10-0{day}T09:00:00.000Z"),
            );
        }
        diary(
            &c,
            &app,
            "Diary 2026-10-09: checkpoint",
            "2026-10-09T09:00:00.000Z",
        );
        let mut tagged = input(Kind::Diary, 3, "auto-save body");
        tagged.title = Some("Diary 2026-10-10: autosave".into());
        tagged.topics = vec!["checkpoint".into()];
        tagged.created_at = Some("2026-10-10T09:00:00.000Z".into());
        put(&c, &app, tagged);

        let text = build(&c, &app, 1_200, at(NOW)).unwrap();
        let pos = |s: &str| {
            text.find(s)
                .unwrap_or_else(|| panic!("missing {s}:\n{text}"))
        };
        assert!(pos("## Recent diary") < pos("topic7"), "{text}");
        assert!(pos("topic7") < pos("topic6"), "newest first:\n{text}");
        assert!(pos("topic3") > pos("topic4"), "{text}");
        assert!(
            !text.contains("topic2") && !text.contains("topic1"),
            "at most 5:\n{text}"
        );
        assert!(!text.contains("checkpoint"), "{text}");
        assert!(!text.contains("autosave"), "{text}");
        assert!(text.contains("what happened that day"), "{text}");
        // Inside the budget it is the first to shrink: a tight budget drops entries, never overruns.
        let tight = build(&c, &app, 40, at(NOW)).unwrap();
        assert!(estimate_tokens(&tight) <= 55, "{tight}");
    }

    #[test]
    fn recent_diary_comes_after_preferences_and_before_review_and_is_absent_without_diaries() {
        let (_d, c, app) = setup("app");
        put(&c, &app, input(Kind::Decision, 5, "Rust single binary"));
        let none = build(&c, &app, 1_200, at(NOW)).unwrap();
        assert!(!none.contains("Recent diary"), "{none}");
        let global = projects::upsert_project(&c, &ProjectRef::global()).unwrap();
        put(&c, &global, input(Kind::Preference, 4, "Reply in Thai"));
        diary(
            &c,
            &app,
            "Diary 2026-10-05: wiring",
            "2026-10-05T09:00:00.000Z",
        );
        review_items(&c, "a", 1);
        let text = build(&c, &app, 1_200, at(NOW)).unwrap();
        let pos = |s: &str| {
            text.find(s)
                .unwrap_or_else(|| panic!("missing {s}:\n{text}"))
        };
        assert!(
            pos("## Your preferences") < pos("## Recent diary"),
            "{text}"
        );
        assert!(pos("## Recent diary") < pos("## Review"), "{text}");
    }

    #[test]
    fn only_checkpoint_diaries_give_no_diary_section() {
        let (_d, c, app) = setup("app");
        diary(
            &c,
            &app,
            "Diary 2026-10-05: checkpoint",
            "2026-10-05T09:00:00.000Z",
        );
        let text = build(&c, &app, 1_200, at(NOW)).unwrap();
        assert!(!text.contains("Recent diary"), "{text}");
    }

    #[test]
    fn review_line_asks_the_user_only_for_a_handful_of_items() {
        let (_d, c, app) = setup("app");
        review_items(&c, "a", 3);
        let few = build(&c, &app, 1_200, at(NOW)).unwrap();
        assert!(few.contains("3 item(s) wait for a decision"), "{few}");
        assert!(few.contains("ask the user"), "{few}");
        review_items(&c, "b", 11);
        let many = build(&c, &app, 1_200, at(NOW)).unwrap();
        assert!(
            many.contains("14 decisions wait in `alice review` (handle them when convenient)"),
            "{many}"
        );
        assert!(!many.contains("ask the user"), "{many}");
    }
}
