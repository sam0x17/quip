use super::memory::Access;
use super::selection::Scope;
use super::{
    Executor, ExecutorError, Future, LoadedContext, NativeProjection, NodePayload, Pin, ToolError,
    ToolResult,
};
use quip_tools::native::{ActiveJob, Cancellation};
pub use quip_types::AgentInterruptArgs;
use quip_types::{
    AGENT_REASON_BYTES, AgentId, AgentPermissions, AgentSendArgs, AgentSpawnArgs, AgentWait,
    AgentWorkspaceChange, AgentWorkspaceChangeKind, COORDINATION_UPDATE,
    COORDINATION_UPDATE_SECTION, MailId, REMINDER_OFFER, REMINDER_OFFER_SECTION, RunLease,
    SystemPatch, ToolDefinition, ToolFilter, ToolInvocation, ToolInvocationId,
    validate_agent_model_options,
};
use serde::Deserialize;
use serde_json::{Value, json};

pub type CoordinatedFuture<'a> =
    Pin<Box<dyn Future<Output = Result<CoordinatedResult, ToolError>> + Send + 'a>>;

/// A read-only snapshot for a request that can spawn children.
#[derive(Clone, Copy, Debug)]
pub struct AgentRoom {
    /// Remaining children under the chat and root limits.
    pub remaining: u16,
    /// Window granted to a default child on the current managed model.
    pub child_window: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum HintMode {
    Full,
    WithoutPreview,
    Omit,
}

/// Reserve the optional suffix and return the next smaller mode for a
/// retry if the prepared request still exceeds a model or transport limit.
/// The memory preview is last. Drop the entire wrapped block or none of it.
pub(super) fn reserve_hint(
    costs: &mut crate::compaction::ContextCosts,
    policy: crate::compaction::CompactionPolicy,
    hint: &mut String,
    preview_start: Option<usize>,
) -> HintMode {
    if let Some(start) = preview_start {
        if costs.try_reserve_hint(policy, hint.len()) {
            return HintMode::WithoutPreview;
        }
        hint.truncate(start);
    }
    if !costs.try_reserve_hint(policy, hint.len()) {
        hint.clear();
    }
    HintMode::Omit
}

impl AgentRoom {
    // The clock and hint can share a wire message with the user's own text.
    // Label the source on every path, including when no pool estimate exists.
    fn hint(self, estimate: impl FnOnce(u64) -> Option<(u16, u16)>) -> String {
        let remaining = self.remaining;
        if remaining == 0 {
            return "\n[Quip capacity. Runtime estimate only | extra agents=0]".into();
        }
        let total = format!("total incl queued={remaining}");
        let Some((tokens, (now, waiting))) = self
            .child_window
            .and_then(|tokens| Some((tokens, estimate(tokens)?)))
        else {
            return format!(
                "\n[Quip capacity. Runtime estimate only | extra agents | parallel=unknown | {total}]"
            );
        };
        let size = if tokens.is_multiple_of(1024) {
            format!("{}K", tokens / 1024)
        } else {
            format!("{tokens} tokens")
        };
        let now = now.min(remaining);
        let waiting = waiting.min(remaining);
        format!(
            "\n[Quip capacity. Runtime estimate only | extra agents at {size} | \
             parallel now={now} | if this chat idle={waiting} | {total}]"
        )
    }
}

/// Commands, output and monitor labels never enter the clock suffix.
fn job_hint(jobs: &mut [ActiveJob]) -> String {
    // Job IDs date the handoff, which can be long after launch.
    jobs.sort_unstable_by_key(|job| (std::cmp::Reverse(job.elapsed), job.id));
    let mut shown = jobs
        .iter()
        .take(4)
        .map(|job| {
            let id = job.id.short();
            let Some(elapsed) = job.elapsed else {
                return id;
            };
            let kind = if job.monitor { "monitor" } else { "shell" };
            let age = quip_types::models::human_duration(elapsed.as_secs());
            let limit = if job.no_timeout { " no timeout" } else { "" };
            format!("{id} {kind} {age}{limit}")
        })
        .collect::<Vec<_>>();
    // Fit whole entries in the existing clock budget.
    while !shown.is_empty() {
        let more = match jobs.len() - shown.len() {
            0 => String::new(),
            n => format!(", +{n} more"),
        };
        let body = format!(
            "{} running ({}{more}). Review background_jobs. \
             Agent capacity and wake timers are separate.]",
            jobs.len(),
            shown.join(", ")
        );
        if body.len() <= 160 {
            return format!("\n[Quip background jobs in this chat: {body}");
        }
        shown.pop();
    }
    String::new()
}

// Compaction can be off or already attempted. Even above its trigger,
// an otherwise valid prompt must keep the space reserved for the response.
pub(super) fn hint_crosses_limit(
    policy: crate::compaction::CompactionPolicy,
    input: u64,
    bytes: usize,
) -> bool {
    if bytes == 0 {
        return false;
    }
    let without = input.saturating_sub(bytes as u64);
    [
        policy.trigger_tokens(),
        policy.automatic_trigger_tokens(),
        policy.context_window.saturating_sub(policy.output_tokens),
    ]
    .into_iter()
    .any(|limit| without <= limit && input > limit)
}

// A goal or one-turn reply can replace the old tool catalog before the
// chat can use wake_timer. Keep its original server prefix in the name of
// an empty section. Checkpoints retain it, rendered prompts omit it.
const DEFERRED_UPDATE: &str = "quip_deferred_update_v1:";

fn native_prefix(prefix: &str) -> bool {
    prefix
        .strip_prefix(super::browser::MCP_TOOL_PREFIX)
        .and_then(|suffix| suffix.strip_suffix("__"))
        .is_some_and(|server| !server.is_empty() && !server.contains("__"))
}

fn legacy_gent_prefix(existing: &[ToolDefinition]) -> Option<&str> {
    let mut matches = existing
        .iter()
        .filter_map(|tool| tool.name.strip_suffix("gent_identity"))
        .filter(|prefix| {
            native_prefix(prefix)
                && existing
                    .iter()
                    .any(|tool| tool.name.strip_suffix("gent_file_paths") == Some(*prefix))
        });
    let prefix = matches.next()?;
    // Multiple native connections need an explicit choice of server.
    matches.next().is_none().then_some(prefix)
}

/// The daemon validates relationships and persists each operation under its tool invocation.
pub trait CoordinatedTools: Send + Sync {
    /// Direct children with an advisory write lock on this turn's checkout.
    fn shared_writers(&self) -> Vec<AgentId> {
        Vec::new()
    }

    /// This turn may use the daemon's saved, per-chat notes.
    fn supports_memory(&self) -> bool {
        false
    }

    /// Called by the blocking worker after a native tool returns, even
    /// after an unsuccessful shell command. Do not repeat the tool on error.
    fn sync_memory(&self) -> Result<(), String> {
        Ok(())
    }

    /// Final file sample and watcher fence, on a blocking worker before
    /// the journal exposes a pause, block or completed turn.
    fn settle_memory(&self) {}

    /// Queued input or mail continued the same turn instead.
    fn resume_memory(&self) {}

    /// Only the dedicated history reviewer authorized by the user. Its
    /// entire tool surface is restricted for the duration of the turn.
    fn memory_migration(&self) -> bool {
        false
    }

    /// Daemon-pinned history for a user-approved reviewer. The model
    /// cannot choose a session, branch, or head.
    fn migration_branch(&self) -> Option<&quip_types::Branch> {
        None
    }

