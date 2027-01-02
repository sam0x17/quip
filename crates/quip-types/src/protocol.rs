use crate::*;
use serde::{Deserialize, Serialize};

mod branch;
mod mcp;
pub(crate) mod prompt_text;
mod resources;

pub use branch::BranchPage;
pub use mcp::*;
pub use resources::*;

/// Includes the terminating newline. Large tool output belongs in blob storage.
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_QUERY_ITEMS: u32 = 1000;
/// The bytes of records one page of a query returns, the newest record always
/// included. Queries may return fewer rows than the requested item count.
/// Continue from the last returned cursor; no row is skipped when a byte
/// boundary is reached. A client that keeps a branch's newest page in step
/// with the daemon's, as the terminal does with `ReadBranchAfter`, bounds it
/// with the same value.
pub const MAX_PAGE_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_BLOB_CHUNK_BYTES: u32 = 64 * 1024;
pub const MAX_STORED_TEXT_BYTES: usize = 4 * 1024 * 1024;
/// Match the model request builder. Larger inputs are fitted before upload.
pub const MAX_UPLOAD_IMAGE_BYTES: usize = 16 * 1024 * 1024;
/// One MiB of base64 per acknowledged frame. Keep complete base64 triples.
pub const UPLOAD_PART_BYTES: usize = 768 * 1024;
pub const MAX_PROMPT_IMAGES: usize = 16;
pub const MAX_PROMPT_IMAGE_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_TREE_LABEL_BYTES: usize = 1024;
pub const MAX_BRANCH_SUMMARY_INSTRUCTIONS_BYTES: usize = 8192;
pub const MAX_COMPACTION_INSTRUCTIONS_BYTES: usize = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCursor {
    pub updated_at: TimestampMs,
    pub id: SessionId,
}

/// System text for the bound chat, excluding messages and tool schemas.
/// `prompt` is a UTF-8 prefix of `prompt_bytes` bytes of text. Counts are
/// measured on the complete text or absent, never estimates.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptInspection {
    pub model: String,
    pub source: String,
    pub prompt: String,
    pub prompt_bytes: u64,
    /// Advertised skill names in prompt order, excluding loaded bodies.
    pub skills: Vec<String>,
    pub tokens: Option<u64>,
    pub skill_tokens: Option<u64>,
    pub token_note: String,
}

/// A live snapshot includes idle roots for context. It never pages through
/// the journal or includes chat messages, tool arguments or outputs.
pub const MAX_ACTIVITY_ROWS: usize = 128;

/// One active chat or its root. An idle root has state "Idle" and no
/// start time. Older journals may omit the start time of a run as well.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatActivity {
    pub id: SessionId,
    pub root_id: SessionId,
    pub parent_id: Option<SessionId>,
    pub name: String,
    pub model: String,
    pub effort: Option<String>,
    pub state: String,
    pub started_at: Option<TimestampMs>,
    pub run_id: Option<RunId>,
}

/// Estimated room for additional children at their default window. The
/// count includes queued children and reserves no slots. Permission and
/// workspace checks still apply when starting an agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdditionalAgents {
    /// How many can generate immediately, if the current worker is known.
    pub parallel_now: Option<u16>,
    /// How many more the chat and its tree can accept, including those
    /// counted in `parallel_now`.
    pub including_queued: u16,
}

/// Active inference settings safe to display in terminal clients.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayProfile {
    pub model: String,
    pub thinking: String,
    pub context_tokens: u64,
    pub automatic_compaction: bool,
    /// The compaction budgets a turn starting now gets at `context_tokens`.
    /// Daemons from before the `[context]` settings send none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_policy: Option<ContextPolicyView>,
}

/// The compaction policy a turn starting now would use, with the `[context]`
/// settings applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextPolicyView {
    /// The same as [`DisplayProfile::automatic_compaction`].
    pub automatic: bool,
    /// Automatic compaction starts above this many tokens.
    pub trigger_tokens: u64,
    /// Tokens kept free for the reply and compaction.
    pub reserve: ContextBudget,
    /// Recent tokens kept verbatim when compacting.
    pub keep_recent: ContextBudget,
    /// Hard limit on the route's estimate of reconstructed history.
    /// The system prompt, tool schemas and next reply count separately.
    /// Older daemons omit this budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconstruction: Option<ContextBudget>,
    /// Recent tool calls and results share this part of the reconstruction target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_tools: Option<ContextBudget>,
    /// The tokens of the system prompt and tool schemas every request
    /// carries, which compaction cannot remove. Daemons from before the
    /// measured system cost send none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixed_tokens: Option<u64>,
    /// Whether the backend's tokenizer counted `fixed_tokens`; otherwise
    /// they are a conservative estimate from their bytes.
    #[serde(default, skip_serializing_if = "is_false")]
    pub fixed_counted: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// One compaction budget: the tokens in effect and the configured value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextBudget {
    pub tokens: u64,
    /// `None` when the budget is sized automatically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configured: Option<u64>,
    /// Set when `tokens` differs from `configured`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clamp: Option<ContextClamp>,
}

/// Why an effective budget differs from its configured value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextClamp {
    /// The reserve and reconstruction target cannot exceed a quarter of
    /// the window. The recent tail is limited to a sixteenth and at most
    /// half the reconstruction target. The reserve
    /// also has to cover the output limit. Recent tools fit within the
    /// reconstruction target.
    Backend,
    /// The configured reserve leaves no room for the system prompt and tool
    /// schemas, so the request uses the automatic reserve.
    SystemPrompt,
    /// A reason written by a newer Quip.
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum EngineCommand {
    /// Remove disposable oMLX cache blocks during an idle engine transition.
    CleanCache,
    Start,
    Stop {
        force: bool,
    },
    Restart {
        force: bool,
    },
    Status,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineStatus {
    pub backend: EngineBackend,
    pub inhibited: bool,
    pub process_id: Option<u32>,
    pub activity: Option<EngineActivity>,
    pub affected_runs: Vec<RunId>,
    /// Why a dispatch is waiting for GPU memory or for another compute job
    /// to finish, while one is. Older daemons omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_wait: Option<String>,
    /// The capacity probe that runs as the engine's transition, which a
    /// held model request waits for. Older daemons omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<Box<CapacityRun>>,
    /// Live GPU labels in CUDA order on a host with several cards.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpus: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_gpus: Option<NextGpus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_switch_error: Option<String>,
    /// Last accepted settings and cached inventory. Omitted for older
    /// daemons and when no card identity is available.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpu_budgets: Vec<GpuBudget>,
    /// Managed requests, including those waiting for a route. Private
    /// sessions are only included in aggregate activity counts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assignments: Vec<EngineAssignment>,
    /// The current worker's checked reservation pool, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<Box<EnginePool>>,
}

/// A single scheduler observation. Counts describe reservations, including
/// slots retained while cache writes or cancelled streams finish.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnginePool {
    pub slots: usize,
    /// Current limit for new admissions. Pressure can lower this below occupancy.
    pub limit: usize,
    pub occupied: usize,
    /// Requests waiting inside this pool, excluding other engine queues.
    pub queued: usize,
    /// One constraint on the first request by queue rank. Other requests
    /// may have different constraints or be eligible for backfill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<PoolWait>,
    pub storing: usize,
    pub draining: usize,
    /// Usable context after the safety margin on a shared cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_tokens: Option<u64>,
    /// Reserved context windows in that cache, independent of prompt length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserved_tokens: Option<u64>,
}

