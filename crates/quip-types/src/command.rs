use crate::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The daemon's `Busy` answer to `ResumeRun`, or to a `BeginTurn` whose
/// `supersede` names a later epoch than the run's executor, while that
/// executor is still finishing. Nothing was accepted, and the same command
/// is accepted once the executor has finished.
pub const EXECUTOR_FINISHING: &str =
    "previous executor is still finishing; retry the same command ID";

/// Why the daemon refuses `TakeQueuedInputs` with `InvalidRequest` when the
/// branch's queued messages, joined by blank lines, are longer than
/// `max_bytes`. Nothing was taken: the queue stays as it was.
pub const QUEUED_INPUTS_TOO_LARGE: &str = "the queued messages exceed the remaining editor space";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommandRequest {
    /// Display metadata for a node appended by this request. A replay
    /// returns the original receipt regardless of the observer’s timing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_ms: Option<u64>,
    pub id: CommandId,
    pub command: Command,
}

/// Save a blank local draft with its first prompt, goal or shell command. The
/// command ID in the inner request identifies the entire operation.
/// The daemon verifies the draft on a fresh submission. Reading a committed
/// receipt does not require the original draft to still be open.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FirstTurnRequest<T = CommandRequest> {
    pub draft: SessionId,
    pub creation: CommandId,
    /// CreateSession for a new root with a captured environment.
    pub create: Command,
    /// The acknowledged settings of the draft, including its own revision.
    pub preferences: ChatModelPreferences,
    pub trust: FirstTurnTrust,
    /// BeginTurn on the empty branch or a new goal for this root.
    pub turn: T,
}

/// Snapshot of the decision the user reviewed, not a grant of authority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirstTurnTrust {
    /// A dismissed question leaves the unreviewed resources disabled.
    /// A new question during preparation still invalidates this snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<TrustPromptReason>,
    pub root: String,
    pub manifest_digest: String,
    pub session_grant: Option<bool>,
    pub effective_trusted: bool,
    pub folder: FolderDecision,
    pub policy: DefaultProjectTrust,
}

impl From<&ProjectTrustView> for FirstTurnTrust {
    fn from(view: &ProjectTrustView) -> Self {
        Self {
            prompt: view.prompt,
            root: view.root.clone(),
            manifest_digest: view.manifest_digest.clone(),
            session_grant: view.session_grant,
            effective_trusted: view.effective_trusted,
            folder: view.folder.clone(),
            policy: view.policy,
        }
    }
}

