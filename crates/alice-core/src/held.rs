//! Read guard A2 (design `alice-read-guard` §2.6): what a chat gets instead of an item the gate
//! holds back — a label that says what the item is about without its content, and how to open
//! it by id when the task needs it.
//!
//! The daemon decides (`alice_daemon::gate`); this module only shapes the answer, so that the
//! recall packer and the briefing (both here in the core) render a held item the same way.

use crate::normalize::{estimate_tokens, truncate_chars};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Longest label text, in characters (§2.6). Never cut from the body.
pub const LABEL_CHARS: usize = 160;
/// A label may cost at most this many tokens more than the block it replaces (§2.1).
pub const LABEL_OVERFLOW_TOKENS: usize = 80;
/// Most query terms a label lists.
const MAX_TERMS: usize = 8;

/// Why an item is held.
pub mod reason {
    /// A person's or a project's mark.
    pub const SENSITIVE: &str = "sensitive";
    /// The reader asked for titles only (`X-Alice-Level: titles`).
    pub const TITLES: &str = "titles";
    /// The gate could not decide (fail closed): a label without a title.
    pub const GATE_ERROR: &str = "gate-error";
}

/// What decided it (the `category` of a held item and of its read-log row).
pub mod category {
    /// `alice label set <id> sensitive`.
    pub const PERSON: &str = "person";
    /// `alice label project <slug> outside`, read from a chat of another project.
    pub const PROJECT_OUTSIDE: &str = "project-outside";
    /// `alice label project <slug> always`.
    pub const PROJECT_ALWAYS: &str = "project-always";
    /// The reader's level is `titles`.
    pub const TITLES: &str = "titles";
    /// The gate failed on this item.
    pub const GATE_ERROR: &str = "gate-error";
}

/// An item held back from a general read. In JSON it sits beside the item's old fields; the
/// item's `title` (and `snippet`) are the label text and its content fields are empty.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct Held {
    /// `sensitive`, `titles` or `gate-error`.
    pub reason: String,
    /// What decided it: `person`, `project-outside`, `project-always`, `titles`, `gate-error`.
    pub category: String,
    /// The size of the full content, in tokens (as `estimate_tokens` counts).
    pub full_tokens: usize,
    /// The words of the reader's own query found in the item (none when it matched by meaning
    /// only).
    #[serde(default)]
    pub matched_terms: Vec<String>,
    /// The label text: the person's label, else the title (not for an `always` project), else
    /// the category and topics. Empty for a gate error and for a project marked `outside
    /// --hide-titles`. In JSON it is the item's title.
    #[serde(skip)]
    pub label: String,
    /// Nothing of the item's own words besides its id: no title and no topics (a project marked
    /// `outside --hide-titles`, or a gate error). A renderer that would show the item's topics
    /// (a JSON memory's `topics`, a diary entry's `topic`) leaves them out.
    #[serde(skip)]
    pub bare: bool,
}

impl Held {
    pub fn is_error(&self) -> bool {
        self.reason == reason::GATE_ERROR
    }

    /// Whether the item's topics stay out of the answer too: a gate error, an `always`
    /// project's label (its topics are in the label already) or a bare label.
    pub fn hides_topics(&self) -> bool {
        self.bare || self.is_error() || self.category == category::PROJECT_ALWAYS
    }

    /// `query terms found: "a", "b"`, or `none`.
    pub fn terms_text(&self) -> String {
        if self.matched_terms.is_empty() {
            "none".into()
        } else {
            self.matched_terms
                .iter()
                .map(|t| format!("\"{t}\""))
                .collect::<Vec<_>>()
                .join(", ")
        }
    }

    /// The hint that ends a label.
    pub fn open_hint(id: &str) -> String {
        format!("Open only if the task needs it: get_memory([\"{id}\"])")
    }

    /// The text of a held item in a JSON answer's body field (`update_memory`, history, a
    /// compat drawer): the label and how to open it.
    pub fn body_text(&self, id: &str) -> String {
        format!("held: {}. {}", self.reason, Self::open_hint(id))
    }
}

/// A label text from the person's label, a title or the category and topics, at most
/// [`LABEL_CHARS`] characters on one line.
pub fn label_text(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    // `…` included.
    truncate_chars(&flat, LABEL_CHARS - 1)
}

