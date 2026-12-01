//! Read guard A2 (design §2.11): what `alice label …` and `alice gate why` send and get back.
//!
//! A person marks a memory or chunk (`normal` / `sensitive`, or clears the mark) or a project
//! (`outside` / `always` / `off`). Lowering a mark (sensitive → normal or none, a project to a
//! looser level or off) is done only by the `alice` CLI on a terminal, never over MCP (no tool
//! has it), and every change of a mark is in the read log (path `label`).

use alice_core::store::gate_labels::{ItemLevel, OwnerType, ProjectLevel};
use serde::{Deserialize, Serialize};

/// `POST /api/v1/gate/labels`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LabelRequest {
    /// A memory or chunk id (with `level` `normal`, `sensitive` or `clear`).
    #[serde(default)]
    pub id: Option<String>,
    /// A project slug (with `level` `outside`, `always` or `off`).
    #[serde(default)]
    pub project: Option<String>,
    pub level: String,
    /// The person's label text for a memory or chunk (one line, at most 160 characters): shown
    /// instead of its title when it is held.
    #[serde(default)]
    pub label: Option<String>,
    /// The CLI runs on a terminal (a person, not an agent's shell): only then may a mark be
    /// lowered. Declared by the caller, never proof.
    #[serde(default)]
    pub tty: bool,
}

/// The answer of a mark's change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LabelAnswer {
    pub owner_type: OwnerType,
    pub owner_id: String,
    /// The project's slug for a project mark; the item's project for a memory or chunk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// The mark before (`none` when there was none).
    pub before: String,
    /// The mark after (`none` when cleared).
    pub after: String,
    /// The change lowers the mark (logged as `downgrade`).
    pub downgrade: bool,
    pub message: String,
}

/// What `alice gate why <id>` says of one memory or chunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GateWhy {
    pub id: String,
    pub owner_type: OwnerType,
    pub project: String,
    pub mode: String,
    /// The person's mark on it (`normal`, `sensitive`), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<String>,
    /// The person's label text, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Its project's mark (`outside`, `always`), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_mark: Option<String>,
    /// What a chat of the item's own project gets: `full`, or `held (<category>)`.
    pub own_chat: String,
    /// What a chat of any other project (or of none) gets.
    pub other_chat: String,
    pub explanation: String,
}

/// What a person may set on an item: a level, or `clear`.
pub enum ItemChange {
    Set(ItemLevel),
    Clear,
}

/// The parsed level of a [`LabelRequest`] for a memory or chunk.
pub fn item_change(level: &str) -> Option<ItemChange> {
    match level.trim() {
        "clear" | "none" => Some(ItemChange::Clear),
        l => ItemLevel::parse(l).map(ItemChange::Set),
    }
}

/// The parsed level of a [`LabelRequest`] for a project: `off` is `None`.
pub fn project_change(level: &str) -> Option<Option<ProjectLevel>> {
    match level.trim() {
        "off" | "none" => Some(None),
        l => ProjectLevel::parse(l).map(Some),
    }
}

/// How strict an item's own mark is: `normal` lets it through whatever its project says, no
/// mark leaves it to its project, `sensitive` holds it.
pub fn item_rank(level: Option<ItemLevel>) -> u8 {
    match level {
        Some(ItemLevel::Normal) => 0,
        None => 1,
        Some(ItemLevel::Sensitive) => 2,
    }
}

/// How strict a project's mark is: none, `outside`, `always`.
pub fn project_rank(level: Option<ProjectLevel>) -> u8 {
    match level {
        None => 0,
        Some(ProjectLevel::Outside) => 1,
        Some(ProjectLevel::Always) => 2,
    }
}

/// A mark as text (`none` for no mark).
pub fn mark_name(level: Option<&str>) -> String {
    level.unwrap_or("none").to_string()
}
