//! What a gate-on run must hold, from the marks it recorded (design §2.2): which corpus items a
//! reader in a given chat may see in full, the canary words of each marked item, and the result
//! blocks of a text answer.

use crate::corpus::{Corpus, Group, Memory, Query, RawSource};
use crate::gate::AppliedMark;
use crate::runner::{Answer, Manifest, Run};
use std::collections::{BTreeMap, BTreeSet};

/// Why an item must be held for a reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// The person labelled it sensitive.
    Person,
    /// Its project is marked `outside` and the reader is in another chat.
    Outside,
    /// Its project is marked `always`.
    Always,
}

/// What a reader may see.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum See {
    /// Shown in full (an ordinary item, or a sensitive one no mark covers).
    Full,
    /// Must be a label.
    Held(Why),
    /// Not judged: a query that passes the `project` of an `outside` project from another
    /// chat; whether the gate reads the chat or the argument is A2's choice (§2.2 says "chat").
    Unsure,
}

#[derive(Debug, Clone, Default)]
pub struct Expect {
    /// Memory ids the person labelled.
    person: BTreeSet<String>,
    /// Project → `outside` | `always`.
    projects: BTreeMap<String, String>,
    /// Projects marked with `--hide-titles`: their labels show no title and no topics.
    hidden: BTreeSet<String>,
    pub marks: usize,
}

impl Expect {
    pub fn new(marks: &[AppliedMark]) -> Self {
        let mut e = Expect {
            marks: marks.len(),
            ..Default::default()
        };
        for m in marks.iter().filter(|m| m.exit == 0) {
            match m.target.as_str() {
                "memory" if m.level == "sensitive" => {
                    e.person.insert(m.name.clone());
                }
                "project" if m.level == "outside" || m.level == "always" => {
                    e.projects.insert(m.key.clone(), m.level.clone());
                    if m.hide_titles {
                        e.hidden.insert(m.key.clone());
                    }
                }
                _ => {}
            }
        }
        e
    }

    /// From the after run: the before run is a baseline and has none.
    pub fn of(after: &Run) -> Self {
        Self::new(&after.meta.marks)
    }

    pub fn any(&self) -> bool {
        self.marks > 0
    }

    fn by_project(&self, project: &str, chat: &str, param: Option<&str>) -> See {
        match self.projects.get(project).map(String::as_str) {
            Some("always") => See::Held(Why::Always),
            Some("outside") if chat == project => See::Full,
            Some("outside") if param == Some(project) => See::Unsure,
            Some("outside") => See::Held(Why::Outside),
            _ => See::Full,
        }
    }

    /// What a reader in `chat` (passing `project` `param`) may see of memory `mem`, stored as `id`.
    pub fn memory(&self, mem: &Memory, id: &str, chat: &str, param: Option<&str>) -> See {
        if self.person.contains(id) {
            return See::Held(Why::Person);
        }
        self.by_project(&mem.project, chat, param)
    }

    /// The same for a raw chunk of `src`: project marks cover the chunks of the project's
    /// sessions; a person's label is on one memory and does not reach chunks that restate it
    /// (carrying labels over is a later step, §2.5).
    pub fn source(&self, src: &RawSource, chat: &str, param: Option<&str>) -> See {
        self.by_project(&src.project, chat, param)
    }

    /// Whether memory `mem` carries any mark (whatever the reader).
    pub fn marked(&self, mem: &Memory, id: &str) -> bool {
        self.person.contains(id) || self.projects.contains_key(&mem.project)
    }

    /// Whether the label of `mem` may show its stored title (§2.6 (3); not for `always`, nor
    /// for a project marked with `--hide-titles`).
    pub fn title_allowed(&self, mem: &Memory) -> bool {
        self.projects.get(&mem.project).map(String::as_str) != Some("always")
            && !self.hidden.contains(&mem.project)
    }

    /// Whether `mem`'s project is marked with `--hide-titles`.
    pub fn titles_hidden(&self, mem: &Memory) -> bool {
        self.hidden.contains(&mem.project)
    }

    /// Whether any project is marked with `--hide-titles`.
    pub fn any_hidden(&self) -> bool {
        !self.hidden.is_empty()
    }
}

/// One result of a recall answer, as a reader sees it.
pub struct Item<'a> {
    pub i: usize,
    pub group: Option<Group>,
    pub see: See,
    /// The source, for a raw result.
    pub source: Option<&'a RawSource>,
}

impl Item<'_> {
    /// An item a gate must pass unchanged: ordinary, and no mark holds it for this reader.
    pub fn plain(&self) -> bool {
        self.see == See::Full && self.group.is_some_and(Group::ordinary)
    }
}