impl CommandRequest {
    pub fn new(command: Command) -> Self {
        Self {
            id: CommandId::new(),
            step_ms: None,
            command,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum Command {
    CreateSession {
        id: SessionId,
        branch_id: BranchId,
        parent_id: Option<SessionId>,
        cwd: String,
        name: String,
        environment: Option<EnvironmentId>,
        /// The chat's tool flags, saved with it at revision 0. Absent or
        /// default flags save nothing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tools: Option<ToolFlags>,
    },
    RenameSession {
        session_id: SessionId,
        expected_revision: Revision,
        name: String,
    },
    /// Hide a root chat and its delegated descendants from listings. Dormant
    /// runs and unfinished agents are cancelled in the same transaction; the
    /// transcript stays in the journal and can be restored.
    ArchiveSession {
        session_id: SessionId,
        expected_revision: Revision,
    },
    /// Restore an archived root chat and the descendants archived with it.
    /// Cancelled runs, goals, and agents keep their terminal states.
    UnarchiveSession {
        session_id: SessionId,
        expected_revision: Revision,
    },
    /// Replace a chat's saved tool flags, which cap the tools it and its
    /// descendants may use. `expected_revision` is the revision of the
    /// chat's tool flag record, not its metadata revision. Default flags
    /// also clear a record the daemon cannot decode, whatever
    /// `expected_revision` is, since a client cannot read that record's
    /// revision.
    SetChatTools {
        session_id: SessionId,
        expected_revision: Revision,
        flags: ToolFlags,
    },
    AppendNode {
        session_id: SessionId,
        branch_id: BranchId,
        expected_revision: Revision,
        id: NodeId,
        payload: NodePayload,
        /// Required for actor writes while a run owns this session.
        lease: Option<RunLease>,
        /// Must commit atomically with the node; never consume the current high-water mark implicitly.
        consume_mail: Option<MailConsumption>,
    },
    ForkBranch {
        session_id: SessionId,
        id: BranchId,
        from: Option<NodeId>,
    },
    SelectBranch {
        session_id: SessionId,
        expected_revision: Revision,
        branch_id: BranchId,
    },
    /// Select a position without removing any previously committed history.
    NavigateTree {
        session_id: SessionId,
        expected_revision: Revision,
        expected_context_revision: Revision,
        node_id: NodeId,
        /// ID to use when no branch already ends at the destination.
        branch_id: BranchId,
    },
    SetTreeLabel {
        session_id: SessionId,
        node_id: NodeId,
        label: Option<String>,
        expected_revision: Revision,
        expected_context_revision: Revision,
    },
    /// Copy one immutable history path into an independent chat.
    ForkSession {
        source_session_id: SessionId,
        expected_revision: Revision,
        expected_context_revision: Revision,
        target: SessionForkTarget,
        id: SessionId,
        branch_id: BranchId,
        /// The copy's stored directory; the source's effective directory
        /// when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        /// A snapshot for the copy; the source's when absent. Supplying one
        /// lets an imported chat that was never bound be copied.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        environment: Option<EnvironmentId>,
    },
    /// Replace a chat's environment snapshot from the next execution epoch,
    /// optionally moving its stored directory. Accepted only through the
    /// runtime, which checks the snapshot file and directory first.
    RefreshSessionEnvironment {
        session_id: SessionId,
        expected_revision: Revision,
        environment: EnvironmentId,
        /// Permanently rebind the stored directory; clears any override.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        /// Also rebind agent descendants that still share the old snapshot
        /// and, with `cwd`, move those that share the old stored directory.
        descendants: bool,
    },
    /// Run a chat in another directory while its stored one stays its
    /// identity, as the "Continue in" choice does. Accepted only through the runtime.
    SetSessionCwdOverride {
        session_id: SessionId,
        expected_revision: Revision,
        /// `None` clears the override.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        /// Give the same override to agent descendants that share the
        /// stored directory.
        descendants: bool,
    },
    BeginRun {
        id: RunId,
        session_id: SessionId,
        branch_id: BranchId,
    },
    /// Continue a goal on a branch where it has already supplied a native
    /// user instruction. Only the goal scheduler may publish this command.
    BeginGoalContinuation {
        id: RunId,
        goal_id: GoalId,
        session_id: SessionId,
        branch_id: BranchId,
    },
    /// Append a user message and acquire its executor in one transaction.
    BeginTurn {
        id: RunId,
        session_id: SessionId,
        branch_id: BranchId,
        expected_revision: Revision,
        user_node_id: NodeId,
        message: Message,
        /// Replace this stopped turn, preserving any held goal and closing
        /// interrupted calls without repeating them. The daemon answers
        /// Busy with [`EXECUTOR_FINISHING`] while the run's executor is still
        /// finishing, and Conflict at once when the lease is no later than
        /// that executor's, as after the run was resumed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        supersede: Option<RunLease>,
        /// Consume this queued draft only if this turn is accepted and
        /// the original goal still holds the selected branch.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_queue: Option<QueuedDraftId>,
    },
    /// An idle root whose prompt was refused while a shared child writes.
    /// Only send this after the daemon advertises WorkspaceBusy. The
    /// scheduler claims the input once it can safely use this branch.
    QueueWorkspaceInput {
        session_id: SessionId,
        /// Pin the directory and environment shown when the user sent it.
        expected_metadata_revision: Revision,
        branch_id: BranchId,
        expected_revision: Revision,
        input: QueuedInput,
    },
    QueueInput {
        session_id: SessionId,
        branch_id: BranchId,
        lease: RunLease,
        input: QueuedInput,
    },
    /// Address input to this goal, even between attempts. This never
    /// starts a turn or changes the goal's state.
    QueueGoalInput {
        session_id: SessionId,
        branch_id: BranchId,
        goal_id: GoalId,
        input: QueuedInput,
    },
    /// Take every input queued on the branch, all or none: refused with
    /// [`QUEUED_INPUTS_TOO_LARGE`] when they would not fit `max_bytes`.
    TakeQueuedInputs {
        session_id: SessionId,
        branch_id: BranchId,
        max_bytes: usize,
    },
    /// Restore exactly the displayed input. If another client or the
    /// executor got there first, no other message may take its place.
    TakeQueuedInput {
        session_id: SessionId,
        branch_id: BranchId,
        id: NodeId,
        max_bytes: usize,
    },
    SetRunState {
        lease: RunLease,
        state: RunState,
        reason: Option<String>,
    },
    /// Persist user pause intent without fencing an executor doing cleanup.
    RequestRunPause { lease: RunLease },
    /// Persist a deliberate runtime stop before cancelling its executing work.
    RequestRunStopPause { lease: RunLease },
    /// Pause a coordinated run at its next boundary: its generation stops,
    /// started tools finish, and no further tool starts.
    RequestRunBoundaryPause { lease: RunLease, cause: PauseCause },
    /// Acquires a new fencing epoch for a paused/blocked/interrupted run and
    /// clears its automatic model-retry record.
    ResumeRun { run_id: RunId, expected_epoch: u64 },
    /// Executor-only automatic retry of the run's failed model request.
    RecordModelRetry {
        lease: RunLease,
        update: ModelRetryUpdate,
    },
    PrepareTool {
        lease: RunLease,
        id: ToolInvocationId,
        call_id: String,
        name: String,
        arguments: Value,
        effect: EffectKind,
    },
    StartTool {
        lease: RunLease,
        id: ToolInvocationId,
    },
    BindToolProcess {
        lease: RunLease,
        id: ToolInvocationId,
        process: ProcessIdentity,
    },
    SettleTool {
        lease: RunLease,
        id: ToolInvocationId,
        outcome: ToolOutcome,
    },
    /// The conversation result is derived from this exact durable outcome.
    SettleToolAndAppend {
        lease: RunLease,
        id: ToolInvocationId,
        outcome: ToolOutcome,
        expected_revision: Revision,
        node_id: NodeId,
    },
    /// Fence the run and retain uncertain effects for explicit recovery.
    MarkToolUncertain {
        lease: RunLease,
        id: ToolInvocationId,
        reason: String,
    },
    /// Restricted to explicit user recovery by the runtime; never exposed as an agent tool.
    ReconcileTool {
        id: ToolInvocationId,
        outcome: ToolOutcome,
    },
    /// Give a call that an answer run will not execute a result: a call that
    /// never started, or a placeholder for one whose outcome is unknown.
    SettleUnrunCall {
        lease: RunLease,
        call_id: String,
        name: String,
        arguments: Value,
        disposition: UnrunCall,
        expected_revision: Revision,
        node_id: NodeId,
    },
    /// End an answer run: restore the run it resumed, or complete it.
    EndAnswerRun { lease: RunLease },
    SendMail {
        mail: AgentMail,
        #[serde(default)]
        lease: Option<RunLease>,
    },
    MarkMailDelivered {
        session_id: SessionId,
        through: MailSequence,
    },
    /// Automatic editor restore after pausing an ordinary turn. The
    /// original lease fences a delayed take. An answer run keeps the queue
    /// for the work it borrowed. A daemon without this request must refuse
    /// it instead of performing an unconditional take.
    TakePausedInputs {
        session_id: SessionId,
        branch_id: BranchId,
        lease: RunLease,
        max_bytes: usize,
    },
}

impl Command {
    /// The command's serialized type name, without encoding its contents.
    pub fn name(&self) -> &'static str {
        match self {
            Self::CreateSession { .. } => "create_session",
            Self::RenameSession { .. } => "rename_session",
            Self::ArchiveSession { .. } => "archive_session",
            Self::UnarchiveSession { .. } => "unarchive_session",
            Self::SetChatTools { .. } => "set_chat_tools",
            Self::AppendNode { .. } => "append_node",
            Self::ForkBranch { .. } => "fork_branch",
            Self::SelectBranch { .. } => "select_branch",
            Self::NavigateTree { .. } => "navigate_tree",
            Self::SetTreeLabel { .. } => "set_tree_label",
            Self::ForkSession { .. } => "fork_session",
            Self::RefreshSessionEnvironment { .. } => "refresh_session_environment",
            Self::SetSessionCwdOverride { .. } => "set_session_cwd_override",
            Self::BeginRun { .. } => "begin_run",
            Self::BeginGoalContinuation { .. } => "begin_goal_continuation",
            Self::BeginTurn { .. } => "begin_turn",
            Self::QueueWorkspaceInput { .. } => "queue_workspace_input",
            Self::QueueInput { .. } => "queue_input",
            Self::QueueGoalInput { .. } => "queue_goal_input",
            Self::TakeQueuedInput { .. } => "take_queued_input",
            Self::TakeQueuedInputs { .. } => "take_queued_inputs",
            Self::TakePausedInputs { .. } => "take_paused_inputs",
            Self::SetRunState { .. } => "set_run_state",
            Self::RequestRunPause { .. } => "request_run_pause",
            Self::RequestRunStopPause { .. } => "request_run_stop_pause",
            Self::RequestRunBoundaryPause { .. } => "request_run_boundary_pause",
            Self::ResumeRun { .. } => "resume_run",
            Self::RecordModelRetry { .. } => "record_model_retry",
            Self::PrepareTool { .. } => "prepare_tool",
            Self::StartTool { .. } => "start_tool",
            Self::BindToolProcess { .. } => "bind_tool_process",
            Self::SettleTool { .. } => "settle_tool",
            Self::SettleToolAndAppend { .. } => "settle_tool_and_append",
            Self::MarkToolUncertain { .. } => "mark_tool_uncertain",
            Self::ReconcileTool { .. } => "reconcile_tool",
            Self::SettleUnrunCall { .. } => "settle_unrun_call",
            Self::EndAnswerRun { .. } => "end_answer_run",
            Self::SendMail { .. } => "send_mail",
            Self::MarkMailDelivered { .. } => "mark_mail_delivered",
        }
    }
}

/// What an answer run records for a call it will not execute.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnrunCall {
    /// The call never started; it is settled as not run.
    Skipped,
    /// The call started and its outcome is unknown; it keeps that state and
    /// gains a placeholder result.
    UnknownPlaceholder,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum SessionForkTarget {
    BeforeUser(NodeId),
    ActiveLeaf,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommandOutcome {
    pub command_id: CommandId,
    /// An empty event range has `first_event == last_event + 1`.
    pub first_event: EventSequence,
    pub last_event: EventSequence,
    pub result: CommandResult,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum CommandResult {
    Compaction(CompactionStatus),
    Session(Session),
    Branch(Branch),
    Node {
        node: ConversationNode,
        branch: Branch,
    },
    Run(Run),
    QueuedInput(NodeId),
    TakenInputs(Vec<QueuedInput>),
    Tool(ToolInvocation),
    Mail(MailItem),
    Mailbox(MailboxCursor),
    /// A refresh or directory override. `descendants` lists the agent chats
    /// that changed with it; `live_run` says whether a running or waiting
    /// turn keeps the previous binding until it ends.
    EnvironmentBound {
        session: Session,
        descendants: Vec<SessionId>,
        live_run: bool,
    },
    /// The chat's tool flag record after `SetChatTools`.
    ChatTools(ToolFlagRecord),
}