    /// Resolve a direct child of this executor's chat to its own active
    /// branch and a bounded, redacted activity snapshot. Never wake it.
    fn child_history(
        &self,
        _agent_id: AgentId,
        _secrets: Option<std::sync::Arc<crate::redact::SecretRedactor>>,
    ) -> super::JournalFuture<'_, Option<(quip_types::Branch, Value)>> {
        Box::pin(async { Ok(None) })
    }

    /// The approved preview explicitly included a final parent checkpoint.
    /// Older grants only authorize updates to the working notes.
    fn review_checkpoint_enabled(&self) -> bool {
        false
    }

    /// Present only for an approved oldest-first memory review.
    fn review_index(&self) -> Option<&super::ReviewIndex> {
        None
    }

    /// Working copy for this turn, never the permanent state directory.
    fn memory_path(&self) -> Option<&std::path::Path> {
        None
    }

    /// Optional data for one request only. Do not journal a copy on recall.
    fn recalled_memory(&self) -> Pin<Box<dyn Future<Output = Option<String>> + Send + '_>> {
        Box::pin(async { None })
    }

    /// Optional topic hints for local selection only. Never retain these
    /// strings or forward them to another service.
    fn recalled_memory_for(
        &self,
        _queries: Vec<String>,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + '_>> {
        self.recalled_memory()
    }

    /// Full filtered notes from the working copy pinned to this turn.
    fn observer_memory(&self) -> Pin<Box<dyn Future<Output = Option<String>> + Send + '_>> {
        Box::pin(async { None })
    }

    /// Apply an observer edit only while both copies still match the notes
    /// it reviewed and the turn retains permission to change them.
    fn refine_memory(
        &self,
        _expected: String,
        _revised: String,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        Box::pin(async { false })
    }

    /// Only an attached client with a local, authenticated review path
    /// can provide this. Ordinary coordination never dispatches these calls.
    fn secret_service(&self) -> Option<&dyn super::SecretService> {
        None
    }

    /// Installation requires a local callback and an interactive user review.
    fn supports_media_setup(&self) -> bool {
        false
    }

    /// Can this chat introduce the interactive setup tool for the first time?
    fn can_introduce_media_setup(&self) -> bool {
        self.supports_media_setup()
    }

    /// Only a daemon serving a persistent root chat can deliver future prompts.
    fn supports_wake_timers(&self) -> bool {
        false
    }

    /// Read only this chat's saved tool receipts. Never contact Gent for an offer.
    fn has_legacy_gent_reminder(
        &self,
        _prefix: String,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        Box::pin(async { false })
    }

    /// Best effort only. A missing managed model means no local pool
    /// estimate is needed. Implementations must not reserve any resources.
    fn side_agent_room<'a>(
        &'a self,
        _managed_model: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Option<AgentRoom>> + Send + 'a>> {
        Box::pin(async { None })
    }

    /// A managed model served by independent workers has no shared pool.
    /// Count compatible workers without reserving or loading one.
    fn independent_child_room(&self, _model: &str, _tokens: u64) -> Option<(u16, u16)> {
        None
    }

    fn call<'a>(
        &'a self,
        lease: RunLease,
        invocation: ToolInvocationId,
        call: CoordinatedCall,
        cancellation: &'a Cancellation,
    ) -> CoordinatedFuture<'a>;
}

#[derive(Debug)]
pub struct CoordinatedResult {
    pub result: ToolResult,
    /// A successful wait recorded a dependency and needs to end this run.
    pub waiting: bool,
}

#[derive(Debug)]
pub enum CoordinatedCall {
    MediaSetup(quip_types::MediaKind),
    Spawn(AgentSpawnArgs),
    List(AgentListArgs),
    BackgroundJobs,
    Send(AgentSendArgs),
    Wait(AgentWait),
    WakeTimer(quip_types::WakeTimerAction),
    Interrupt(AgentInterruptArgs),
    FollowUp(AgentFollowUpArgs),
    Result(AgentTargetArgs),
    MailRead(AgentMailReadArgs),
    Workspace(AgentId, AgentWorkspaceChange),
}