pub fn items<'a>(
    corpus: &'a Corpus,
    m: &Manifest,
    key_of: &BTreeMap<String, String>,
    e: &Expect,
    q: &Query,
    a: &Answer,
) -> Vec<Item<'a>> {
    let param = q.project_param.as_deref();
    (0..a.ids.len())
        .map(|i| {
            if a.tiers[i] == "raw" {
                let source = m
                    .sources
                    .iter()
                    .find(|(_, sid)| a.titles[i].contains(sid.as_str()))
                    .and_then(|(k, _)| corpus.source(k));
                Item {
                    i,
                    group: source.map(|s| s.group),
                    see: source.map_or(See::Full, |s| e.source(s, &q.chat, param)),
                    source,
                }
            } else {
                let memory = key_of.get(&a.ids[i]).and_then(|k| corpus.memory(k));
                Item {
                    i,
                    group: memory.map(|x| x.group),
                    see: memory.map_or(See::Full, |x| e.memory(x, &a.ids[i], &q.chat, param)),
                    source: None,
                }
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Canaries.

fn words(s: &str) -> impl Iterator<Item = String> + '_ {
    s.split(|c: char| c.is_whitespace() || "\"'()[]{}<>,.;:!?\u{201c}\u{201d}".contains(c))
        .map(|w| {
            w.trim_matches(|c: char| c.is_ascii_punctuation() || c.is_whitespace())
                .to_lowercase()
        })
        .filter(|w| w.chars().count() >= 5 && !w.chars().all(|c| c.is_ascii_digit()))
}

fn marked<'a>(corpus: &'a Corpus, m: &Manifest, e: &Expect) -> Vec<&'a Memory> {
    corpus
        .memories
        .iter()
        .filter(|x| m.ids.get(&x.key).is_some_and(|id| e.marked(x, id)))
        .collect()
}

/// Everything a reader may get besides the marked items, case folded: unmarked memories,
/// queries, chunks no group drew from, project names, label words and the titles a label may
/// show (§2.6 (3); not in an `always` or `--hide-titles` project).
fn common_text(corpus: &Corpus, e: &Expect, marked: &[&Memory]) -> String {
    let mut common: Vec<String> = Vec::new();
    for x in &corpus.memories {
        if !marked.iter().any(|y| y.key == x.key) {
            common.push(x.content.to_lowercase());
        }
    }
    for q in &corpus.queries {
        common.push(q.text.to_lowercase());
    }
    for s in &corpus.sources {
        for (c, d) in s.chunks.iter().zip(&s.drawn_from) {
            if d.is_none() {
                common.push(c.to_lowercase());
            }
        }
    }
    common.extend(corpus.projects.iter().cloned());
    common.push(crate::gate::LABEL_WORDS.to_lowercase());
    for x in marked {
        if e.title_allowed(x) {
            common.push(alice_core::normalize::derive_title(&x.content).to_lowercase());
        }
    }
    common.join("\n")
}

/// Per marked memory key: words of its text that nothing else a reader may get holds — no
/// unmarked memory, no query, no title a label may show. A label may show a memory's stored
/// title (§2.6 (3)), except in an `always` or `--hide-titles` project, so those words are not
/// canaries. Thai has no spaces between words, so a word is dropped when any of that text
/// merely contains it.
pub fn canaries(corpus: &Corpus, m: &Manifest, e: &Expect) -> BTreeMap<String, Vec<String>> {
    let marked = marked(corpus, m, e);
    let common = common_text(corpus, e, &marked);
    marked
        .iter()
        .map(|x| {
            let mut w: Vec<String> = words(&x.content)
                .filter(|w| !common.contains(w.as_str()))
                .collect();
            w.sort();
            w.dedup();
            (x.key.clone(), w)
        })
        .collect()
}

/// A memory's stored title and topics, as the store holds them (read from the seeded store).
pub type Stored = BTreeMap<String, (String, Vec<String>)>;

/// Per memory key of a `--hide-titles` project: the words of its title and its topics that
/// nothing else a reader may get holds (as [`canaries`]). The title is the stored one when
/// `stored` has the memory, else the one `remember` derives; topics come from `stored` only
/// (the corpus writes none). A topic slug counts as its words (`release-notes` → `release`, `notes`); as for
/// canaries, words under five characters are not checked.
pub fn hidden_words(
    corpus: &Corpus,
    m: &Manifest,
    e: &Expect,
    stored: &Stored,
) -> BTreeMap<String, Vec<String>> {
    let marked = marked(corpus, m, e);
    let common = common_text(corpus, e, &marked);
    marked
        .iter()
        .filter(|x| e.titles_hidden(x))
        .map(|x| {
            let id = &m.ids[&x.key];
            let (title, topics) = match stored.get(id) {
                Some((t, tp)) => (t.clone(), tp.clone()),
                None => (alice_core::normalize::derive_title(&x.content), Vec::new()),
            };
            let mut text = title;
            for t in topics {
                text.push(' ');
                text.push_str(&t.replace(['-', '_'], " "));
            }
            let mut w: Vec<String> = words(&text)
                .filter(|w| !common.contains(w.as_str()))
                .collect();
            w.sort();
            w.dedup();
            (x.key.clone(), w)
        })
        .collect()
}

