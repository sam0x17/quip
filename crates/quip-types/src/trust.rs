//! Project resource trust as the daemon reports it to clients.
//!
//! A chat's folder can define executables that Quip would start for the
//! chat: MCP servers in `.quip/mcp.json` or `.pi/mcp.json`, and native
//! extensions in `.quip/extensions/`. The daemon starts none of them until a
//! trust decision admits that exact resource, and it enforces that itself.
//! Clients only show the decision and the resources under review, and send
//! the user's choice.
//!
//! The handshake does not say whether a daemon serves the trust requests: a
//! daemon of the same protocol version may refuse them with
//! `InvalidRequest`, and a client then reports project trust as unavailable
//! from that daemon. The daemon still enforces trust without the client.

use crate::SessionId;
use serde::{Deserialize, Serialize};

/// Most resources one view lists. `omitted_resources` counts the rest.
pub const MAX_PROJECT_TRUST_RESOURCES: usize = 64;
/// Most folder diagnostics one view carries.
pub const MAX_PROJECT_TRUST_DIAGNOSTICS: usize = 64;
/// A resource's summary is one line of at most this many bytes.
pub const MAX_PROJECT_RESOURCE_SUMMARY_BYTES: usize = 128;

/// Pi's `defaultProjectTrust`: what applies to a folder when neither the
/// chat's own grant nor a saved decision does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultProjectTrust {
    /// Ask before starting an undecided folder's resources. A client that
    /// cannot ask starts none.
    #[default]
    Ask,
    /// Start new and changed resources without asking, unless the folder is
    /// decided untrusted. Nothing is saved, so going back to `ask` puts every
    /// resource that was never reviewed up for review again.
    Always,
    /// Start no undecided folder's resources, and never ask about one.
    Never,
}

impl DefaultProjectTrust {
    /// Whether this is the default, which a settings file leaves out.
    pub fn is_ask(&self) -> bool {
        matches!(self, Self::Ask)
    }
}

/// Where a daemon-wide MCP server or extension status row comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceSource {
    /// The global settings file.
    #[default]
    Global,
    /// A project folder, which the row names in its `project_root`.
    Project,
}

impl ResourceSource {
    /// Whether this is the default, which a status row leaves out.
    pub fn is_global(&self) -> bool {
        matches!(self, Self::Global)
    }
}

/// What a project resource starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectResourceKind {
    /// An MCP server started as a process and spoken to over stdio.
    McpStdio,
    /// An MCP server reached over Streamable HTTP.
    McpHttp,
    /// A native extension executable.
    Extension,
    /// Reserved for automatic project hooks, which Quip does not have.
    Hook,
}

/// A part of a resource that differs from the one a decision approved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangedPart {
    /// The definition as written in its file.
    Definition,
    /// The executable the definition starts.
    Executable,
    /// A project file that the definition's arguments name.
    Referenced,
}

/// A project resource compared with the decision that governs its folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ResourceTrustState {
    /// The decision approved this exact resource.
    Approved,
    /// The decision approved no resource with this id.
    New,
    /// The decision approved a resource with this id whose listed parts
    /// differ.
    Changed { parts: Vec<ChangedPart> },
    /// The resource can never start. The reason is safe to display.
    Invalid { reason: String },
    /// A saved decision or the chat's own grant does not trust the folder.
    Disabled,
}

/// One executable resource that a chat's folder defines.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectResourceInfo {
    /// `mcp/<name>` or `extension/<name>`.
    pub id: String,
    pub kind: ProjectResourceKind,
    /// The server's key in its file, or the extension's file name.
    pub name: String,
    /// The file that defines it, relative to the view's `root`.
    pub source: String,
    /// The definition in one display-safe line of at most
    /// [`MAX_PROJECT_RESOURCE_SUMMARY_BYTES`], such as `./server.sh --stdio`,
    /// `https://host/mcp` or `.quip/extensions/lint`. An HTTP server's URL is
    /// redacted as in [`McpServerView`](crate::McpServerView)'s `target`: it
    /// has no userinfo, and each query value is `…`.
    pub summary: String,
    pub state: ResourceTrustState,
    /// Whether the daemon starts the resource for this chat now: an approved
    /// one, or a new or changed one that `default_project_trust = "always"`
    /// admits without a saved decision.
    pub admitted: bool,
}

/// The saved decision that governs a folder, as Pi's `/trust` shows it:
/// `trusted (<path>)`, or `trusted (inherited from <path>)` for a decision
/// that follows a parent folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedTrustDecision {
    /// The folder the decision names.
    pub path: String,
    pub trusted: bool,
    /// Whether the decision comes from `path` as a parent folder rather than
    /// being saved for the chat's own folder.
    pub inherited: bool,
}

