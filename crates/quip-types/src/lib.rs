//! Versioned data shared by the journal, agent executor, and local clients.
//!
//! Environment values never belong in these types. Only opaque references to
//! the private environment store may cross the journal/client boundary.

mod agent;
mod appearance;
mod capacity;
mod chat_models;
mod command;
pub mod compat;
pub mod fuzzy;
mod generation;
mod goal;
mod ids;
mod interchange;
mod journal;
mod lifecycle;
mod live;
mod message;
pub mod models;
mod preferences;
mod protocol;
mod retry;
pub mod secret_use;
mod tool_display;
mod tool_selection;
mod tool_target;
mod transfer;
mod trust;
pub mod untrusted;

pub mod skill_block;

pub mod fault;
pub mod image;
pub mod rpc;
#[doc(hidden)]
pub mod spawning;

pub use agent::*;
pub use appearance::{Appearance, Collapse, TranscriptPreset};
pub use capacity::*;
pub use chat_models::*;
pub use command::*;
pub use generation::*;
pub use goal::*;
pub use ids::*;
pub use interchange::*;
pub use journal::*;
pub use lifecycle::*;
pub use live::*;
pub use message::*;
pub use models::{
    ModelCommand, ModelFailureKind, ModelInstallRequest, ModelJob, ModelJobFailure, ModelJobList,
    ModelJobPhase, ModelJobProgress, ModelReply,
};
pub use preferences::*;
pub use protocol::*;
pub use retry::*;
pub use tool_display::*;
pub use tool_selection::*;
pub use tool_target::*;
pub use transfer::*;
pub use trust::*;

pub const JOURNAL_VERSION: u32 = 1;
/// Version 3 added chat deletion, transfer, and extension requests and the
/// journal events they write, which earlier clients cannot decode. Version 4
/// added Claude Code and Codex imports and exports (`InspectForeign`,
/// `CommitForeign`, `ExportExternal`, their results and the
/// `ForeignImportPublished` event), `ListChatModels` and the `ScopedThinking`
/// chat model change. Version 5 added agent comms: status mail, mail from
/// Quip itself and delivery decisions, which earlier clients cannot decode
/// either, run origins, mailbox summaries, each inbox item's state, and
/// background jobs: `ListJobs`, `KillJob`, `ServerResult::Jobs`,
/// `MailEvent::JobExited` and `MailEvent::JobLost`. Version 6 added the
/// `WaitingForSettings` turn phase of a turn held while `settings.toml`
/// cannot be read, which earlier clients cannot decode in a preview.
/// Version 7 added environment bindings: the `SessionDirectoryChanged`
/// journal event, which an offline rebind writes when it moves chats
/// (env-robustness ER11), the `SessionEnvironment` refresh and override
/// action with typed error details (ER2), and the `Environments` snapshot
/// purge (ER8) and listing (ER9). Version 8 adds per-chat MCP views and
/// controls (`Mcp`, `McpSession` and the inventory's server, skill and
/// extension fields), project trust (`GetProjectTrust`, `SetProjectTrust`,
/// `ProjectTrust` and the `source` and `project_root` of MCP servers and
/// extensions) and the daemon's half of `/reload`
/// (`ReloadSessionResources`, `ResourcesReloaded`); a client relies on the
/// handshake to know its daemon serves them. Version 9 adds the Claude and
/// Codex models' effort choice, `ChatModelChange::Effort`, a new variant of
/// a change that the existing `SetChatModels` request carries, along with
/// `/login`'s Recheck (`CheckProvider`, `ProviderCheck`). Version 10 adds
/// the Claude and Codex transports' one-time notices
/// (`TurnPreview::notices`), which the daemon counts as shown once it hands a
/// client a preview that holds them, so it relies on the handshake: an older
/// client would drop a notice that then never comes again. It also adds the
/// provider's transport, login and plan usage (`ProviderStatus::transport`)
/// and a Codex pipe item's replay record (`ItemTag::replay`). Version 11
/// adds per-chat tool flags: the `SetChatTools` command, its `ChatTools`
/// result, the `ChatToolsChanged` journal event and `CreateSession.tools`,
/// which an older daemon would drop and so create a restricted chat
/// unrestricted (cli-flags CF2), and the `GetChatTools` and
/// `ResolveSession` reads. It also adds the `Environment` pause cause
/// of an agent whose chat could not run, which an earlier client would show
/// as a pause by the user (env-robustness ER4), and accepts
/// `BeginTurn.supersede`, which an earlier daemon refuses, so that a new
/// turn starts in place of the chat's paused or interrupted one
/// (env-robustness ER12). Version 12 lets a system section in a journal
/// record be a blob reference ([`SectionText::Blob`]) instead of text, which
/// an earlier client cannot decode in a session page (settings-coverage
/// SC12). The same version adds `ReadBranchAfter`, the nodes after one a
/// client already shows, with which a terminal follows its chat's newest
/// page instead of reading the whole page at every reply (performance
/// R-P3), `ListSessionCards`, the picker cards of up to 100 chats in one
/// request (performance R-P6), and `LatestSessionAt`, the chat
/// `quip continue` opens, in one read (performance R-P14); both designs take
/// one version for their changes, and they share this one, so a terminal
/// meets a daemon without them as a mismatch with a restart hint rather
/// than as an undecodable page or a refused read.
///
/// Version 13 distinguishes an explicit local 1M window from automatic
/// sizing even when both offer the same number of tokens. A version 12
/// daemon can discard that pin as the default. A version 12 client treats
/// the largest local choice as automatic even when the default is smaller.
///
/// Capacity requests and model install jobs (`Models`, [`ModelCommand`])
/// needed no version change of their own. An older daemon on the same
/// protocol answers an unknown command with `invalid_request`. A client
/// can show [`models::older_service_state`] for an unknown install request,
/// and an older client ignores the new probe field in engine status.
///
/// Version 14 adds acknowledged attachment parts, prompt inspection and
/// anonymous chats owned by one connection. Earlier daemons cannot provide
/// the same privacy or cancellation guarantees.
///
/// Version 15 carries large queued messages as text references and
/// restores their complete verified bodies on edit.
///
/// Version 16 adds timer waits. Older clients cannot decode the timer
/// in a wait notice linked to a journal node or a resumed turn.
///
/// Version 17 adds Antigravity session transfers. Earlier peers cannot
/// decode the additional source in a transfer receipt or saved import.
pub const PROTOCOL_VERSION: u32 = 17;
/// Lifecycle requests must also work while replacing the previous executable.
pub const LIFECYCLE_PROTOCOL_VERSION: u32 = 1;

/// The `Busy` refusal of a daemon that has closed admission to stop, as for
/// an update or `quip restart`. Every daemon with user services words it
/// this way, so a client can tell it from other busy replies: nothing was
/// accepted, and the same command ID can go to the daemon that starts next.
pub const SHUTDOWN_ADMISSION_CLOSED: &str = "daemon admission is closed for shutdown";

/// Whether `error` is a daemon's refusal while it drains to stop.
pub fn is_shutdown_refusal(error: &ProtocolError) -> bool {
    error.code == ErrorCode::Busy && error.message.starts_with(SHUTDOWN_ADMISSION_CLOSED)
}

/// Milliseconds since the Unix epoch; supplied by the caller for deterministic tests.
pub type TimestampMs = u64;
/// Revision of one explicitly named resource, not a global event cursor.
pub type Revision = u64;
/// Durable audit-log cursor. Zero means before the first event.
pub type EventSequence = u64;
/// A sequence local to a single recipient mailbox. Zero means no messages.
pub type MailSequence = u64;