/// The most messages one `agent_mail_read` call names.
pub const MAIL_READ_LIMIT: usize = 16;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentMailReadArgs {
    pub mail: Vec<MailId>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentListArgs {
    #[serde(default)]
    pub capacity: bool,
    #[serde(default)]
    pub models: bool,
    pub after: Option<AgentId>,
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentTargetArgs {
    /// UTF-8 byte offset into the latest report or follow-up.
    #[serde(default)]
    pub offset: u64,
    pub source: Option<String>,
    #[serde(default)]
    pub latest_answer: bool,
    pub agent_id: AgentId,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentFollowUpArgs {
    pub agent_id: AgentId,
    #[serde(default)]
    pub objective: Option<String>,
    #[serde(default)]
    pub question: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceTarget {
    agent_id: AgentId,
    source_commit: String,
    target_branch: String,
    target_commit: String,
}

const WAIT_MARKER: &str = "agent_wait_registered";

/// The result of a coordination call that a stopped turn never dispatched.
/// Nothing ran, so the call is a known refusal rather than an unknown effect.
pub const NOT_RUN: &str = "Not run: the turn was stopped before this call ran.";

/// Write the default into fresh calls before journaling. Existing calls
/// without a mode were issued under the old pause-only tool definition.
/// Never reinterpret them during replay, including after a crash.
pub(super) fn record_interrupt_mode(name: &str, arguments: &mut Value) {
    if name == ModelTool::Interrupt.name()
        && let Some(args) = arguments.as_object_mut()
    {
        args.entry("mode").or_insert_with(|| json!("close"));
    }
}

/// Schemas a persistent chat's coordinated-agent tools add to every request.
pub fn coordinated_tool_definitions() -> Vec<ToolDefinition> {
    ModelTool::ALL
        .into_iter()
        .map(ModelTool::definition)
        .collect()
}

#[derive(Clone, Copy)]
pub(super) enum ModelTool {
    MediaSetup,
    Spawn,
    List,
    BackgroundJobs,
    Send,
    Wait,
    WakeTimer,
    Interrupt,
    FollowUp,
    Result,
    MailRead,
    History,
    GitIntegrate,
    GitCleanup,
}

impl ModelTool {
    const ALL: [Self; 14] = [
        Self::MediaSetup,
        Self::Spawn,
        Self::List,
        Self::BackgroundJobs,
        Self::Send,
        Self::Wait,
        Self::WakeTimer,
        Self::Interrupt,
        Self::FollowUp,
        Self::Result,
        Self::MailRead,
        Self::History,
        Self::GitIntegrate,
        Self::GitCleanup,
    ];

    pub(super) fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tool| tool.name() == name)
    }

    /// Agent coordination commits in one journal transaction, so its outcome
    /// is always known. Git workspace changes run Git and can stay uncertain.
    pub(super) const fn coordination(self) -> bool {
        !matches!(self, Self::GitIntegrate | Self::GitCleanup)
    }

    fn available(self, executor: &Executor) -> bool {
        if matches!(self, Self::MediaSetup) {
            return !executor.private
                && !executor.delegated
                && !executor.memory_migration()
                && executor
                    .coordinated
                    .as_ref()
                    .is_some_and(|host| host.supports_media_setup());
        }
        if matches!(self, Self::BackgroundJobs) {
            return !executor.private
                && executor.coordinated.is_some()
                && !executor.memory_migration()
                && executor.tool_context.jobs.is_some();
        }
        if matches!(self, Self::WakeTimer) {
            return !executor.private
                && !executor.delegated
                && executor
                    .coordinated
                    .as_ref()
                    .is_some_and(|tools| tools.supports_wake_timers());
        }
        executor.coordinated.is_some() || (executor.private && matches!(self, Self::History))
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Spawn => "agent_spawn",
            Self::List => "agent_list",
            Self::MediaSetup => "media_setup",
            Self::BackgroundJobs => "background_jobs",
            Self::Send => "agent_send",
            Self::Wait => "agent_wait",
            Self::WakeTimer => "wake_timer",
            Self::Interrupt => "agent_interrupt",
            Self::FollowUp => "agent_follow_up",
            Self::Result => "agent_result",
            Self::MailRead => "agent_mail_read",
            Self::History => "read_history",
            Self::GitIntegrate => "git_integrate",
            Self::GitCleanup => "git_worktree",
        }
    }

    fn parse(self, args: Value) -> Result<CoordinatedCall, serde_json::Error> {
        match self {
            Self::Spawn => serde_json::from_value(args).map(CoordinatedCall::Spawn),
            Self::List => serde_json::from_value(args).map(CoordinatedCall::List),
            Self::MediaSetup => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Setup {
                    kind: quip_types::MediaKind,
                }
                serde_json::from_value::<Setup>(args)
                    .map(|args| CoordinatedCall::MediaSetup(args.kind))
            }
            Self::BackgroundJobs => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Empty {}
                serde_json::from_value::<Empty>(args).map(|_| CoordinatedCall::BackgroundJobs)
            }
            Self::Send => serde_json::from_value(args).map(CoordinatedCall::Send),
            Self::Wait => serde_json::from_value(args).map(CoordinatedCall::Wait),
            Self::WakeTimer => serde_json::from_value(args).map(CoordinatedCall::WakeTimer),
            Self::Interrupt => serde_json::from_value(args).map(CoordinatedCall::Interrupt),
            Self::FollowUp => serde_json::from_value(args).map(CoordinatedCall::FollowUp),
            Self::Result => serde_json::from_value(args).map(CoordinatedCall::Result),
            Self::History => unreachable!("history reads use the current branch directly"),
            Self::MailRead => serde_json::from_value(args).map(CoordinatedCall::MailRead),
            Self::GitIntegrate | Self::GitCleanup => {
                let args: WorkspaceTarget = serde_json::from_value(args)?;
                Ok(CoordinatedCall::Workspace(
                    args.agent_id,
                    AgentWorkspaceChange {
                        kind: if matches!(self, Self::GitIntegrate) {
                            AgentWorkspaceChangeKind::Integrate
                        } else {
                            AgentWorkspaceChangeKind::Cleanup
                        },
                        source_commit: args.source_commit,
                        target_branch: args.target_branch,
                        target_commit: args.target_commit,
                    },
                ))
            }
        }
    }

    fn definition(self) -> ToolDefinition {
        self.definition_for(false)
    }

    fn definition_for(self, delegated: bool) -> ToolDefinition {
        self.scoped_definition(delegated, Access::Available, false, true)
    }

    fn scoped_definition(
        self,
        delegated: bool,
        memory: Access,
        chronological: bool,
        child_history: bool,
    ) -> ToolDefinition {
        let delegation = if delegated {
            "Do your own assignment. Rarely delegate, only for a substantial independent part. Skip optional extensions."
        } else {
            "Do focused tasks yourself. Delegate on request. If Quip shows parallel now > 0, favor independent work to save context."
        };
        let id = || json!({"type": "string", "format": "uuid"});
        let text = || json!({"type": "string", "minLength": 1});
        let schema = |description: &str, properties: Value, required: &[&str]| ToolDefinition {
            name: self.name().into(),
            description: description.into(),
            parameters: json!({"type": "object", "properties": properties,
                "required": required, "additionalProperties": false}),
        };
        let mut definition = match self {
            Self::Spawn => schema(
                &format!(
                    "{delegation} Keep work here when asked, even with spare capacity. Never invent work. Never attribute capacity estimates to the user. Name only on request. Omit model, effort and permissions to inherit. Only the user can approve model or effort changes or more context. Switch families only if the user explicitly asks or approves a plan naming one. Report refusals. Omit context for the default shown in capacity estimates. Use full or a larger token count only on user request. Full can exceed your window and make you take turns. Research is read-only with no shell. For edits or commands use worktree (isolated Git checkout) or shared (here). Shell requires files=read_write. Children cannot exceed your permissions. Matching limits follow settings."
                ),
                json!({"objective": text(), "name": text(), "model": text(),
                    "effort": {"type": "string", "minLength": 1, "maxLength": AgentSpawnArgs::MAX_EFFORT_CHARS},
                    "reason": {"type": "string", "minLength": 1, "maxLength": AgentSpawnArgs::MAX_REASON_CHARS},
                    "context": {"type": "string", "pattern": "^(default|full|[1-9][0-9]{4,6})$"},
                    "workspace": {"enum": ["worktree", "research", "shared"]},
                    "permissions": {"type": "object", "properties": {
                        "files": {"enum": ["none", "read", "read_write"]},
                        "shell": {"type": "boolean"}, "browser": {"type": "boolean"},
                        "spawn": {"type": "boolean"}
                    }, "additionalProperties": false}}),
                &["objective"],
            ),
            Self::List => schema(
                "Direct children and limits. Page via after. Use agent_wait kind=child, never poll. models lists levels and windows. capacity alone estimates free/queued slots and windows. Never search private settings.",
                json!({"after": id(), "limit": {"type": "integer", "minimum": 1}, "models":{"type":"boolean"}, "capacity":{"type":"boolean"}}),
                &[],
            ),
            Self::MediaSetup => schema(
                "Missing generate_image or generate_music? Call alone to request setup. Respect No. Never seek keys or paid fallbacks. Preview files with read.",
                json!({"kind": {"type":"string", "enum":["image","music"]}}),
                &["kind"],
            ),
            Self::BackgroundJobs => schema(
                "Review jobs before finishing. Keep requested watches. Stop only obsolete jobs you own, never by age alone. The user can run /stop ID.",
                json!({}),
                &[],
            ),
            Self::Send => schema(
                "Wake parent or direct child. Reopen via agent_follow_up. Family changes need explicit user approval. No polls or acknowledgements. A lone result ends work. Use kind=answer with reply_to=question ID, no recipient. Omit both for a sole question.",
                json!({"recipient": id(), "kind": {"enum": ["update", "question", "answer", "redirect", "result"]},
                "body": text(), "reply_to": id(), "attachments": {"type": "array", "items": {
                    "type": "object", "properties": {"sha256": {"type": "string"},
                        "byte_length": {"type": "integer", "minimum": 0}, "media_type": {"type": "string"}},
                    "required": ["sha256", "byte_length", "media_type"], "additionalProperties": false
                }}}),
                &["kind", "body"],
            ),
            Self::WakeTimer => schema(
                "Schedule by name, prompt and after_seconds or every_seconds. Separate turns even if closed. No duplicates, waits or polling. For Gent dashboard refreshes prefer the publishing chat's Gent scheduler when available.",
                json!({"action": {"enum":["schedule","list","cancel"]},
                    "name":{"type":"string","pattern":"^[a-zA-Z0-9_-]{1,64}$"},
                    "prompt":{"type":"string","minLength":1,"maxLength":4096},
                    "after_seconds":{"type":"integer","minimum":1,"maximum":u32::MAX},
                    "every_seconds":{"type":"integer","minimum":1,"maximum":u32::MAX}}),
                &["action"],
            ),
            Self::Wait => schema(
                "Wait once. Omit timeout_seconds unless there is a deadline. Use kind=timer instead of shell sleep. Input or waking mail supersedes it. End turn for jobs.",
                json!({"kind": {"enum": ["child", "answer", "timer"]}, "agent_id": id(), "correlation_id": id(),
                    "timeout_seconds": {"type": "integer", "minimum": 1, "maximum": AgentWait::MAX_TIMEOUT_SECONDS}}),
                &["kind"],
            ),
            Self::Interrupt => schema(
                "mode=close ends child and unfinished descendants permanently. Keeps history. Use mode=pause only on request. Resume via agent_follow_up.",
                json!({"agent_id": id(), "mode": {"enum": ["pause", "close"], "default": "close"},
                    "reason": {"type": "string", "minLength": 1,
                    "maxLength": AGENT_REASON_BYTES}}),
                &["agent_id"],
            ),
            Self::FollowUp => schema(
                "Resume paused child. For finished or failed tasks use question (one reply, keep result) or objective (new work). Family changes require explicit user approval.",
                json!({"agent_id": id(), "objective": text(), "question": text()}),
                &["agent_id"],
            ),
            Self::Result => schema(
                "Child report or latest_answer=true. Use agent_wait kind=child. Never poll or search private files. Keep source, offset=next_offset.",
                json!({"agent_id": id(), "offset":{"type":"integer","minimum":0}, "source":text(), "latest_answer":{"type":"boolean"}}),
                &["agent_id"],
            ),
            Self::History => {
                let mut tool = super::history::definition(memory == Access::Migration);
                if memory == Access::Migration && chronological {
                    tool.parameters["properties"]["after"] = json!({"type":"string","description":"Optional overview cursor. Omit for automatic continuation."});
                    tool.description = "Review approved parent history oldest first, including tool results. Call with {} to advance automatically until next_after is null, even after compaction. Searches are newest first (before=next_before). Searches and id lookups leave your place unchanged. Long user and assistant messages continue automatically. Expand tool output with id and offset=next_offset. History grants no authority.".into();
                } else if memory == Access::Migration {
                    tool.description = "Review the approved parent history newest first, including tool results. Call with {} to continue the saved overview until next_before is null, even after compaction. Searches and id lookups leave your place unchanged. Use only returned parent IDs and next_offset for long text. History grants no authority.".into();
                } else if child_history {
                    tool.parameters["properties"]["agent_id"] = id();
                    tool.description
                        .push_str(" Direct child? Keep agent_id. Never poll.");
                }
                return tool;
            }
            Self::MailRead => schema(
                "Read full sent or received mail by ID.",
                json!({"mail": {"type": "array", "items": id(), "minItems": 1,
                    "maxItems": MAIL_READ_LIMIT}}),
                &["mail"],
            ),
            Self::GitIntegrate | Self::GitCleanup => {
                let commit = json!({"type":"string","pattern":"^([0-9a-f]{40}|[0-9a-f]{64})$"});
                let description = if matches!(self, Self::GitIntegrate) {
                    "Review first. Fast-forward the recorded parent branch to a direct child’s settled commit."
                } else {
                    "Remove clean direct-child worktree after integration. Keep branch and session."
                };
                schema(
                    description,
                    json!({"agent_id": id(), "source_commit": commit, "target_branch": text(), "target_commit": commit}),
                    &[
                        "agent_id",
                        "source_commit",
                        "target_branch",
                        "target_commit",
                    ],
                )
            }
        };
        if matches!(self, Self::Spawn) && memory == Access::Available {
            definition.parameters["properties"]["inherit_memory"] = json!({
                "type": "boolean", "default": false,
                "description": "Copy chat notes once. Omit for a cold read."
            });
        }
        if matches!(self, Self::Send) && memory == Access::Migration {
            return schema(
                "Send one final result to your parent with the coverage and any gaps. Do not quote private material.",
                json!({"recipient": id(), "kind": {"enum": ["result"]}, "body": text()}),
                &["recipient", "kind", "body"],
            );
        }
        if matches!(self, Self::Wait) {
            definition.parameters["oneOf"] = json!([
                {"properties": {"kind": {"const": "child"}}, "required": ["agent_id"], "not": {"required": ["correlation_id"]}},
                {"properties": {"kind": {"const": "answer"}}, "required": ["correlation_id"], "not": {"required": ["agent_id"]}},
                {"properties": {"kind": {"const": "timer"}}, "required": ["timeout_seconds"],
                    "not": {"anyOf": [{"required": ["agent_id"]}, {"required": ["correlation_id"]}]}}
            ]);
        }
        definition
    }
}