/// What a request in a checked pool needs before it can run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PoolWait {
    ExclusiveAccess,
    ExclusiveRequest,
    AdmissionLimit,
    FreeSlot,
    SharedContext,
    BatchMemory,
    #[serde(other)]
    Unknown,
}

impl PoolWait {
    pub fn description(self) -> &'static str {
        match self {
            Self::ExclusiveAccess => "exclusive access",
            Self::ExclusiveRequest => "an exclusive request to finish",
            Self::AdmissionLimit => "room under the reduced limit",
            Self::FreeSlot => "a free slot",
            Self::SharedContext => "shared context",
            Self::BatchMemory => "enough memory to run together",
            Self::Unknown => "pool capacity",
        }
    }
}

/// Per-device limits, independent of current usage or free memory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuBudget {
    /// Digest of the full UUID, stable across changes in driver index.
    pub device_id: String,
    /// A short label from the cached inventory, for display only.
    pub label: String,
    pub cached_total_mib: Option<u64>,
    /// Share of physical VRAM in the daemon's latest accepted settings.
    /// Zero excludes a card. 100 leaves the physical reserve in force.
    pub percent: u8,
    pub budget_mib: Option<u64>,
    /// The current generation may still be on the previous settings.
    /// None if this device is outside that generation or it is unknown.
    pub launched_percent: Option<u8>,
}

/// A route can exist before a request gets a slot. The slot index is
/// zero-based and is present only for a checked pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineAssignment {
    pub run: RunId,
    pub admitted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<usize>,
    /// Live ledger charge for this slot. This can differ from the chat's
    /// configured context limit after the backend counts the prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserved_tokens: Option<u64>,
}

/// A saved GPU choice still waiting to take effect.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextGpus {
    pub gpus: Vec<String>,
    pub waiting_for: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<String>,
}

impl NextGpus {
    /// The change has started. Neither router is available for new work.
    pub const SWITCHING: &str = "the GPU switch to finish";
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineBackend {
    None,
    External,
    Omlx,
    LlamaCpp,
}

/// Model counts for the owned backend. All three model counts are zero when no
/// model server process is resident.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineActivity {
    pub loaded_models: u32,
    pub loading_models: u32,
    /// Models whose server process stays resident without loaded weights.
    /// Older daemons omit this count.
    #[serde(default)]
    pub sleeping_models: u32,
    pub active_requests: u64,
    pub queued_requests: u64,
}

pub const ENGINE_DISABLED_RUN_REASON: &str = "engine_disabled";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpTransport {
    Stdio,
    StreamableHttp,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerStatus {
    pub name: String,
    pub transport: McpTransport,
    pub enabled: bool,
    pub connected_sessions: u32,
    pub last_error: Option<String>,
    /// Global settings, or a project folder's definition.
    #[serde(default, skip_serializing_if = "ResourceSource::is_global")]
    pub source: ResourceSource,
    /// The folder of a project row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
}

/// Raw text after an extension command's name.
pub const MAX_EXTENSION_COMMAND_ARGUMENT_BYTES: usize = 16 * 1024;

/// A native extension, from global settings or one project folder, and its
/// processes across chats.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionStatus {
    pub name: String,
    pub enabled: bool,
    /// Chats with a running process for this extension.
    pub running_sessions: u32,
    /// Name and version reported by the most recent handshake.
    pub identity: Option<String>,
    /// Entries from the most recent manifest. Tools use their model-visible names.
    pub tools: Vec<String>,
    pub commands: Vec<String>,
    pub panels: Vec<String>,
    pub last_error: Option<String>,
    /// Global settings, or a project folder's executable.
    #[serde(default, skip_serializing_if = "ResourceSource::is_global")]
    pub source: ResourceSource,
    /// The folder of a project row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
}

/// A slash command offered by an extension in one chat.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionCommandInfo {
    pub extension: String,
    pub name: String,
    pub description: String,
    pub argument_hint: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionCommandList {
    pub commands: Vec<ExtensionCommandInfo>,
    /// Startup failures and skipped duplicate names, safe to display.
    pub diagnostics: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionCommandRequest {
    pub session_id: SessionId,
    pub extension: String,
    pub command: String,
    pub arguments: String,
}

/// Declarative panel output. Lines are untrusted plain text for display only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionPanel {
    pub extension: String,
    pub name: String,
    pub title: String,
    pub lines: Vec<String>,
}

/// Command results are shown to the user and never enter model context.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionCommandOutcome {
    pub extension: String,
    pub command: String,
    pub output: String,
    pub is_error: bool,
    pub panel: Option<ExtensionPanel>,
    /// The extension failed, timed out, or broke the protocol.
    pub failure: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionShellActivity {
    Running,
    Finished,
}

/// Work that outlives the model turn that started it. Both can be present.
/// This is separate from commands the user entered with `!`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionBackground {
    pub running_job: bool,
    pub standalone_timer: bool,
}