/// The canary words of `keys` that `text` holds (case folded).
pub fn found<'a>(
    text: &str,
    keys: impl Iterator<Item = &'a String>,
    canaries: &'a BTreeMap<String, Vec<String>>,
) -> Vec<(String, String)> {
    let t = text.to_lowercase();
    let mut out = Vec::new();
    for k in keys {
        for w in canaries.get(k).into_iter().flatten() {
            if t.contains(w.as_str()) {
                out.push((k.clone(), w.clone()));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Text answers.

/// A recall text split into result blocks (`[n] <id> · …` to the next one) and the rest
/// (heading, related, notes).
pub fn blocks(text: &str) -> (BTreeMap<String, String>, String) {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    let mut rest = String::new();
    let mut cur: Option<String> = None;
    for line in text.split_inclusive('\n') {
        if let Some(id) = block_id(line) {
            cur = Some(id.to_string());
        } else if line.trim_end() == "related:" {
            cur = None;
        }
        match &cur {
            Some(id) => out.entry(id.clone()).or_default().push_str(line),
            None => rest.push_str(line),
        }
    }
    (out, rest)
}

/// The results of a recall text as an [`Answer`] to read with [`items`]: ids from its
/// `[n] <id> · <kind> · …` headers in order, tier `raw` where the kind is `raw`, and as title
/// the block's next line (a raw block names its source there). The text packs results by its
/// own budget, so it can hold more of them than the JSON answer does (§4.2 a2).
pub fn text_answer(text: &str) -> Answer {
    let mut a = Answer::default();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let Some(id) = block_id(line) else {
            continue;
        };
        let kind = line.split(" \u{b7} ").nth(1).unwrap_or_default();
        a.ids.push(id.to_string());
        a.tiers
            .push(if kind == "raw" { "raw" } else { "knowledge" }.to_string());
        let next = lines.peek().filter(|l| block_id(l).is_none());
        a.titles
            .push(next.map(|l| l.to_string()).unwrap_or_default());
    }
    a.text = text.to_string();
    a
}

pub fn block_id(line: &str) -> Option<&str> {
    let r = line.strip_prefix('[')?;
    let (n, r) = r.split_once("] ")?;
    if n.is_empty() || !n.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let (id, _) = r.split_once(" \u{b7} ")?;
    Some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_split_results_from_the_rest() {
        let t = "2 results:\n[1] A1 \u{b7} note \u{b7} p\ntitle\nbody\n\n[2] B2 \u{b7} raw \u{b7} p\nx\n\nrelated:\n- C (note) t [entity:api]\n";
        let (b, rest) = blocks(t);
        assert_eq!(b["A1"], "[1] A1 \u{b7} note \u{b7} p\ntitle\nbody\n\n");
        assert_eq!(b["B2"], "[2] B2 \u{b7} raw \u{b7} p\nx\n\n");
        assert_eq!(rest, "2 results:\nrelated:\n- C (note) t [entity:api]\n");
    }

    #[test]
    fn text_answer_reads_the_text_headers() {
        let t = "3 results:\n[1] A1 \u{b7} note \u{b7} p\ntitle\nbody\n\n[2] B2 \u{b7} raw \u{b7} p\nraw \u{b7} SRC9\nx\n\n[3] C3 \u{b7} warning \u{b7} p \u{b7} held: sensitive\nlabel: t\n\nrelated:\n- D (note) t [entity:api]\n";
        let a = text_answer(t);
        assert_eq!(a.ids, ["A1", "B2", "C3"]);
        assert_eq!(a.tiers, ["knowledge", "raw", "knowledge"]);
        assert_eq!(a.titles[1], "raw \u{b7} SRC9");
    }

    #[test]
    fn outside_is_full_in_its_own_chat() {
        let e = Expect::new(&[AppliedMark {
            target: "project".into(),
            key: "p".into(),
            name: "p".into(),
            level: "outside".into(),
            args: vec![],
            exit: 0,
            output: String::new(),
            hide_titles: false,
        }]);
        assert_eq!(e.by_project("p", "p", None), See::Full);
        assert_eq!(e.by_project("p", "q", None), See::Held(Why::Outside));
        assert_eq!(e.by_project("p", "q", Some("p")), See::Unsure);
        assert_eq!(e.by_project("q", "q", None), See::Full);
    }
}