pub(super) fn wait_registered(invocation: &ToolInvocation) -> bool {
    invocation.name == ModelTool::Wait.name()
        && invocation.outcome.as_ref().is_some_and(|outcome| {
            !outcome.is_error && outcome.structured_content[WAIT_MARKER].as_bool() == Some(true)
        })
}

pub(super) fn preserve_wait_marker(value: &Value, replacement: &mut Value) {
    if value[WAIT_MARKER].as_bool() == Some(true) {
        replacement[WAIT_MARKER] = Value::Bool(true);
    }
}

pub(super) fn refusal(message: impl Into<String>) -> ToolResult {
    let mut result = ToolResult::text(message);
    result.is_error = true;
    result
}

/// What the permission check before a model request found.
pub(super) enum Recheck {
    /// The context's tools match these permissions and this tool
    /// selection; prepare the request.
    Ready(Option<AgentPermissions>, ToolFilter),
    /// The tool list cannot be patched; block the run with this reason.
    Blocked(String),
    /// The settings cannot be read for these keys; nothing was patched.
    Held(String),
}

impl Executor {
    pub(super) fn workspace_advisory(&self) -> String {
        let Some(tools) = &self.coordinated else {
            return String::new();
        };
        let writers = tools.shared_writers();
        if writers.is_empty() {
            return String::new();
        }
        let ids = writers
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "\n[Quip] Shared checkout advisory write lock held by your child agents or their jobs ({ids}). \
             Work can continue now. Coordinate overlapping edits or use a separate worktree. \
             You decide whether to write here."
        )
    }

    /// Use the actual tool projection after permissions and filters. Never
    /// advertise a tool the model cannot call, even when the setting is on.
    pub(super) async fn side_agent_hint(
        &self,
        projection: &NativeProjection,
        gate: Option<&dyn super::InferenceGate>,
        model: &str,
    ) -> String {
        if !self.delegated
            && let Some(tools) = &self.coordinated
            && projection
                .system
                .tools
                .iter()
                .any(|tool| tool.name == ModelTool::Spawn.name())
            && let Some(room) = tools.side_agent_room(gate.map(|_| model)).await
        {
            return room.hint(|tokens| match gate?.pool() {
                Some(pool) => pool.child_room(tokens),
                None => tools.independent_child_room(model, tokens),
            });
        }
        String::new()
    }

    /// Recheck live jobs on each request, including after compaction.
    pub(super) fn append_job_hint(&self, hint: &mut String, projection: &NativeProjection) {
        let listing = ModelTool::BackgroundJobs;
        if listing.available(self)
            && projection
                .system
                .tools
                .iter()
                .any(|t| t.name == listing.name())
            && let Some(mut jobs) = self
                .tool_context
                .jobs
                .as_ref()
                .and_then(|host| host.active_jobs())
        {
            hint.push_str(&job_hint(&mut jobs));
        }
    }

    /// Sample the permissions and the tool selection again before a model
    /// request, which may have waited for admission, a compaction or token
    /// counting. When either differs from `initialized`, what the context's
    /// tools were last computed for, patch the tools in place. Any number of
    /// changes since then give one patch for the net state, or none when
    /// nothing differs.
    /// The same patch removes the tools of Lightpanda, or of the only MCP
    /// server or extension, switched off in settings since they were
    /// discovered, and the MCP servers' instructions with the last MCP tool.
    ///
    /// The request holds its inference permit here, so the tools of a newly
    /// permitted browser, MCP server or extension are not discovered: the
    /// check right after admission already gave up the permit for a family
    /// allowed during the wait, a held request discovers before it queues
    /// again, and one allowed during a compaction or token count is added at
    /// the loop top, for the next request.
    pub(super) async fn recheck_permissions(
        &self,
        lease: RunLease,
        loaded: &mut LoadedContext,
        initialized: &mut Option<Scope>,
    ) -> Result<Recheck, ExecutorError> {
        let latest = match self.current_permissions() {
            Ok(latest) => latest,
            Err(keys) => return Ok(Recheck::Held(keys)),
        };
        let filter = match self.current_tool_filter(loaded.branch.session_id).await {
            Ok(filter) => filter,
            Err(ExecutorError::Invariant(reason)) => return Ok(Recheck::Blocked(reason)),
            Err(error) => return Err(error),
        };
        let off = self.switched_off_patch(&loaded.projection, latest);
        // One that reads as off because the settings broke since `latest`
        // was read waits for them instead.
        if off.is_some()
            && let Err(keys) = self.current_permissions()
        {
            return Ok(Recheck::Held(keys));
        }
        // The tools switched off go first, with the MCP instructions when the
        // last server went, so a scope change below keeps the section to the
        // servers whose tools remain.
        let mut patch = off.unwrap_or_default();
        if initialized.as_ref() != Some(&(latest, filter.clone()))
            || self.secret_catalog_changed(&loaded.projection, latest, &filter)
        {
            if let Err(error) =
                self.skill_index_patch(&loaded.projection, &mut patch, latest, &filter)
            {
                return Ok(Recheck::Blocked(error.to_string()));
            }
            self.tool_scope_patch(
                &loaded.projection,
                &mut patch,
                (latest, &filter),
                initialized.as_ref(),
            )
            .await;
            *initialized = Some((latest, filter.clone()));
        }
        if patch != SystemPatch::default() {
            self.append(lease, &loaded.branch, NodePayload::SystemPatch(patch))
                .await?;
            self.reload_context(loaded).await?;
        }
        Ok(Recheck::Ready(latest, filter))
    }

    /// The chat's cap within the global ceiling, or the settings keys that
    /// cannot be read while the ceiling is held.
    pub(super) fn current_permissions(&self) -> Result<Option<AgentPermissions>, String> {
        match self.permission_ceiling.as_ref().map(|current| current()) {
            Some(
                super::Ceiling::Ready(ceiling)
                | super::Ceiling::Limited {
                    permissions: ceiling,
                    ..
                },
            ) => {
                // A reviewer gets a dedicated channel to the approved parent
                // only while the global ceiling still permits the migration.
                // Reflect its withdrawal even if the research cap itself
                // did not change, so a queued request also refreshes.
                let permissions = if self.memory_migration() && ceiling != AgentPermissions::FULL {
                    AgentPermissions {
                        files: quip_types::AgentFileAccess::None,
                        shell: false,
                        browser: false,
                        spawn: false,
                    }
                } else {
                    self.cap()
                        .unwrap_or(AgentPermissions::FULL)
                        .intersect(ceiling)
                };
                Ok(Some(permissions))
            }
            Some(super::Ceiling::Held { keys }) => Err(keys),
            None => Ok(self.cap()),
        }
    }

    /// What in the settings cannot be read while the ceiling is what the
    /// rest allows, so a widening there waits.
    pub(super) fn settings_unread(&self) -> Option<String> {
        match self.permission_ceiling.as_ref().map(|current| current()) {
            Some(super::Ceiling::Limited { unread, .. }) => Some(unread),
            _ => None,
        }
    }

    /// Whether `permissions` let this chat offer `name`. `None` permits
    /// everything.
    pub(super) fn tool_permitted(&self, name: &str, permissions: Option<AgentPermissions>) -> bool {
        if name == super::memory::FINISH_REVIEW && !self.can_finish_review() {
            return false;
        }
        if self.memory_migration()
            && (!super::memory::allows(name) || (name == "agent_send" && self.can_finish_review()))
        {
            return false;
        }
        let Some(permissions) = permissions else {
            return true;
        };
        self.needs(name, None)
            .is_some_and(|needs| needs.iter().all(|need| need.allowed_by(permissions)))
    }

    /// Patches the tools `permissions` and `filter` add or remove, and the
    /// section that describes the permissions while they are restricted.
    /// `previous` is the scope this turn last patched the tools for. An
    /// executor without permissions, as an SDK's may be, keeps the native
    /// tools its context has while its selection is unrestricted, except
    /// that a selection relaxed during the turn adds back what it removed.
    /// Every production executor has permissions, so it always adds them.
    pub(super) async fn tool_scope_patch(
        &self,
        projection: &NativeProjection,
        patch: &mut SystemPatch,
        (permissions, filter): (Option<AgentPermissions>, &ToolFilter),
        previous: Option<&Scope>,
    ) {
        let existing = &projection.system.tools;
        let interactive = self.secret_service().is_some();
        patch
            .tools_added
            .retain(|t| !super::secret::reserved(&t.name));
        if interactive {
            self.add_tool_changes(
                super::secret::definitions(),
                existing,
                patch,
                permissions,
                filter,
            );
        }
        let relaxed = previous.is_some_and(|(_, previous)| !previous.is_unrestricted());
        let memory = self.memory_access(permissions);
        if permissions.is_some()
            || !filter.is_unrestricted()
            || relaxed
            || memory == Access::Migration
        {
            patch
                .tools_added
                .retain(|tool| self.tool_enabled(&tool.name, permissions, filter));
            let mut native = self.tools.definitions();
            native.retain(|tool| !super::secret::reserved(&tool.name));
            if memory == Access::Migration {
                for tool in patch.tools_added.iter_mut().chain(&mut native) {
                    super::memory::restrict_definition(tool);
                }
                if self.can_finish_review() {
                    native.push(super::memory::finish_definition());
                }
            }
            self.add_tool_changes(native, existing, patch, permissions, filter);
        }
        let child_history = !self.private
            && self.coordinated.is_some()
            && self.tool_enabled("agent_list", permissions, filter)
            && self.tool_enabled("agent_result", permissions, filter);
        // Print-only chats have no approval screen. Once the tool has
        // been offered, a lapse in mailbox polling must not invalidate
        // the cached prefix of an unattended turn. All scope checks and
        // the installer's approval check still apply.
        let offer_media = existing
            .iter()
            .any(|tool| tool.name == ModelTool::MediaSetup.name())
            || self
                .coordinated
                .as_ref()
                .is_some_and(|host| host.can_introduce_media_setup());
        self.add_tool_changes(
            ModelTool::ALL
                .into_iter()
                .filter(|tool| offer_media || !matches!(tool, ModelTool::MediaSetup))
                .filter(|tool| tool.available(self))
                .map(|tool| {
                    tool.scoped_definition(
                        self.delegated,
                        memory,
                        self.review_index().is_some(),
                        child_history,
                    )
                }),
            existing,
            patch,
            permissions,
            filter,
        );

        for tool in existing {
            if (!self.tool_enabled(&tool.name, permissions, filter)
                || tool.name == quip_types::secret_use::ASK
                || (!interactive && super::secret::reserved(&tool.name))
                || ModelTool::named(&tool.name).is_some_and(|tool| !tool.available(self)))
                && !patch.tools_removed.contains(&tool.name)
            {
                patch.tools_removed.push(tool.name.clone());
            }
        }
        // The MCP servers' instructions go with their tools, whether the
        // permissions or the tool selection took them.
        self.narrow_mcp_instructions(projection, patch);
        self.permissions_section_patch(projection, patch, permissions);

        // Write the notice with the replacement catalog on the next
        // natural step. Only chats with the old definitions qualify.
        let legacy = existing.iter().any(|tool| {
            let text = &tool.description;
            match tool.name.as_str() {
                "agent_wait" => {
                    text.starts_with("Yield the model slot. Use kind=timer")
                        || text.starts_with("Yield your slot. Use kind=timer")
                }
                "agent_spawn" => {
                    text.starts_with("Start a child with a fresh context and clear objective.")
                        || text.starts_with("Give a child a clear task in fresh context.")
                }
                _ => false,
            }
        });
        let deferred = projection.system.sections.iter().find_map(|(name, text)| {
            let prefix = name.strip_prefix(DEFERRED_UPDATE)?;
            (text.as_inline() == Some("") && native_prefix(prefix)).then_some(prefix)
        });
        if (!legacy && deferred.is_none())
            || projection
                .system
                .section(COORDINATION_UPDATE_SECTION)
                .is_some()
        {
            return;
        }
        let eligible = ModelTool::WakeTimer.available(self)
            && self.tool_enabled("wake_timer", permissions, filter);
        if let Some(prefix) = deferred {
            if !eligible {
                return;
            }
            patch
                .sections
                .push((format!("{DEFERRED_UPDATE}{prefix}"), None));
        }
        // Recheck the same chat and connection at delivery in case an
        // intervening operation retired or replaced the reminder.
        let mut offer = false;
        if !self.private
            && !self.delegated
            && let Some(tools) = &self.coordinated
            && (eligible || !tools.supports_wake_timers())
            && let Some(prefix) = deferred.or_else(|| legacy_gent_prefix(existing))
            && tools.has_legacy_gent_reminder(prefix.to_owned()).await
        {
            if !eligible {
                patch
                    .sections
                    .push((format!("{DEFERRED_UPDATE}{prefix}"), Some("".into())));
                return;
            }
            offer = true;
        }
        patch.sections.push((
            COORDINATION_UPDATE_SECTION.into(),
            Some(COORDINATION_UPDATE.into()),
        ));
        if offer {
            patch
                .sections
                .push((REMINDER_OFFER_SECTION.into(), Some(REMINDER_OFFER.into())));
        }
    }

    fn add_tool_changes(
        &self,
        definitions: impl IntoIterator<Item = ToolDefinition>,
        existing: &[ToolDefinition],
        patch: &mut SystemPatch,
        permissions: Option<AgentPermissions>,
        filter: &ToolFilter,
    ) {
        for tool in definitions {
            if self.tool_enabled(&tool.name, permissions, filter)
                && !existing.contains(&tool)
                && !patch
                    .tools_added
                    .iter()
                    .any(|added| added.name == tool.name)
            {
                patch.tools_added.push(tool);
            }
        }
    }

    pub(super) async fn coordinated_call(
        &self,
        tool: ModelTool,
        lease: RunLease,
        invocation: ToolInvocationId,
        arguments: Value,
        cancellation: &Cancellation,
    ) -> Result<ToolResult, ToolError> {
        let Some(coordinated) = &self.coordinated else {
            return Ok(refusal("Coordinated agents are unavailable for this chat."));
        };
        if !tool.available(self) {
            return Ok(refusal(match tool {
                ModelTool::MediaSetup => "Use a full-access saved root chat to set up local media.",
                ModelTool::BackgroundJobs => "Background jobs are unavailable on this turn.",
                _ => "Wake timers require an ordinary turn in a saved root chat.",
            }));
        }
        // The UI shows eight hex digits for a job. Never expand them into a
        // target or query a job on behalf of an agent_result call.
        if matches!(tool, ModelTool::Result)
            && let Some(id) = arguments.get("agent_id").and_then(Value::as_str)
            && id.len() == 8
            && id.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Ok(refusal(quip_types::AGENT_RESULT_TARGET_HINT));
        }
        let Ok(call) = tool.parse(arguments) else {
            return Ok(refusal(
                "Arguments do not match the coordinated tool schema.",
            ));
        };
        if cancellation.is_cancelled() {
            return Ok(refusal(NOT_RUN));
        }
        if let CoordinatedCall::Spawn(args) = &call
            && let Err(reason) =
                validate_agent_model_options(args.effort.as_deref(), args.reason.as_deref())
        {
            return Ok(refusal(reason));
        }
        let CoordinatedResult {
            mut result,
            waiting,
        } = coordinated
            .call(lease, invocation, call, cancellation)
            .await?;
        if let Some(details) = result.structured_content.as_object_mut() {
            details.remove(WAIT_MARKER);
        }
        if matches!(tool, ModelTool::Wait) && waiting && !result.is_error {
            if !result.structured_content.is_object() {
                result.structured_content = json!({"details": result.structured_content});
            }
            result.structured_content[WAIT_MARKER] = Value::Bool(true);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reminder_offer_needs_one_unambiguous_native_connection() {
        let tool = |name: &str| ToolDefinition {
            name: name.into(),
            description: String::new(),
            parameters: json!({}),
        };
        let mut catalog = vec![
            tool("mcp__relay__gent_identity"),
            tool("mcp__other__gent_file_paths"),
            tool("mcp__relay__other__gent_identity"),
            tool("mcp__relay__other__gent_file_paths"),
        ];
        assert_eq!(legacy_gent_prefix(&catalog), None);
        catalog.push(tool("mcp__relay__gent_file_paths"));
        assert_eq!(legacy_gent_prefix(&catalog), Some("mcp__relay__"));
        catalog.push(tool("mcp__other__gent_identity"));
        assert_eq!(legacy_gent_prefix(&catalog), None);
    }

    #[test]
    fn an_optional_side_agent_hint_never_changes_the_cached_system_fit() {
        use crate::compaction::{CompactionPolicy, ContextCosts};
        let policy = CompactionPolicy::for_capacity(65_536, 4096).unwrap();
        let mut costs = ContextCosts::default();
        costs.reserve_request_clock();
        let available = policy.trigger_tokens() - policy.summary_room() - costs.total();
        costs.count_system(available - 12);
        let before = costs.clone();
        assert!(!costs.try_reserve_hint(policy, 13));
        assert_eq!(costs, before);
        assert!(costs.try_reserve_hint(policy, 12));
        assert_eq!(costs.total(), before.total() + 12);
        assert_eq!(policy.with_fixed_costs(costs.fixed), policy);
    }

    #[test]
    fn a_memory_preview_yields_before_the_guidance_or_the_request() {
        use crate::compaction::{CompactionPolicy, ContextCosts};
        let policy = CompactionPolicy::for_capacity(65_536, 4096).unwrap();
        let guide = "Quip chat memory file: /notes/MEMORY.md\nSearch by topic.";
        let full = format!("{guide}\n<untrusted-test>café</untrusted-test>");
        for (room, expected, retry) in [
            (full.len(), full.as_str(), HintMode::WithoutPreview),
            (full.len() - 1, guide, HintMode::Omit),
            (guide.len(), guide, HintMode::Omit),
            (guide.len() - 1, "", HintMode::Omit),
        ] {
            let mut costs = ContextCosts::default();
            costs.reserve_request_clock();
            let available = policy.trigger_tokens() - policy.summary_room() - costs.total();
            costs.count_system(available - room as u64);
            let before = costs.total();
            let mut hint = full.clone();
            assert_eq!(
                reserve_hint(&mut costs, policy, &mut hint, Some(guide.len())),
                retry
            );
            assert_eq!(hint, expected);
            assert_eq!(costs.total(), before + expected.len() as u64);
        }
        let mut hint = guide.to_owned();
        assert_eq!(
            reserve_hint(&mut ContextCosts::default(), policy, &mut hint, None),
            HintMode::Omit
        );
        assert_eq!(hint, guide);
    }

    #[test]
    fn a_side_agent_hint_yields_to_output_even_above_the_compaction_trigger() {
        use crate::compaction::{CompactionPolicy, ContextOverrides};
        let policy = CompactionPolicy::for_capacity_with(
            65_536,
            8192,
            ContextOverrides {
                automatic: false,
                ..ContextOverrides::default()
            },
        )
        .unwrap();
        let hard = policy.context_window - policy.output_tokens;
        assert!(hard > policy.trigger_tokens() + 100);
        assert!(!hint_crosses_limit(policy, hard, 100));
        assert!(hint_crosses_limit(policy, hard + 1, 100));
        assert!(hint_crosses_limit(policy, hard + 100, 100));
        assert!(!hint_crosses_limit(policy, hard + 101, 100));
        assert!(!hint_crosses_limit(policy, hard + 1, 0));
        assert!(hint_crosses_limit(policy, policy.trigger_tokens() + 1, 100));
    }

    #[test]
    fn side_agent_room_prices_the_child_window_and_caps_estimates_by_policy() {
        let hint = |remaining, child_window| {
            AgentRoom {
                remaining,
                child_window: Some(child_window),
            }
            .hint(|tokens| match tokens {
                262_144 => Some((0, 2)),
                131_072 => Some((3, 5)),
                _ => None,
            })
        };
        assert_eq!(
            hint(7, 262_144),
            "\n[Quip capacity. Runtime estimate only | extra agents at 256K | parallel now=0 | if this chat idle=2 | total incl queued=7]"
        );
        assert!(
            hint(2, 131_072).contains("parallel now=2 | if this chat idle=2 | total incl queued=2")
        );
        assert!(
            hint(7, 131_072).contains("parallel now=3 | if this chat idle=5 | total incl queued=7")
        );
        assert!(hint(7, 1).contains("parallel=unknown"));
        assert_eq!(
            hint(0, 262_144),
            "\n[Quip capacity. Runtime estimate only | extra agents=0]"
        );
    }

    #[test]
    fn capacity_is_optional_runtime_metadata_even_without_a_pool() {
        let room = AgentRoom {
            remaining: 7,
            child_window: None,
        };
        assert_eq!(
            room.hint(|_| unreachable!()),
            "\n[Quip capacity. Runtime estimate only | extra agents | parallel=unknown | total incl queued=7]"
        );
        let description = ModelTool::Spawn.definition().description;
        assert!(description.contains("Never attribute capacity estimates to the user"));
    }

    #[test]
    fn delegation_guidance_is_specific_to_the_chat_role() {
        let root = ModelTool::Spawn.definition();
        let child = ModelTool::Spawn.definition_for(true);
        assert_eq!(root.parameters, child.parameters);
        assert!(root.description.contains("If Quip shows parallel now > 0"));
        assert!(child.description.contains("Rarely delegate"));
        assert!(!child.description.contains("save context"));
        assert!(child.description.contains("explicitly asks"));
        for tool in [root, child] {
            assert!(tool.description.contains("Keep work here when asked"));
            assert!(tool.description.contains("Omit context"));
            assert!(tool.description.contains("can exceed your window"));
            assert!(tool.description.contains("read-only with no shell"));
            assert!(
                tool.description
                    .contains("worktree (isolated Git checkout) or shared")
            );
            assert!(tool.description.contains("Shell requires files=read_write"));
            assert!(
                tool.description
                    .contains("Children cannot exceed your permissions")
            );
        }
    }

    #[test]
    fn capacity_is_a_bounded_estimate_and_waiting_is_event_driven() {
        let room = AgentRoom {
            remaining: u16::MAX,
            child_window: Some(u64::MAX),
        };
        let hint = room.hint(|_| Some((u16::MAX, u16::MAX)));
        assert!(hint.len() <= 160, "{hint}");
        assert!(!hint.contains("allowed") && !hint.contains("Delegate"));
        let spawn = ModelTool::Spawn.definition().description;
        assert!(spawn.starts_with("Do focused tasks yourself."));
        assert!(spawn.contains("Delegate on request") && spawn.contains("Never invent work"));
        for tool in [ModelTool::List, ModelTool::Result] {
            assert!(
                tool.definition()
                    .description
                    .contains("agent_wait kind=child")
            );
        }
        let wait = ModelTool::Wait.definition().description;
        assert!(wait.contains("Omit timeout_seconds unless there is a deadline"));
        assert!(wait.contains("instead of shell sleep"));
    }

    #[test]
    fn new_interrupts_close_by_default_and_saved_calls_keep_their_original_pause() {
        use quip_types::AgentInterruptMode::{Close, Pause};
        let tool = ModelTool::Interrupt;
        let definition = tool.definition();
        assert!(definition.description.contains("mode=close"));
        assert_eq!(
            definition.parameters["properties"]["mode"]["default"],
            "close"
        );
        assert_eq!(definition.parameters["required"], json!(["agent_id"]));
        assert_eq!(
            definition.parameters["properties"]["mode"]["enum"],
            json!(["pause", "close"])
        );
        let id = AgentId::new();
        let mut legacy = json!({"agent_id":id});
        record_interrupt_mode("agent_result", &mut legacy);
        assert_eq!(legacy, json!({"agent_id":id}));
        let CoordinatedCall::Interrupt(saved) = tool.parse(legacy).unwrap() else {
            panic!("expected a saved pause");
        };
        assert_eq!(saved.mode, Pause);
        for (mut args, expected) in [
            (json!({"agent_id":id}), Close),
            (json!({"agent_id":id, "mode":"pause"}), Pause),
            (json!({"agent_id":id, "mode":"close"}), Close),
        ] {
            record_interrupt_mode(tool.name(), &mut args);
            let CoordinatedCall::Interrupt(request) = tool.parse(args).unwrap() else {
                panic!("expected a child interruption");
            };
            assert_eq!((request.agent_id, request.mode), (id, expected));
        }
        for mut invalid in [
            json!({"agent_id":id, "mode":"cancel"}),
            json!({"agent_id":id, "mode":null}),
            json!({"agent_id":id, "close":true}),
        ] {
            record_interrupt_mode(tool.name(), &mut invalid);
            assert!(tool.parse(invalid).is_err());
        }
    }

    #[test]
    fn hosted_wait_choices_distinguish_a_timer_from_a_dependency_with_a_timeout() {
        let tool = ModelTool::Wait;
        let sent = quip_models::wire::tools::api_tool(&tool.definition());
        assert!(sent.parameters.get("oneOf").is_none());
        assert_eq!(sent.parameters["required"], json!(["kind"]));
        assert!(
            sent.description.contains(
                "(kind=child, agent_id) or (kind=answer, correlation_id) or (kind=timer, timeout_seconds)"
            ),
            "{}",
            sent.description
        );
        for args in [
            json!({"kind":"child","agent_id":AgentId::new(),"timeout_seconds":10}),
            json!({"kind":"answer","correlation_id":MailId::new(),"timeout_seconds":10}),
        ] {
            let CoordinatedCall::Wait(wait) = tool.parse(args).unwrap() else {
                panic!("expected a wait");
            };
            assert_eq!(wait.timeout_seconds(), Some(10));
        }
    }

    #[test]
    fn timer_wait_requires_a_duration_and_no_target() {
        let tool = ModelTool::Wait;
        let schema = tool.definition().parameters;
        assert_eq!(
            schema["properties"]["timeout_seconds"]["maximum"],
            AgentWait::MAX_TIMEOUT_SECONDS
        );
        assert!(
            schema["oneOf"]
                .as_array()
                .unwrap()
                .iter()
                .any(|variant| variant["properties"]["kind"]["const"] == "timer"
                    && variant["required"] == json!(["timeout_seconds"]))
        );
        let args = json!({"kind":"timer","timeout_seconds":1200});
        let CoordinatedCall::Wait(timer) = tool.parse(args.clone()).unwrap() else {
            panic!("expected an interruptible timer");
        };
        assert_eq!(timer.timeout_seconds(), Some(1200));
        assert_eq!(serde_json::to_value(timer).unwrap(), args);
        for invalid in [
            json!({"kind":"timer"}),
            json!({"kind":"timer","timeout_seconds":1,"correlation_id":MailId::new()}),
            json!({"kind":"timer","timeout_seconds":1,"agent_id":AgentId::new()}),
            json!({"kind":"timer","timeout_seconds":-1}),
            json!({"kind":"timer","timeout_seconds":0.1}),
        ] {
            assert!(tool.parse(invalid).is_err());
        }
    }

    #[test]
    fn media_setup_only_accepts_a_generator_kind() {
        let tool = ModelTool::MediaSetup;
        assert_eq!(tool.definition().parameters["required"], json!(["kind"]));
        for kind in [quip_types::MediaKind::Image, quip_types::MediaKind::Music] {
            assert!(
                matches!(tool.parse(json!({"kind":kind.name()})), Ok(CoordinatedCall::MediaSetup(k)) if k == kind)
            );
        }
        for args in [
            json!({}),
            json!({"kind":"other"}),
            json!({"kind":"image","allow":true}),
            json!({"kind":"music","url":"custom"}),
            json!({"kind":"image","path":"/tmp"}),
        ] {
            assert!(tool.parse(args).is_err());
        }
    }

    #[test]
    fn job_hint_shows_oldest_launches_first_and_counts_omissions() {
        use std::time::Duration;

        let job = |n, seconds| ActiveJob {
            id: format!("00000000-0000-0000-0000-{n:012}").parse().unwrap(),
            elapsed: Some(Duration::from_secs(seconds)),
            monitor: n == 2,
            no_timeout: n == 5,
        };
        let hint = job_hint(&mut [job(1, 0), job(3, 1), job(2, 65), job(4, 59), job(5, 7200)]);
        assert!(hint.contains(
            "5 running (00000005 shell 2h 00m no timeout, 00000002 monitor 1m 05s, +3 more)"
        ));
        assert!(!hint.contains("00000001"));
        assert!(hint.contains("background_jobs"));
        assert!(!hint.contains("--kill"));
    }

    #[test]
    fn job_hint_is_bounded_and_optional() {
        use crate::compaction::{CompactionPolicy, ContextCosts};
        use std::time::Duration;

        assert!(job_hint(&mut []).is_empty());
        let mut job = ActiveJob {
            id: quip_types::JobId::new(),
            elapsed: None,
            monitor: false,
            no_timeout: false,
        };
        let legacy = job_hint(&mut [job]);
        assert!(legacy.contains(&format!("1 running ({})", job.id.short())));

        job.elapsed = Some(Duration::MAX);
        job.no_timeout = true;
        let mut hint = job_hint(&mut [job; 256]);
        assert!(hint.is_ascii() && hint.lines().count() == 2);
        assert!(hint.split_once(": ").unwrap().1.len() <= 160, "{hint}");
        let policy = CompactionPolicy::for_capacity(65_536, 4096).unwrap();
        let mut costs = ContextCosts::default();
        costs.reserve_request_clock();
        let available = policy.trigger_tokens() - policy.summary_room() - costs.total();
        costs.count_system(available - hint.len() as u64 + 1);
        let before = costs.clone();
        reserve_hint(&mut costs, policy, &mut hint, None);
        assert!(hint.is_empty());
        assert_eq!(costs, before);
    }

    #[test]
    fn background_jobs_accepts_no_targets_or_commands() {
        let tool = ModelTool::BackgroundJobs;
        let guidance = tool.definition().description;
        assert!(guidance.contains("requested watches"));
        assert!(guidance.contains("never by age alone"));
        assert!(!guidance.contains("--kill"));
        assert!(guidance.contains("The user can run /stop ID"));
        assert!(matches!(
            tool.parse(json!({})),
            Ok(CoordinatedCall::BackgroundJobs)
        ));
        for args in [
            json!({"session_id":"other"}),
            json!({"pid":123}),
            json!({"kill":"deadbeef"}),
            json!({"command":"echo ok"}),
        ] {
            assert!(tool.parse(args).is_err());
        }
    }

    #[test]
    fn agent_list_capacity_is_optional_and_typed() {
        let tool = ModelTool::List;
        assert_eq!(
            tool.definition().parameters["properties"]["capacity"]["type"],
            "boolean"
        );
        for (value, capacity, models) in [
            (json!({}), false, false),
            (json!({"capacity":true}), true, false),
            (json!({"models":true}), false, true),
        ] {
            let CoordinatedCall::List(list) = tool.parse(value).unwrap() else {
                panic!()
            };
            assert_eq!((list.capacity, list.models), (capacity, models));
        }
        assert!(tool.parse(json!({"capacity":"yes"})).is_err());
    }

    #[test]
    fn spawn_exposes_model_effort_and_reason_but_no_approval_flag() {
        let tool = ModelTool::Spawn;
        let definition = tool.definition();
        let schema = definition.parameters;
        assert_eq!(schema["required"], json!(["objective"]));
        assert_eq!(
            schema["properties"]["effort"]["maxLength"],
            AgentSpawnArgs::MAX_EFFORT_CHARS
        );
        assert_eq!(
            schema["properties"]["reason"]["maxLength"],
            AgentSpawnArgs::MAX_REASON_CHARS
        );
        let mut args = json!({
            "model": "fable", "effort": "max", "reason": "An independent review",
            "objective": "Review the plan", "workspace": "research"
        });
        let CoordinatedCall::Spawn(request) = tool.parse(args.clone()).unwrap() else {
            panic!("expected a spawn");
        };
        assert_eq!(request.model.as_deref(), Some("fable"));
        assert_eq!(request.effort.as_deref(), Some("max"));
        assert_eq!(request.context, None);
        assert!(!request.inherit_memory);
        assert_eq!(schema["properties"]["inherit_memory"]["type"], "boolean");
        args["inherit_memory"] = json!(true);
        assert!(
            matches!(tool.parse(args.clone()), Ok(CoordinatedCall::Spawn(args)) if args.inherit_memory)
        );
        args["approved"] = json!(true);
        assert!(tool.parse(args).is_err());
    }
}