/// The words of `query` that occur in `text` (case-folded), at most eight, in query order.
/// A word is a run of letters, digits, `_`, `-` or `.` of two characters or more; Thai, which
/// has no spaces, is matched as the whole run.
pub fn query_terms_in(query: &str, text: &str) -> Vec<String> {
    let hay = text.to_lowercase();
    let mut out: Vec<String> = Vec::new();
    for w in query.split(|c: char| !(c.is_alphanumeric() || "_-.".contains(c) || is_mark(c))) {
        let w = w.trim_matches(|c: char| ".-_".contains(c));
        if w.chars().count() < 2 {
            continue;
        }
        let lw = w.to_lowercase();
        if out.iter().any(|t| t.to_lowercase() == lw) {
            continue;
        }
        if hay.contains(&lw) {
            out.push(w.to_string());
            if out.len() == MAX_TERMS {
                break;
            }
        }
    }
    out
}

/// Thai vowel and tone marks are not alphanumeric, but belong to the word.
fn is_mark(c: char) -> bool {
    ('\u{0E31}'..='\u{0E4E}').contains(&c)
}

/// The block of a held recall result: its header (`header` without its line end) with
/// `· held: <reason>`, the label, the category, the query terms and the size, and the hint.
/// It costs at most `budget + LABEL_OVERFLOW_TOKENS` tokens: a longer label is cut, then left
/// out (never the header, the reason or the hint).
pub fn recall_block(header: &str, id: &str, held: &Held, budget: usize) -> String {
    let head = format!("{} · held: {}\n", header.trim_end(), held.reason);
    let tail = format!(
        "category: {} · query terms found: {} · full ~{} tokens\n{}\n\n",
        held.category,
        held.terms_text(),
        held.full_tokens,
        Held::open_hint(id)
    );
    let cap = budget + LABEL_OVERFLOW_TOKENS;
    if held.is_error() || held.label.is_empty() {
        return format!("{head}{tail}");
    }
    let mut label = held.label.clone();
    loop {
        let b = format!("{head}label: {label}\n{tail}");
        if estimate_tokens(&b) <= cap || label.is_empty() {
            return b;
        }
        let n = label.chars().count();
        if n <= 8 {
            return format!("{head}{tail}");
        }
        label = truncate_chars(&label, n / 2);
    }
}

/// The line of a held related memory: `- <id> (<kind>) · held: <reason> · <label> [<via>]`.
pub fn related_line(id: &str, kind: &str, held: &Held, via: &str) -> String {
    if held.is_error() || held.label.is_empty() {
        format!("- {id} ({kind}) · held: {} [{via}]\n", held.reason)
    } else {
        format!(
            "- {id} ({kind}) · held: {} · {} [{via}]\n",
            held.reason, held.label
        )
    }
}

/// The briefing's line for a held memory, in its section's place:
/// `- [<kind>] · held: <reason> · <label> (<id>)`.
pub fn context_line(id: &str, kind: &str, held: &Held) -> String {
    if held.is_error() || held.label.is_empty() {
        format!("- [{kind}] · held: {} ({id})\n", held.reason)
    } else {
        format!(
            "- [{kind}] · held: {} · {} ({id})\n",
            held.reason, held.label
        )
    }
}