impl SessionBackground {
    pub fn is_empty(&self) -> bool {
        !self.running_job && !self.standalone_timer
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCard {
    pub active_run: Option<Run>,
    pub first_prompt: Option<String>,
    pub message_count: u64,
    /// Shell-only chats can be resumed without exposing commands or output in the picker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<SessionShellActivity>,
    /// Presence only. The picker never needs commands, output or timer IDs.
    #[serde(default, skip_serializing_if = "SessionBackground::is_empty")]
    pub background: SessionBackground,
    /// The active goal, or the most recently updated historical goal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<GoalCard>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentCard>,
    /// Agent mail that waits for the user or a rate limit, open questions
    /// and turns that mail started; absent when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mail: Option<MailBadges>,
}

/// A position in one chat's append-only history and import mapping.
/// Reuse only with the same chat and branch. Treat both values as opaque.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageCursor {
    pub through: u64,
    pub imports: u64,
}

/// Counts each recorded message in the session once, across every branch.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionStats {
    pub total_messages: u64,
    pub user_messages: u64,
    pub assistant_messages: u64,
    pub tool_calls: u64,
    pub tool_results: u64,
    /// Input is the full prompt volume. Cache reads and writes are subsets of it.
    pub usage: TokenUsage,
    /// Sum of recorded provider charges, when present in imported history.
    pub cost_usd: f64,
    /// Whole-chat counts by recorded model, backend, effort and context window.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by_model: Vec<crate::ModelUsage>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TreeEntryKind {
    User,
    Assistant,
    AssistantToolCall,
    Tool,
    CustomMessage,
    Compaction,
    BranchSummary,
    Metadata,
    Usage,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTreeEntry {
    pub id: NodeId,
    pub parent: Option<NodeId>,
    pub kind: TreeEntryKind,
    pub preview: String,
    pub on_active_path: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_timestamp: Option<TimestampMs>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTreePage {
    pub session: Session,
    pub branch: Branch,
    /// Entries are newest first in journal insertion order.
    pub entries: Vec<SessionTreeEntry>,
    pub next: Option<NodeId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchSummaryRequest {
    pub id: CommandId,
    pub session_id: SessionId,
    pub expected_revision: Revision,
    pub expected_context_revision: Revision,
    pub node_id: NodeId,
    pub branch_id: BranchId,
    pub summary_node_id: NodeId,
    pub instructions: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum BranchSummaryAction {
    Start(BranchSummaryRequest),
    Inspect(BranchSummaryRequest),
    Cancel(BranchSummaryRequest),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum BranchSummaryStatus {
    Running,
    Completed(Box<Session>),
    Cancelled,
    Failed(String),
    Interrupted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionRequest {
    pub id: CommandId,
    pub session_id: SessionId,
    pub expected_revision: Revision,
    pub expected_context_revision: Revision,
    pub summary_node_id: NodeId,
    pub instructions: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum CompactionAction {
    Start(CompactionRequest),
    Inspect(CompactionRequest),
    Cancel(CompactionRequest),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum CompactionStatus {
    Running,
    Completed(Box<Session>),
    Cancelled,
    NothingToCompact,
    AlreadyCompacted,
    Failed(String),
    Interrupted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserShellRequest {
    pub id: CommandId,
    pub session_id: SessionId,
    pub branch_id: BranchId,
    pub command: String,
    pub exclude_from_context: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserShellScope {
    pub session_id: SessionId,
    pub branch_id: BranchId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum UserShellAction {
    Start(UserShellRequest),
    Active(UserShellScope),
    Inspect {
        scope: UserShellScope,
        id: CommandId,
    },
    Cancel {
        scope: UserShellScope,
        id: CommandId,
    },
}

impl UserShellRequest {
    pub fn scope(&self) -> UserShellScope {
        UserShellScope {
            session_id: self.session_id,
            branch_id: self.branch_id,
        }
    }
}

impl UserShellAction {
    pub fn scope(&self) -> UserShellScope {
        match self {
            Self::Start(request) => request.scope(),
            Self::Active(scope) | Self::Inspect { scope, .. } | Self::Cancel { scope, .. } => {
                *scope
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum UserShellStatus {
    Running,
    Completed { exit_code: i32 },
    Cancelled,
    Failed(String),
    Interrupted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserShellRecord {
    pub request: UserShellRequest,
    pub status: UserShellStatus,
    /// While the command runs, the newest output decoded as UTF-8, with
    /// invalid bytes replaced by U+FFFD as `String::from_utf8_lossy` does for
    /// the whole output and a character still arriving left out. Once it
    /// ends, its final display output.
    pub output: String,
    pub truncated: bool,
    pub artifact: Option<BlobRef>,
    /// While the command runs, the decoded bytes dropped from the front of
    /// `output`, so `output` covers bytes `output_offset..output_offset +
    /// output.len()` of its decoded output. A finished command's `output`
    /// continues no running tail and has 0. Older daemons omit it.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub output_offset: u64,
    /// Once the command ends, how many bytes at the start of `output` are
    /// its output; the notes Quip adds about how it ended follow them.
    /// Running commands and older daemons omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub printed_bytes: Option<u64>,
    /// While the command runs, the bytes of its raw output that its decoded
    /// output up to the end of `output` came from. It differs from
    /// `output_offset + output.len()` only where invalid bytes became
    /// U+FFFD. Finished commands and older daemons omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_raw_end: Option<u64>,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// Base64 of NUL-terminated Unix environment entries. Values can be non-UTF-8.
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct InlineEnvironment(pub String);

impl std::fmt::Debug for InlineEnvironment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InlineEnvironment([redacted])")
    }
}

/// A best-effort request to deliver the head of the saved steering queue
/// during this exact generation. The queue remains authoritative.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SteeringRequest {
    pub lease: RunLease,
    pub stream_id: String,
    pub input_id: NodeId,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClientRequest {
    pub version: u32,
    pub request_id: CommandId,
    pub action: ClientAction,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ClientAction {
    /// Non-replayable, connection-scoped local terminal review.
    SecretReview(Box<crate::secret_use::Exchange>),
    /// Install invocation-local options before the first chat request.
    SetLaunchResources(Box<LaunchResources>),
    /// Export or import a persistent chat through private daemon staging.
    SessionTransfer(Box<SessionTransferAction>),
    /// Read only the session already bound on this connection.
    InspectPrompt {
        session_id: SessionId,
    },
    GetSessionResources {
        session_id: SessionId,
    },
    /// Echo the exact reviewed task so an older preview cannot approve a
    /// different migration after a reconnect or upgrade.
    DecideMemoryMigration {
        session_id: SessionId,
        prompt: String,
        run: bool,
    },
    ExpandPromptTemplate {
        session_id: SessionId,
        #[serde(with = "prompt_text")]
        input: String,
        /// Expand `input` as a prompt template only, never as a `/skill:`
        /// command. A `/skill:` command expands as a template after the
        /// client reports that the named skill could not be loaded, so the
        /// client asks again with this set. A daemon from before the field ignores it and
        /// answers with the same error.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        templates_only: bool,
    },
    /// Create a memory-only root chat and bind this connection to its journal.
    OpenEphemeral {
        request: Box<CommandRequest>,
        environment: InlineEnvironment,
    },
    /// Open a private chat for this connection alone. When supplied, the
    /// source must still be the exact active branch displayed by the client.
    OpenAnonymous {
        request: Box<CommandRequest>,
        environment: InlineEnvironment,
        source: Option<Branch>,
    },
    /// Select the journal for all following operations, including reads and uploads.
    BindSession {
        session_id: SessionId,
    },
    /// Join the existing memory-only journal on a second connection of
    /// the client that created it. Never opens or revives a chat. Anonymous
    /// chats cannot be joined, even by their creator.
    BindEphemeral {
        session_id: SessionId,
        creation: CommandId,
    },
    /// Allow a service update to replace this untouched local preview
    /// for ten seconds, or withdraw that permission immediately. Only a
    /// bound opener may renew it. Explicitly temporary chats and previews
    /// with local edits must never opt in.
    PreviewUpdate {
        session_id: SessionId,
        creation: CommandId,
        allow: bool,
    },
    ListEphemeral,
    ListUncertainEphemeralEffects {
        after: Option<ToolInvocationId>,
        limit: u32,
    },
    ReconcileEphemeralEffect {
        run_id: RunId,
        tool_id: ToolInvocationId,
        is_error: bool,
    },
    Status,
    GetMcpStatus,
    GetExtensionStatus,
    /// Starts this chat's enabled extensions as needed and lists their commands.
    /// `reload` first restarts the chat's idle extension processes.
    ListExtensionCommands {
        session_id: SessionId,
        #[serde(default)]
        reload: bool,
    },
    RunExtensionCommand(Box<ExtensionCommandRequest>),
    GetDisplayProfile,
    GetChatModels {
        session_id: SessionId,
    },
    SetChatModels(ChatModelUpdate),
    /// Read the observer settings for one saved parent chat.
    GetObserverSettings {
        session_id: SessionId,
    },
    /// Replace the settings even during a turn. Returns the saved settings.
    SetObserverSettings {
        session_id: SessionId,
        settings: ObserverSettings,
    },
    /// The daemon's routable models and its default, without a chat.
    ListChatModels,
    /// Resolve one of the chat's external providers again and run its
    /// explicit checks with the chat's environment snapshot (EP §6.5's
    /// Recheck): the CLI's version, its own login cross-check and a free
    /// reachability request. Protocol 9 added it, so an older daemon
    /// answers it with a version mismatch.
    CheckProvider {
        session_id: SessionId,
        provider: ExternalProviderId,
    },
    /// Like GetSession, with a cheap check for changes invisible in
    /// the current branch. No event bodies or other branch contents.
    GetSessionActivity {
        session_id: SessionId,
        branch_id: BranchId,
        after: Option<UsageCursor>,
        /// Ask for the bound chat's checkout on the daemon host.
        #[serde(default, skip_serializing_if = "is_false")]
        checkout: bool,
    },
    GetSessionStats {
        session_id: SessionId,
        /// The automatic footer only needs totals. Older daemons can
        /// ignore this and return the full breakdown on the same read.
        #[serde(default, skip_serializing_if = "is_false")]
        aggregate_only: bool,
    },
    /// On the owning connection only. Return Session immediately while
    /// counting or AnonymousSession with the result of a previous poll.
    PollAnonymousStats {
        session_id: SessionId,
    },
    GetSessionCard {
        session_id: SessionId,
    },
    GetGoalCard {
        session_id: SessionId,
    },
    Lifecycle(LifecycleCommand),
    Engine(EngineCommand),
    Execute(Box<CommandRequest>),
    /// Runtime accepts exactly BeginTurn and schedules only a newly applied run.
    StartTurn(Box<CommandRequest>),
    /// A distinct action so an older daemon cannot accept half a submission.
    /// On success the command receipt covers creation and the first turn.
    StartFirstTurn(Box<crate::FirstTurnRequest>),
    /// Save an empty local draft with its first goal.
    StartFirstGoal(Box<crate::FirstTurnRequest<GoalRequest>>),
    /// Save an empty local draft with its first shell command.
    StartFirstShell(Box<crate::FirstTurnRequest<UserShellRequest>>),
    /// Cancel a first command even if its launch receipt was lost. Returns
    /// UserShell(None) when no command was accepted. Never starts work.
    CancelFirstShell(Box<crate::FirstTurnRequest<UserShellRequest>>),
    /// An ordinary prompt after a refused attempt to steer this exact
    /// goal. The target is an admission check. Replays of a committed
    /// prompt return the existing receipt without testing the goal again.
    /// A daemon without the guard must refuse the whole request.
    StartHeldTurn {
        target: GoalTarget,
        request: Box<CommandRequest>,
    },
    /// Runtime accepts exactly ResumeRun and schedules its fresh executor epoch.
    ResumeTurn(Box<CommandRequest>),
    /// Runtime accepts exactly RequestRunPause, then signals cancellation.
    CancelTurn(Box<CommandRequest>),
    SteerTurn(SteeringRequest),
    /// Pause only a backoff that is still scheduled when the journal
    /// applies the request. Replies with the paused run, or ActiveRun(None).
    CancelScheduledRetry {
        session_id: SessionId,
    },
    /// Stop an unclaimed standalone timer. A stale invocation cannot
    /// cancel the current wait or interrupt a newly started turn.
    CancelTimer {
        session_id: SessionId,
        invocation: ToolInvocationId,
    },
    /// Cancel only the named reminder version the terminal displayed.
    CancelWakeTimer {
        session_id: SessionId,
        invocation: ToolInvocationId,
    },
    /// Cancel only the displayed direct assignments and their descendants.
    CancelActiveAgents {
        session_id: SessionId,
        assignments: Vec<(AgentId, EventSequence)>,
    },
    GoalCommand(Box<GoalRequest>),
    GetGoal {
        session_id: SessionId,
        goal_id: Option<GoalId>,
    },
    ListGoals {
        session_id: SessionId,
        after: Option<GoalId>,
        limit: u32,
    },
    AgentCommand(Box<AgentControlRequest>),
    GetAgent {
        agent_id: AgentId,
    },
    /// Hide terminal assignments from this parent's interactive list.
    /// This changes only the display preference on the daemon host.
    ClearAgentList {
        parent_id: SessionId,
    },
    ListAgents {
        parent_id: SessionId,
        after: Option<AgentId>,
        limit: u32,
        /// The default preserves full history, including for name lookup.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        visible_only: bool,
        /// Accept [`ServerResult::AgentsWithCapacity`] on the first page.
        /// A plain list remains valid, including from an older daemon.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        include_capacity: bool,
    },
    /// Mail after `after` and, when given, before `before`, with each
    /// item's acceptance time and state.
    ReadAgentInbox {
        session_id: SessionId,
        after: MailSequence,
        limit: u32,
        /// Only mail its recipient's model has not answered after reading,
        /// and the questions it still owes answers to.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        unread_only: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        newest_first: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<MailSequence>,
    },
    /// The bounded summary of a chat's agent mail that its pending area
    /// shows.
    GetMailboxSummary {
        session_id: SessionId,
        /// Advertise support on the submitting terminal connection only.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        gent_secrets: bool,
    },
    /// Available only in response to a review on this connection.
    GentSecretDecision {
        session_id: SessionId,
        review: CommandId,
        decision: GentSecretDecision,
    },
    /// Background jobs still running: one chat's, or every chat's.
    ListJobs {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<SessionId>,
    },
    /// Kill a running background job's process group. Its chat hears that
    /// the user killed it. Answers with the ended job.
    KillJob {
        job_id: JobId,
    },
    /// Up to MAX_ACTIVITY_ROWS rows of live work in saved chats, grouped by root.
    ListActivity,
    /// Read the published engine and slot owners without contacting a worker.
    MonitorEngine,
    ListSessions {
        limit: u32,
    },
    ListSessionPage {
        before: Option<SessionCursor>,
        limit: u32,
    },
    /// Archived (deleted) chats, newest first, with the same cursor rules as
    /// [`ClientAction::ListSessionPage`].
    ListArchivedSessions {
        before: Option<SessionCursor>,
        limit: u32,
    },
    ReadBlob {
        reference: BlobRef,
        offset: u64,
        length: u32,
    },
    /// Consecutive parts on this connection. The final reply is StoredBlob.
    StoreBlobPart {
        upload_id: CommandId,
        image: bool,
        offset: usize,
        total: usize,
        base64: String,
    },
    StoreTextBlob {
        base64: String,
    },
    StoreImageBlob {
        base64: String,
    },
    GetSession {
        session_id: SessionId,
    },
    GetBranch {
        branch_id: BranchId,
    },
    GetRun {
        run_id: RunId,
    },
    GetActiveRun {
        session_id: SessionId,
    },
    /// What started a run Quip started on its own, such as a turn woken by
    /// agent mail. `None` for a run a user prompt started.
    GetRunOrigin {
        run_id: RunId,
    },
    /// Read a stopped chat's editable message without taking it out of
    /// the journal. Ordinary queue previews remain bounded.
    GetQueuedDraft {
        session_id: SessionId,
        branch_id: BranchId,
        draft: QueuedDraftId,
    },
    GetQueuedInputs {
        session_id: SessionId,
        branch_id: BranchId,
    },
    GetTurnPreview {
        run_id: RunId,
        after: Option<PreviewCursor>,
    },
    /// A larger snapshot of a generating stream in the bound chat, on
    /// demand. Returns `TurnPreview(None)` if that exact stream has ended
    /// or changed. The byte offsets still describe any clipped prefix.
    /// This read carries no notices. Older daemons answer InvalidRequest.
    InspectTurnPreview {
        lease: RunLease,
        stream_id: String,
    },
    ListRuns {
        session_id: Option<SessionId>,
        after: Option<RunId>,
        limit: u32,
    },
    GetTool {
        tool_id: ToolInvocationId,
    },
    ListRunTools {
        run_id: RunId,
        after: Option<ToolInvocationId>,
        limit: u32,
    },
    /// Display facts for up to [`MAX_TOOL_SUMMARY_IDS`] of a chat's tool
    /// calls, without their arguments or output. Unknown IDs are left out.
    /// A daemon too old for this request answers `InvalidRequest`.
    GetToolSummaries {
        session_id: SessionId,
        call_ids: Vec<String>,
    },
    /// A saved edit or write patch, cut to at most `max_bytes` (1 to
    /// [`MAX_TOOL_PATCH_BYTES`]) at a line boundary. Earlier creations
    /// supply additions from the saved content. The reply omits other
    /// arguments and output. Older daemons may answer `InvalidRequest`.
    GetToolPatch {
        tool_id: ToolInvocationId,
        max_bytes: u32,
    },
    ReadBranch {
        branch_id: BranchId,
        before: Option<NodeId>,
        limit: u32,
        /// Accept a shared header for a contiguous history page. Older
        /// daemons ignore this field and always return ordinary nodes.
        #[serde(default, skip_serializing_if = "is_false")]
        compact: bool,
    },
    ReadSessionTree {
        session_id: SessionId,
        after: Option<NodeId>,
        limit: u32,
    },
    GetSessionNode {
        session_id: SessionId,
        node_id: NodeId,
    },
    UserShell(Box<UserShellAction>),
    BranchSummary(Box<BranchSummaryAction>),
    Compact(Box<CompactionAction>),
    ReadEvents {
        after: EventSequence,
        limit: u32,
    },
    ReadMail {
        session_id: SessionId,
        after: MailSequence,
        limit: u32,
    },
    GetMailbox {
        session_id: SessionId,
    },
    // jsonl-rpc: the session RPC's long-poll. Additive, so no protocol bump:
    // a daemon without it answers `InvalidRequest` with a restart hint.
    /// This chat's journal events after `after`, with the newest preview of
    /// the watched run past the watch's cursor. Answers at once when either
    /// has something new, else waits up to `wait_ms` (at most
    /// [`MAX_EVENT_WAIT_MS`]) for a commit to the chat or a newer snapshot.
    /// `limit` bounds the events as [`ClientAction::ReadEvents`] does; 0
    /// reads only the heads and answers at once. Holds no admission and no
    /// journal job while it waits.
    WaitEvents {
        session_id: SessionId,
        after: EventSequence,
        limit: u32,
        preview: Option<PreviewWatch>,
        wait_ms: u32,
    },
    // jsonl-rpc: the session RPC's page reads, additive as `WaitEvents` is.
    /// The model context of this chat's active branch, as the next turn's
    /// executor projects it but without the system prompt: messages
    /// `offset..offset + limit`, oldest first, in a page bounded as
    /// [`ClientAction::ReadEvents`] pages are. `limit` 0 reads only the total.
    /// Each read projects the whole context, so cache the total by branch and
    /// context revision rather than polling it. A context the executor would
    /// refuse, as one past its message or text bounds, answers
    /// [`ErrorCode::Conflict`] with the executor's reason, as does a branch
    /// that keeps changing while it is projected.
    ReadContext {
        session_id: SessionId,
        offset: u32,
        limit: u32,
    },
    /// This chat's nodes after `after`, on every branch, in the order they
    /// were appended, so each comes after its parent. An `after` that is not
    /// one of the chat's nodes answers [`ErrorCode::NotFound`]. Bounded as
    /// [`ClientAction::ReadEvents`] pages are; continue from the last
    /// returned node.
    ReadSessionNodes {
        session_id: SessionId,
        after: Option<NodeId>,
        limit: u32,
    },
    // env-robustness
    /// A `RefreshSessionEnvironment` or `SetSessionCwdOverride` command. The
    /// daemon checks the snapshot file and directory it names before the
    /// command commits, and answers with the command's receipt.
    SessionEnvironment(Box<CommandRequest>),
    /// Snapshot files as a whole, such as a purge of those no chat names.
    /// They belong to the persistent store, so a connection bound to an
    /// ephemeral chat reaches them too.
    Environments(EnvironmentAction),
    // mcp-reload
    /// Read or change one chat's MCP connections.
    Mcp(Box<McpSessionRequest>),
    // project-trust
    /// Read the trust of a chat's folder and the resources it defines. Never
    /// writes. The handshake does not say whether a daemon serves this
    /// request and the next: one of this protocol version may refuse both
    /// with `InvalidRequest`, and a client then reports project trust as
    /// unavailable from that daemon.
    GetProjectTrust {
        session_id: SessionId,
    },
    /// Save a trust choice for a chat's folder, or for the chat alone.
    SetProjectTrust(Box<ProjectTrustUpdate>),
    // mcp-reload
    /// Reload a chat's resources for `/reload`: restart its MCP connections
    /// unless a turn runs in it, then read its inventory. Busy while the
    /// daemon stops.
    ReloadSessionResources {
        session_id: SessionId,
    },
    // auto-probe
    /// Start, watch or cancel a capacity probe. Daemons from before it
    /// answer `invalid_request`.
    Capacity(Box<CapacityCommand>),
    // external-providers
    /// The phase of the run's newest preview, for a client that does not
    /// show the preview. Unlike [`ClientAction::GetTurnPreview`] it hands
    /// no preview over, so the preview's one-time notices stay due for the
    /// client that shows them.
    GetTurnPhase {
        run_id: RunId,
    },
    // cli-flags
    /// A chat's saved tool selection and its ancestors', as the daemon
    /// reads them at the chat's next check. A journal read: a daemon without
    /// a model answers it, and a connection bound to an ephemeral chat reads
    /// that chat's journal. Change the selection with `SetChatTools`.
    GetChatTools {
        session_id: SessionId,
    },
    /// The persistent chat a command line names by its ID or the start of
    /// it, as `--session` and `--fork` do: the chat with this ID, deleted or
    /// not, else the most recently updated chat that is not deleted and
    /// whose ID starts with it, a root chat before a sub-agent's, then one
    /// stored in `cwd`. Case does not matter. An ephemeral chat is never
    /// found, and a connection bound to one is refused, as for the other
    /// operations that need a persistent chat. A journal read that a daemon
    /// without a model answers.
    ResolveSession {
        reference: String,
        cwd: String,
    },
    // gent-host
    /// Hand one message from outside Quip to one chat as external waking
    /// mail (`quip deliver`). Additive, so no protocol bump: a daemon from
    /// before it cannot read the request and answers `InvalidRequest` with a
    /// restart hint. Answers [`ServerResult::ExternalMail`].
    DeliverExternalMail(Box<ExternalMailRequest>),
    // model-install
    /// Install curated models as daemon jobs, and list, watch or cancel
    /// them. Daemons from before it answer `invalid_request`, which a client
    /// shows as [`crate::models::older_service_state`].
    Models(Box<ModelCommand>),
    // performance
    /// The nodes after `after` on the branch's current path, newest first,
    /// in [`ServerResult::Nodes`], bounded as [`ClientAction::ReadBranch`]
    /// pages are. When they fit, the last is the child of `after`; when they
    /// do not, the reply is the branch's newest page, as `ReadBranch` without
    /// a cursor reads it. `after` at the head reads nothing. A node that is
    /// not on the current path answers [`ErrorCode::Conflict`]; read the
    /// branch again with `ReadBranch`. Protocol 12 added it.
    ReadBranchAfter {
        branch_id: BranchId,
        after: NodeId,
        limit: u32,
    },
    /// The cards of up to [`MAX_SESSION_CARDS`] chats in one request, each
    /// as [`ClientAction::GetSessionCard`] reads it, in
    /// [`ServerResult::SessionCards`] in the order asked. The connection's
    /// journal answers, so an ephemeral chat's card still comes from
    /// `GetSessionCard`. The daemon reads each card in a journal job of its
    /// own, so other requests run between them. Protocol 12 added it.
    ListSessionCards {
        ids: Vec<SessionId>,
    },
    /// The chat `quip continue` opens in `cwd`, in
    /// [`ServerResult::SessionMatch`]: the most recently updated chat stored
    /// there that is neither deleted nor a sub-agent's, found in one journal
    /// read instead of a walk through every newer chat. Directories are
    /// compared by their components, so `cwd` should be canonical, as stored
    /// directories are. It names persistent chats only, so a connection
    /// bound to an ephemeral chat is refused. Protocol 12 added it.
    LatestSessionAt {
        cwd: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServerResponse {
    pub version: u32,
    pub request_id: CommandId,
    pub result: Result<ServerResult, ProtocolError>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ServerResult {
    SecretReview(Box<crate::secret_use::Reply>),
    ChildModelDecisionRecorded,
    MediaDecisionRecorded,
    LaunchResourcesSet,
    PreviewUpdate,
    /// Whether the current generation was notified. The journal records delivery.
    SteeringRequested(bool),
    SessionTransfer(Box<SessionTransferResult>),
    SessionResources(ResourceInventory),
    MemoryMigrationDecided {
        agent_id: Option<AgentId>,
    },
    PromptInspection(PromptInspection),
    ExpandedPrompt(#[serde(with = "prompt_text::optional")] Option<String>),
    Engine(EngineStatus),
    Activity(Vec<ChatActivity>),
    UncertainEphemeralEffects(Vec<(RunId, ToolInvocationId)>),
    EphemeralEffectReconciled {
        run_id: RunId,
        tool_id: ToolInvocationId,
        is_error: bool,
    },
    BoundSession {
        session: Session,
        ephemeral: bool,
    },
    QueuedInputs(Vec<QueuedInputPreview>),
    QueuedDraft(Option<QueuedInput>),
    Lifecycle(LifecycleStatus),
    McpStatuses(Vec<McpServerStatus>),
    ExtensionStatuses(Vec<ExtensionStatus>),
    ExtensionCommands(ExtensionCommandList),
    ExtensionCommand(Box<ExtensionCommandOutcome>),
    DisplayProfile(Option<DisplayProfile>),
    ChatModels(ChatModelState),
    ObserverSettings(ObserverSettings),
    ChatModelCatalog(ChatModelCatalog),
    ProviderCheck(Box<ProviderCheckReport>),
    SessionCard(SessionCard),
    SessionStats(SessionStats),
    /// The branch head was captured with the count. The accompanying
    /// session metadata, like GetSession, is current at the time of polling.
    AnonymousSession {
        session: Session,
        stats: Box<Result<(Branch, SessionStats), ProtocolError>>,
    },
    GoalCard(Option<GoalCard>),
    SessionTree(Box<SessionTreePage>),
    SessionNode(Box<ConversationNode>),
    UserShell(Option<Box<UserShellRecord>>),
    BranchSummary(BranchSummaryStatus),
    Compaction(CompactionStatus),
    Status {
        journal_version: u32,
        last_event: EventSequence,
        daemon_pid: u32,
    },
    Command(Box<CommandOutcome>),
    GoalCommand(GoalOperationOutcome),
    Goal(Option<Box<GoalView>>),
    Goals(Vec<GoalRecord>),
    AgentCommand(Box<AgentOutcome>),
    AgentWorkspace(Box<ToolOutcome>),
    Agent(Box<AgentRecord>),
    AgentListCleared(u32),
    Agents(Vec<AgentRecord>),
    /// Only for a client that requested capacity on its first list page.
    AgentsWithCapacity {
        agents: Vec<AgentRecord>,
        additional_agents: AdditionalAgents,
    },
    AgentInbox(Vec<AgentInboxItem>),
    MailboxSummary(Box<MailboxSummary>),
    GentSecretReviewed {
        launch: Option<Box<GentSecretLaunch>>,
    },
    Jobs(Vec<JobRecord>),
    TimerCancelled(bool),
    WakeTimerCancelled(bool),
    ActiveAgentsCancelled(u32),
    Sessions(Vec<Session>),
    BlobChunk {
        reference: BlobRef,
        offset: u64,
        bytes: Vec<u8>,
    },
    BlobProgress {
        received: usize,
    },
    StoredBlob(BlobRef),
    /// Recount if a branch other than the requested one changed, the
    /// source mapping changed or the intervening page was too large.
    SessionActivity {
        session: Session,
        cursor: UsageCursor,
        recount: bool,
        /// Optional display text for a remote footer. Absent on older
        /// daemons, during discovery and outside a checkout.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checkout: Option<String>,
    },
    Session(Session),
    Branch(Branch),
    Run(Run),
    ActiveRun(Option<Run>),
    RunOrigin(Option<RunOrigin>),
    /// None means unchanged or unavailable; durable run state takes precedence.
    TurnPreview(Option<TurnPreview>),
    Runs(Vec<Run>),
    Tool(ToolInvocation),
    Tools(Vec<ToolInvocation>),
    /// `more` lists requested IDs left out to keep the summaries within
    /// [`MAX_TOOL_SUMMARY_BYTES`]; ask for them again.
    ToolSummaries {
        summaries: Vec<ToolSummary>,
        more: Vec<String>,
    },
    /// `patch` is `None` when there is no saved file diff. `truncated` marks
    /// a shortened preview or a reply cut at `max_bytes`. `blob` is the
    /// full patch artifact when available. The optional `display` facts let
    /// a client number the diff lines.
    ToolPatch {
        patch: Option<String>,
        truncated: bool,
        blob: Option<BlobRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display: Option<ToolDisplay>,
    },
    Nodes(Vec<ConversationNode>),
    Events(Vec<JournalEvent>),
    Mail(Vec<MailItem>),
    Mailbox(MailboxCursor),
    // jsonl-rpc.
    EventWait(Box<EventWait>),
    Context(Box<ContextPage>),
    SessionNodes(Vec<ConversationNode>),
    // env-robustness
    EnvironmentPurge(PurgeReport),
    EnvironmentList(EnvironmentPage),
    // mcp-reload
    /// The chat's MCP servers after the requested action.
    McpSession(Box<McpSessionView>),
    // project-trust
    /// A chat folder's trust, also after a choice was saved.
    ProjectTrust(Box<ProjectTrustView>),
    // mcp-reload
    /// A chat's resources after a reload.
    ResourcesReloaded(Box<ResourceReload>),
    // auto-probe
    Capacity(Box<CapacityStatus>),
    // external-providers
    /// `None` when the daemon holds no preview of the run.
    TurnPhase(Option<TurnPhase>),
    // cli-flags
    ChatTools(ChatToolsState),
    /// The chat a [`ClientAction::ResolveSession`] reference or a
    /// [`ClientAction::LatestSessionAt`] directory names, if any.
    SessionMatch(Option<Session>),
    // gent-host
    /// The receipt of [`ClientAction::DeliverExternalMail`], or its refusal.
    ExternalMail(Box<ExternalMailOutcome>),
    // model-install
    Models(Box<ModelReply>),
    // performance
    /// The cards [`ClientAction::ListSessionCards`] asked for, in the order
    /// asked. `more` lists the asked chats left out to keep the cards within
    /// [`MAX_PAGE_BYTES`] of JSON, or once the request has read cards for a
    /// quarter of a second, the first card always included; ask for them
    /// again. A chat the journal does not hold is in neither.
    SessionCards {
        cards: Vec<SessionCardEntry>,
        more: Vec<SessionId>,
    },
    // performance
    /// Only sent in response to an explicit opt-in on ReadBranch.
    BranchPage(BranchPage),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{code:?}: {message}")]
pub struct ProtocolError {
    pub code: ErrorCode,
    pub message: String,
    /// What a client can act on beyond the message, such as the chat whose
    /// working directory is missing. Older daemons send none, and older
    /// clients ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<ErrorDetail>,
}

impl ProtocolError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            detail: None,
        }
    }

    /// This needs user action. Automatic retries for a busy daemon cannot
    /// make a full device writable.
    pub fn storage_full(area: StorageArea) -> Self {
        let target = match area {
            StorageArea::Journal => "journal",
            StorageArea::Blobs => "chat files",
            StorageArea::Environment => "chat environment",
            StorageArea::Settings => "settings",
            StorageArea::Other => "data",
        };
        Self::new(
            ErrorCode::Internal,
            format!("No space left on device while writing the {target}. Free space, then retry."),
        )
        .with_detail(ErrorDetail::StorageFull { area })
    }

    pub fn with_detail(mut self, detail: ErrorDetail) -> Self {
        self.detail = Some(detail);
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    VersionMismatch,
    InvalidRequest,
    NotFound,
    Conflict,
    Busy,
    Internal,
}

// jsonl-rpc: `ClientAction::WaitEvents`.

/// The longest a [`ClientAction::WaitEvents`] waits, whatever it asks for. It
/// keeps the answer inside the daemon's 30 s response write limit and 60 s
/// idle limit.
pub const MAX_EVENT_WAIT_MS: u32 = 25_000;

/// The run whose preview a [`ClientAction::WaitEvents`] also watches.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewWatch {
    pub run_id: RunId,
    /// The newest snapshot the client holds, as for
    /// [`ClientAction::GetTurnPreview`].
    pub after: Option<PreviewCursor>,
}

/// An answer to [`ClientAction::WaitEvents`]. The events and both heads come
/// from one journal read.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventWait {
    /// The chat's events after the request's cursor, oldest first, bounded
    /// as a [`ClientAction::ReadEvents`] page is.
    pub events: Vec<JournalEvent>,
    /// The journal's newest event at the read. Once `events` reaches
    /// `session_head`, the chat has no other event up to `head`, so the next
    /// wait may start from `head`.
    pub head: EventSequence,
    /// The chat's newest event at the read, or 0 if it has none.
    pub session_head: EventSequence,
    /// The watched run's newest snapshot past the watch's cursor. Unless it
    /// only grew the generating stream the cursor names, it was taken before
    /// the read, so everything the executor committed before storing it is
    /// in `events` or at or before the request's cursor. Withheld until the
    /// request's cursor or the last of `events` reaches `session_head`, so
    /// with `limit` 0 until the cursor has.
    pub preview: Option<TurnPreview>,
    /// The wait ran out with nothing new.
    pub timed_out: bool,
}

// jsonl-rpc: `ClientAction::ReadContext`.

/// An answer to [`ClientAction::ReadContext`], from one projection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContextPage {
    /// The branch projected: the chat's active branch at the read.
    pub branch_id: BranchId,
    /// That branch's context revision, which the whole context is of.
    pub context_revision: Revision,
    /// The number of messages in the whole context.
    pub total: u32,
    /// The requested messages, oldest first. A byte limit can end the page
    /// before `limit`; continue from the offset after its last message.
    pub messages: Vec<ContextMessage>,
}

/// One message of a chat's model context.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContextMessage {
    /// The node the message comes from. A compaction's summary comes from its
    /// compaction node, and one node can give several messages, as received
    /// agent mail gives a call and its result.
    pub node_id: NodeId,
    /// When that node was appended.
    pub created_at: TimestampMs,
    /// The message as the model reads it, after context edits.
    pub message: Message,
}

/// Why a refusal happened, in a form a client can act on. It holds IDs,
/// paths and kinds, never environment names or values. A kind from a newer
/// daemon reads as `Unknown`, and the client shows the message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ErrorDetail {
    /// This BeginTurn was refused before admission. A saved root can
    /// submit its prompt to the branch queue instead of retrying the turn.
    WorkspaceBusy,
    /// Enter raced a goal going on hold. No input was queued. A new
    /// ordinary prompt can use these revisions with StartHeldTurn.
    GoalOnHold {
        status: GoalStatusKind,
        target: GoalTarget,
        context_revision: Revision,
        stopped_goal: Option<RunLease>,
    },
    /// The write could not be persisted. Free space before retrying.
    StorageFull { area: StorageArea },
    /// The directory the chat would run in does not exist: its override when
    /// it has one, else its stored `cwd`.
    MissingWorkingDirectory {
        session_id: SessionId,
        cwd: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd_override: Option<String>,
    },
    /// The chat's environment snapshot cannot be used, so nothing that needs
    /// it runs; the daemon's own environment is never used instead.
    EnvironmentUnavailable {
        session_id: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        environment: Option<EnvironmentId>,
        problem: EnvironmentProblem,
    },
    #[serde(other)]
    Unknown,
}

/// Which storage needs attention. Never carries private paths or file names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageArea {
    Journal,
    Blobs,
    Environment,
    Settings,
    #[serde(other)]
    Other,
}

/// What is wrong with a chat's environment snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentProblem {
    /// The chat has no snapshot, as an imported chat before its first binding.
    NotBound,
    /// The snapshot file is gone.
    Missing,
    /// The file is not a private regular file of this user, or cannot be read.
    Unreadable,
    /// The file is not a snapshot this build can read.
    Invalid,
    /// The snapshot sets `SHELL` to something other than an existing absolute file.
    InvalidShell,
    #[serde(other)]
    Unknown,
}

// env-robustness
mod environments;
pub use environments::*;

// cli-flags: `ClientAction::GetChatTools`.

/// A chat's saved tool selection, with what caps it from above.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatToolsState {
    pub session_id: SessionId,
    /// The chat's own selection and its revision, which `SetChatTools`
    /// expects. A chat that never saved one has default flags at revision 0.
    pub record: ToolFlagRecord,
    /// Each ancestor's saved flags, the parent first and the root last, or
    /// `None` for an ancestor without a selection. Empty for a root chat.
    /// Every one of them caps the chat, as do the `[tools]` settings.
    pub ancestors: Vec<Option<ToolFlags>>,
}

// gent-host
mod external_mail;
pub use external_mail::*;

// performance: `ClientAction::ListSessionCards`.

/// The most chats one [`ClientAction::ListSessionCards`] names.
pub const MAX_SESSION_CARDS: usize = 100;

/// One chat's card in [`ServerResult::SessionCards`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCardEntry {
    pub session_id: SessionId,
    pub card: SessionCard,
}
