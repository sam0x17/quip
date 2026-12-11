//! A chat's loaded resources, as the terminal's startup listing shows them.
//!
//! Fields after the first three are optional on the wire, so clients and
//! daemons that predate them still read each other's inventories.

use serde::{Deserialize, Serialize};

/// Longest skill description an inventory carries: one line.
pub const MAX_SKILL_DESCRIPTION_BYTES: usize = 1024;
/// The largest inventory a daemon sends, serialized with its JSON escapes.
/// The rest of a frame holds the reply envelope and a reload's settings
/// status. Discovery caps diagnostics by count, not bytes, and JSON writes a
/// control character in a file name as six bytes, so a daemon that fills the
/// structured lists trims them to stay under this size.
pub const MAX_RESOURCE_INVENTORY_BYTES: usize = 6 * 1024 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceInventory {
    pub instructions: Vec<String>,
    pub templates: Vec<PromptTemplateInfo>,
    /// Context and prompt warnings as `<path>: <message>`. Still filled for
    /// clients that predate the structured lists below.
    pub diagnostics: Vec<String>,
    /// The `[Prompt conflicts]` section.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prompt_diagnostics: Vec<ResourceDiagnostic>,
    /// Context file warnings, in Quip's own `[Resource diagnostics]` section.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_diagnostics: Vec<ResourceDiagnostic>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<SkillInfo>,
    /// The `[Skill warnings]` section.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skill_diagnostics: Vec<ResourceDiagnostic>,
    /// The `[Extensions]` section, and its only source: every extension that
    /// may launch in the chat, from global settings (`User`) and admitted
    /// project manifests (`Project`), whether started yet or not. A child
    /// chat, a root whose agent permissions are not full and a daemon
    /// without inference have none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<ExtensionInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptTemplateInfo {
    pub name: String,
    pub description: String,
    pub argument_hint: Option<String>,
    pub path: String,
    /// The template's listing group: `project` for the working directory's
    /// `.quip/prompts` and the legacy project directory's `prompts`, `user`
    /// for the Quip config and compatible agent directories and the global
    /// `prompt_paths`, which hold global settings, and `path` for a path
    /// given on the command line. A daemon
    /// that predates it leaves it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<ResourceScope>,
}

/// The three listing groups. Entries from global settings are `user`;
/// `path` is for paths given on the command line.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceScope {
    Project,
    User,
    Path,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillInfo {
    pub name: String,
    /// One line, at most [`MAX_SKILL_DESCRIPTION_BYTES`].
    pub description: String,
    /// Lossy display of the `SKILL.md` path as discovery found it, before
    /// symlinks are resolved.
    pub path: String,
    pub scope: ResourceScope,
    /// `plugin:<name>` for a Claude plugin skill, drawn as a package group.
    pub package: Option<String>,
    /// False when the skill sets `disable-model-invocation`.
    pub model_invocable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    Warning,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceDiagnostic {
    pub severity: DiagnosticSeverity,
    pub path: Option<String>,
    pub message: String,
    /// Set for a name collision, so the client can draw its ✓/✗ group.
    pub collision: Option<ResourceCollision>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceCollision {
    pub name: String,
    pub winner_path: String,
    pub loser_path: String,
}

/// A native extension that may launch in the chat.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionInfo {
    pub name: String,
    /// Lossy display of the executable path.
    pub path: String,
    pub scope: ResourceScope,
}

/// A chat's resources after `/reload`: its inventory, read after the
/// reload, what the reload did with the chat's MCP connections, and the
/// daemon's live settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceReload {
    pub inventory: ResourceInventory,
    pub mcp: McpReload,
    /// The saved settings the daemon applies, read just before the
    /// inventory: which settings wait for a restart and why the file
    /// cannot be read. `None` from a daemon without inference, which runs
    /// no turns, and from a daemon that predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<crate::LiveSettingsStatus>,
}

/// What a reload did with one chat's MCP connections. Lightpanda is never
/// restarted by a reload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum McpReload {
    /// The chat's connections are closing, and its next connect starts a
    /// fresh one.
    Restarted,
    /// A turn runs in the chat, so its connections stay; `reason` says so in
    /// a form the client shows as written.
    NotRestarted { reason: String },
    /// The chat runs no MCP servers: a child chat, or any chat of a daemon
    /// without inference.
    Unavailable,
}