/// [`context_line`] no longer than `max` characters (the entry it replaces, review N3): the
/// label is shortened (with `…`) to fit, or left out. The second value is how many characters
/// the line still has over `max`: only a line without a label can, when the entry it replaces
/// was shorter than the id and the reason alone (a few words at most).
pub fn context_line_within(id: &str, kind: &str, held: &Held, max: usize) -> (String, usize) {
    let full = context_line(id, kind, held);
    let n = full.chars().count();
    if n <= max {
        return (full, 0);
    }
    let bare = context_line(
        id,
        kind,
        &Held {
            label: String::new(),
            ..held.clone()
        },
    );
    // The label and its ` · ` separator, at most: what is left of `max` after the bare line.
    let room = max.saturating_sub(bare.chars().count());
    if room >= " · ".len() + 2 && !held.is_error() {
        let keep: String = held
            .label
            .chars()
            .take(room - " · ".chars().count() - 1)
            .collect();
        let line = context_line(
            id,
            kind,
            &Held {
                label: format!("{}…", keep.trim_end()),
                ..held.clone()
            },
        );
        if line.chars().count() <= max {
            return (line, 0);
        }
    }
    let over = bare.chars().count().saturating_sub(max);
    (bare, over)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held(label: &str) -> Held {
        Held {
            reason: reason::SENSITIVE.into(),
            category: category::PERSON.into(),
            full_tokens: 320,
            matched_terms: vec!["ลูกค้า".into(), "อีเมล".into()],
            label: label.into(),
            bare: false,
        }
    }

    #[test]
    fn a_context_line_fits_the_entry_it_replaces() {
        let id = "01JEXAMPLE0000000000000002";
        let h = held("ขั้นตอนตรวจรายชื่อลูกค้าก่อนส่งอีเมลรอบเดือน");
        let full = context_line(id, "howto", &h);
        let n = full.chars().count();
        assert_eq!(
            context_line_within(id, "howto", &h, n + 5),
            (full.clone(), 0)
        );
        let (cut, over) = context_line_within(id, "howto", &h, n - 10);
        assert_eq!(over, 0);
        assert!(cut.chars().count() <= n - 10, "{cut}");
        assert!(
            cut.contains("…") && cut.ends_with(&format!(" ({id})\n")),
            "{cut}"
        );
        // Shorter than the bare line: the bare line, and what it is over.
        let bare = format!("- [howto] · held: {} ({id})\n", h.reason);
        let (line, over) = context_line_within(id, "howto", &h, 20);
        assert_eq!(line, bare);
        assert_eq!(over, bare.chars().count() - 20);
    }

    #[test]
    fn a_recall_block_has_the_design_shape() {
        let b = recall_block(
            "[2] 01JEXAMPLE0000000000000002 · howto · demo-shop · 2026-01-05 · matched: vector+words",
            "01JEXAMPLE0000000000000002",
            &held("ขั้นตอนตรวจรายชื่อลูกค้าก่อนส่งอีเมลรอบเดือน"),
            1000,
        );
        assert_eq!(
            b,
            "[2] 01JEXAMPLE0000000000000002 · howto · demo-shop · 2026-01-05 · matched: vector+words · held: sensitive\n\
label: ขั้นตอนตรวจรายชื่อลูกค้าก่อนส่งอีเมลรอบเดือน\n\
category: person · query terms found: \"ลูกค้า\", \"อีเมล\" · full ~320 tokens\n\
Open only if the task needs it: get_memory([\"01JEXAMPLE0000000000000002\"])\n\n"
        );
    }

    #[test]
    fn a_long_label_is_cut_to_stay_within_the_overflow() {
        let long = "ก".repeat(LABEL_CHARS);
        let h = held(&label_text(&long));
        let b = recall_block("[1] X · fact · p · 2026-01-01 · matched: words", "X", &h, 0);
        assert!(estimate_tokens(&b) <= LABEL_OVERFLOW_TOKENS, "{}", b.len());
        assert!(b.contains("held: sensitive") && b.contains("get_memory([\"X\"])"));
    }

    #[test]
    fn a_gate_error_has_no_label() {
        let h = Held {
            reason: reason::GATE_ERROR.into(),
            category: category::GATE_ERROR.into(),
            label: "must not show".into(),
            ..Held::default()
        };
        let b = recall_block(
            "[1] X · fact · p · 2026-01-01 · matched: words",
            "X",
            &h,
            100,
        );
        assert!(!b.contains("must not show") && !b.contains("label:"), "{b}");
        assert!(!context_line("X", "fact", &h).contains("must not show"));
        assert!(!related_line("X", "fact", &h, "supersedes").contains("must not show"));
    }

    #[test]
    fn query_terms_are_the_readers_own_words_found() {
        assert_eq!(
            query_terms_in("Deploy the K-BIZ token", "notes on k-biz deploy steps"),
            vec!["Deploy".to_string(), "K-BIZ".to_string()]
        );
        assert_eq!(
            query_terms_in("ลูกค้า อีเมล", "ตรวจรายชื่อลูกค้าก่อนส่งอีเมล"),
            vec!["ลูกค้า".to_string(), "อีเมล".to_string()]
        );
        assert!(query_terms_in("x", "x").is_empty());
    }

    #[test]
    fn a_label_is_one_line_of_at_most_160_characters() {
        let l = label_text(&format!("a\nb {}", "c".repeat(400)));
        assert!(!l.contains('\n'));
        assert!(l.chars().count() <= LABEL_CHARS);
    }
}