/// What decides a folder's trust for a chat.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DecisionSource {
    /// The chat's own grant: a "this session only" choice, `--approve` or
    /// `--no-approve`.
    Grant,
    /// A decision saved for the chat's folder.
    Record { path: String },
    /// A decision saved for `path`, a parent folder.
    Inherited { path: String },
    /// `default_project_trust`, with no grant or saved decision.
    Policy,
    /// Nothing decides: the policy is `ask` and nothing is saved.
    Undecided,
}

/// Whether a chat's folder is trusted, without its resources. Text settings
/// that only a trusted folder may supply read this.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderDecision {
    pub trusted: bool,
    pub source: DecisionSource,
}

/// Why a client that can show a dialog should ask the user now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustPromptReason {
    /// Nothing decides the folder, the policy is `ask`, and the folder
    /// defines resources that could start.
    FirstSeen,
    /// The folder is trusted, and some of its resources are new or changed
    /// since the decision and not admitted.
    Changed,
}

/// A chat folder's project trust: what decides it and every executable
/// resource the folder defines.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectTrustView {
    pub session_id: SessionId,
    /// The chat's canonical working directory, which decisions name. A
    /// choice names it as its `root`.
    pub root: String,
    /// The folder that "Trust parent folder" names; `None` at `/`.
    pub parent: Option<String>,
    /// The saved decision that governs the folder, if any.
    pub saved: Option<SavedTrustDecision>,
    /// The chat's own grant, trusted or not, if it has one.
    pub session_grant: Option<bool>,
    pub folder: FolderDecision,
    /// Pi's "Current session": whether the folder counts as trusted for this
    /// chat.
    pub effective_trusted: bool,
    /// For a child agent's chat, the root chat whose trust it follows. A
    /// child cannot save a decision.
    pub child_of: Option<SessionId>,
    pub policy: DefaultProjectTrust,
    /// Set whichever client asks; one that cannot show a dialog ignores it.
    pub prompt: Option<TrustPromptReason>,
    /// `sha256:` and the digest of the resources a choice would approve. A
    /// choice names it as its `expected_manifest_digest`.
    pub manifest_digest: String,
    /// Valid and invalid resources in id order, at most
    /// [`MAX_PROJECT_TRUST_RESOURCES`].
    pub resources: Vec<ProjectResourceInfo>,
    pub omitted_resources: u32,
    /// Problems with the folder's files that belong to no resource, safe to
    /// display, at most [`MAX_PROJECT_TRUST_DIAGNOSTICS`].
    pub diagnostics: Vec<String>,
    /// Why saved decisions cannot be read or written, when they cannot.
    pub store_problem: Option<String>,
}

/// A trust choice, labeled as Pi's dialogs label it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectTrustChoice {
    /// "Trust": save the folder as trusted with its current resources.
    Trust,
    /// "Trust parent folder": save the parent folder as trusted, and the
    /// folder's current resources as approved while the parent stays trusted.
    TrustParent,
    /// "Trust (this session only)" or `--approve`: approve the folder's
    /// current resources for this chat alone.
    TrustSession,
    /// "Do not trust": save the folder as untrusted.
    Untrust,
    /// "Do not trust (this session only)" or `--no-approve`: start none of
    /// the folder's resources in this chat.
    UntrustSession,
}

impl ProjectTrustChoice {
    /// Whether the choice approves resources, so that the daemon refuses it
    /// when the folder's resources changed after the user reviewed them.
    pub fn approves_resources(self) -> bool {
        matches!(self, Self::Trust | Self::TrustParent | Self::TrustSession)
    }
}

/// A user's trust choice for a chat's folder.
///
/// The choice names the folder the user reviewed as well as its resources,
/// because the manifest digest cannot: paths in it are relative to the
/// project, so another folder with the same resources, or with none, has the
/// same digest. The daemon checks both under the lock of the saved decisions
/// and fails a stale choice with `Conflict` ("project resources changed;
/// review them again"), after which a client reads the view again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectTrustUpdate {
    pub session_id: SessionId,
    pub choice: ProjectTrustChoice,
    /// The `root` of the view the user chose from. Every choice fails with
    /// `Conflict` when it is no longer the chat's folder, for example after
    /// the chat's working directory changed, so "Trust parent folder" always
    /// names the parent the user saw.
    pub root: String,
    /// The `manifest_digest` of the view the user chose from. A choice that
    /// approves resources fails with `Conflict` when the folder's resources
    /// changed since; the others ignore it.
    pub expected_manifest_digest: String,
}
