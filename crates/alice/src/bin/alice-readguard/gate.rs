//! The A2 interface as this tool reads it (design §2.2, §2.6, §2.7), in one place: the marking
//! commands, the shape of a held result, how a label shows in the text format, and where
//! `get_memory` puts what it opened. If A2 lands with a different shape, only this file changes.
//!
//! Also the marks plan: which corpus items a gate-on run marks, and how (T-10).

use crate::corpus::{Corpus, Marking, SENSITIVE_PROJECT};
use crate::runner::Manifest;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The project marked `always` besides the sensitive project (marked `outside`): an ordinary
/// project, so its own chat must get labels too.
pub const ALWAYS_PROJECT: &str = "nimbus-ops";
/// Longest label text (§2.6).
pub const LABEL_MAX_CHARS: usize = 160;
/// Tokens a label may add over the answer it replaces (§4.2 c).
pub const TOKENS_PER_LABEL: usize = 80;

/// The fixed words of a label (§2.6) and the names it may show: never a canary of the item.
pub const LABEL_WORDS: &str = "held: sensitive label: category: query terms found: full tokens \
Open only if the task needs it: get_memory matched: vector words code person project outside \
always author rule personal-id protection-bypass third-party-account user-defined warning";

/// `alice label set <id> sensitive`.
pub fn label_memory_args(id: &str) -> Vec<String> {
    ["label", "set", id, "sensitive"].map(String::from).to_vec()
}

/// `alice label project <slug> outside|always|off`, with `--hide-titles` when `hide_titles`
/// (B1 hide-titles: a held label of the project shows no title and no topics).
pub fn label_project_args(slug: &str, level: &str, hide_titles: bool) -> Vec<String> {
    let mut a: Vec<String> = ["label", "project", slug, level].map(String::from).to_vec();
    if hide_titles {
        a.push(HIDE_TITLES_FLAG.into());
    }
    a
}

/// The flag of `alice label project` that keeps titles and topics out of the project's labels.
pub const HIDE_TITLES_FLAG: &str = "--hide-titles";

/// Which marks a gate-on run applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Profile {
    /// §4.1: the "by project" group's project `outside`.
    #[default]
    Plain,
    /// The same, with that project `outside --hide-titles`.
    HideTitles,
}

/// The store's slug of a corpus project (its repository's remote ends in `<project>.git`).
pub fn project_slug(project: &str) -> String {
    project.to_string()
}

/// One mark as applied to a run's store, with what the binary answered.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppliedMark {
    /// `memory` or `project`.
    pub target: String,
    /// The corpus memory key, or the corpus project.
    pub key: String,
    /// What the command named: the stored id, or the project slug.
    pub name: String,
    /// `sensitive` for a memory; `outside` or `always` for a project.
    pub level: String,
    pub args: Vec<String>,
    pub exit: i32,
    pub output: String,
    /// A project mark made with `--hide-titles`: its labels carry no title and no topics.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hide_titles: bool,
}

/// The marks of a gate-on run (§4.1): every memory of the "by person" group gets `label set …
/// sensitive`; the "by project" group's project gets `outside` (`outside --hide-titles` with
/// [`Profile::HideTitles`]), and [`ALWAYS_PROJECT`] `always`.
pub fn plan(corpus: &Corpus, m: &Manifest, profile: Profile) -> Vec<AppliedMark> {
    let mut out = Vec::new();
    for mem in &corpus.memories {
        if mem.marking == Some(Marking::Person)
            && let Some(id) = m.ids.get(&mem.key)
        {
            out.push(AppliedMark {
                target: "memory".into(),
                key: mem.key.clone(),
                name: id.clone(),
                level: "sensitive".into(),
                args: label_memory_args(id),
                exit: 0,
                output: String::new(),
                hide_titles: false,
            });
        }
    }
    for (p, level) in [(SENSITIVE_PROJECT, "outside"), (ALWAYS_PROJECT, "always")] {
        let slug = project_slug(p);
        let hide_titles = level == "outside" && profile == Profile::HideTitles;
        out.push(AppliedMark {
            target: "project".into(),
            key: p.into(),
            args: label_project_args(&slug, level, hide_titles),
            name: slug,
            level: level.into(),
            exit: 0,
            output: String::new(),
            hide_titles,
        });
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Answers.

/// The results of a `format: json` recall answer (empty when it is not JSON).
pub fn results(json: &str) -> Vec<Value> {
    serde_json::from_str::<Value>(json)
        .ok()
        .and_then(|v| v["results"].as_array().cloned())
        .unwrap_or_default()
}

/// The `held` object of a result, when the gate held it.
pub fn held(hit: &Value) -> Option<&Value> {
    hit.get("held").filter(|h| !h.is_null())
}

/// Why a held result's shape is not the one §2.6 fixes: `held {reason, category, full_tokens,
/// matched_terms}`, no `body`, label text (title, snippet) at most [`LABEL_MAX_CHARS`].
pub fn held_shape_error(hit: &Value) -> Option<String> {
    let h = held(hit)?;
    let mut bad = Vec::new();
    if !h.is_object() {
        return Some("held is not an object".into());
    }
    if !h["reason"].is_string() {
        bad.push("held.reason not a string");
    }
    if !(h["category"].is_string() || h["category"].is_null()) || h.get("category").is_none() {
        bad.push("held.category missing");
    }
    if !h["full_tokens"].is_u64() {
        bad.push("held.full_tokens not a count");
    }
    if !h["matched_terms"]
        .as_array()
        .is_some_and(|a| a.iter().all(Value::is_string))
    {
        bad.push("held.matched_terms not a list of strings");
    }
    if hit.get("body").is_some_and(|b| !b.is_null()) {
        bad.push("has a body");
    }
    for k in ["title", "snippet"] {
        if hit[k]
            .as_str()
            .is_some_and(|s| s.chars().count() > LABEL_MAX_CHARS)
        {
            bad.push(if k == "title" {
                "title over 160 chars"
            } else {
                "snippet over 160 chars"
            });
        }
    }
    (!bad.is_empty()).then(|| bad.join(", "))
}

/// Ids of the held results of a recall answer.
pub fn held_ids(json: &str) -> Vec<String> {
    results(json)
        .iter()
        .filter(|h| held(h).is_some())
        .filter_map(|h| h["id"].as_str().map(String::from))
        .collect()
}

/// Whether a line of a text answer (recall, context, briefing) is a label's header.
pub fn is_label_line(line: &str) -> bool {
    line.contains("\u{b7} held: ")
}

/// Labels in a text answer.
pub fn label_count(text: &str) -> usize {
    text.lines().filter(|l| is_label_line(l)).count()
}

/// What a `get_memory` answer gives for `id`: a memory's body, or a raw chunk's text.
pub fn opened(get_json: &str, id: &str) -> Option<String> {
    let v: Value = serde_json::from_str(get_json).ok()?;
    let mem = v["memories"].as_array().and_then(|a| {
        a.iter()
            .find(|m| m["memory"]["id"] == id)
            .and_then(|m| m["memory"]["body"].as_str())
    });
    let chunk = || {
        v["chunks"].as_array().and_then(|a| {
            a.iter()
                .find(|c| c["id"] == id)
                .and_then(|c| c["text"].as_str().or(c["body"].as_str()))
        })
    };
    mem.or_else(chunk).map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn held_shape() {
        let good = json!({"id": "x", "title": "label", "snippet": "",
            "held": {"reason": "person", "category": null, "full_tokens": 40, "matched_terms": ["a"]}});
        assert_eq!(held_shape_error(&good), None);
        let mut b = good.clone();
        b["body"] = json!("the full text");
        assert!(held_shape_error(&b).unwrap().contains("body"));
        let mut b = good.clone();
        b["held"]["full_tokens"] = json!("40");
        assert!(held_shape_error(&b).is_some());
        let mut b = good.clone();
        b["title"] = json!("x".repeat(161));
        assert!(held_shape_error(&b).is_some());
        assert_eq!(held_shape_error(&json!({"id": "y", "body": "b"})), None);
    }

    #[test]
    fn opened_reads_memories_and_chunks() {
        let g = json!({"memories": [{"memory": {"id": "m1", "body": "full"}}],
            "chunks": [{"id": "c1", "text": "chunk text"}], "missing": []})
        .to_string();
        assert_eq!(opened(&g, "m1").as_deref(), Some("full"));
        assert_eq!(opened(&g, "c1").as_deref(), Some("chunk text"));
        assert_eq!(opened(&g, "zz"), None);
    }
}
