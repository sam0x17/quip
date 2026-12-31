//! The UI owns this client worker; accepted inference remains in the daemon.

mod agents;
mod anonymous;
pub(crate) mod binding;
mod chat_flags;
mod clipboard;
mod directory;
mod engine;
mod environment;
mod extensions;
mod fresh;
mod gent;
mod goals;
mod images;
mod interrupt;
mod latest;
mod launch_prompt;
mod links;
mod mcp;
mod models;
mod names;
mod outage;
mod patches;
mod picker;
mod providers;
pub(crate) mod reduction;
mod remote;
mod resources;
#[cfg(any(test, feature = "native-secrets"))]
mod reviewed;
#[cfg(any(test, feature = "native-secrets"))]
pub(crate) use reviewed::{PrimaryHold, ReviewBinding, hold_primary, verify_primary};
mod shell;
mod summaries;
mod supersede;
pub(crate) mod totals;
mod tree;
pub(crate) mod trust;
mod window;
mod workspace;

pub(crate) use directory::{DirectoryChoice, DirectoryQuestion, Refused, asks_at_launch};
pub(crate) use engine::RestartFailure;
#[cfg(test)]
pub(crate) use environment::compare;
pub(crate) use environment::{EnvironmentReport, SnapshotState};
pub(crate) use gent::GentEntry;
#[cfg(test)]
pub(crate) use mcp::LOST as MCP_LOST;
pub(crate) use mcp::{McpCommand, McpReconnect, McpSwitch, McpUpdate};
pub(crate) use models::{ModelJobs, ModelJobsUpdate, older_service_note};
#[cfg(test)]
pub(crate) use models::{older_build_note, older_pause_note};
pub(crate) use outage::{ConnectionView, ServiceNotice};
use outage::{away_from, away_from_tui};
pub(crate) use picker::{PickerRow, PickerWatch};
#[cfg(test)]
pub(crate) use tests::during_an_update;

use crate::{Launch, LaunchMode, TuiError, editor::QueuedText, goal};
use quip_runtime::prompt::{Attachment, PromptUpload, UserPrompt};
use quip_runtime::{Client, EnvironmentStore, RuntimeError, RuntimePaths, SessionCreation};
use quip_types::*;
use std::collections::VecDeque;
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const GOAL_REFRESH_INTERVAL: Duration = Duration::from_secs(2);
pub(crate) const GOAL_RESUME: &str =
    "Use /goal resume to continue the goal. Your draft is preserved.";
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(600);
/// The status while the attached chat has a turn it has not finished on a
/// branch other than its active one.
const OTHER_BRANCH_RUN: &str = "An unfinished turn belongs to another branch of this chat. Select that branch before resuming it.";

/// Goal guidance remains addressed to the same goal across attempt
/// boundaries. Ordinary turns are fenced by the lease the client saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QueueTarget {
    Run(RunLease),
    Goal(GoalId),
}

/// Enter steers a goal even between attempts. Alt+Enter leaves a
/// follow-up on a held goal unless an ordinary turn is already working.
pub(crate) fn queues_for_goal(
    status: GoalStatusKind,
    kind: QueuedInputKind,
    working: bool,
) -> bool {
    match status {
        GoalStatusKind::Running | GoalStatusKind::Waiting => true,
        GoalStatusKind::Paused | GoalStatusKind::Blocked => {
            kind == QueuedInputKind::FollowUp && !working
        }
        GoalStatusKind::Complete | GoalStatusKind::Cancelled => false,
    }
}

enum PromptOrigin {
    Launch,
    Editor { literal: bool },
}

/// The editor releases only the single, already parsed first submission.
pub(crate) enum FirstInput {
    Prompt {
        prompt: UserPrompt,
        literal: bool,
    },
    Create(GoalSpec),
    Queue(GoalSpec),
    Shell {
        request: UserShellRequest,
        cancel: CancellationToken,
    },
}

/// A timer belongs to one saved chat and one specific tool invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Timer {
    pub session_id: SessionId,
    pub invocation: ToolInvocationId,
}

/// Only the frame requesting a stored picture holds a strong reference.
/// Dropping that reference cancels queued reads and reconnect retries.
pub(crate) type ImageScope = std::sync::Weak<(SessionId, BranchId)>;

pub(crate) enum Action {
    #[cfg(any(test, feature = "native-secrets"))]
    VerifyPrimary(Box<reviewed::PrimaryCheck>),
    // Local FIFO marker only. The worker completes its current action or
    // poll before handling this, including any delayed mailbox read.
    #[cfg(any(test, feature = "native-secrets"))]
    ReviewBoundary(CommandId),
    PrepareFirstTurn {
        draft: SessionId,
        target: SessionId,
        revision: Option<Revision>,
    },
    Anonymous {
        cwd: PathBuf,
        source: Option<Branch>,
    },
    New {
        cwd: PathBuf,
        prompt: Option<UserPrompt>,
    },
    Attach(SessionId),
    /// Follow an agent link without applying this terminal's launch flags.
    AttachAgent(SessionId),
    Picker,
    CheckEphemeral,
    PreviewUpdate {
        id: SessionId,
        allow: bool,
    },
    /// Reads the attached chat's inventory again, as after a `/settings`
    /// save, without a status. It arrives as [`Update::Resources`].
    ReadResources(SessionId),
    GentDecision {
        session_id: SessionId,
        review: CommandId,
        decision: GentSecretDecision,
    },
    DecideMedia {
        session_id: SessionId,
        review: MediaReview,
        allow: bool,
    },
    DecideMemoryMigration {
        session_id: SessionId,
        prompt: String,
        run: bool,
    },
    InspectTurnPreview {
        session_id: SessionId,
        lease: RunLease,
        stream_id: String,
        reply: tokio::sync::oneshot::Sender<Option<TurnPreview>>,
    },
    InspectSaved {
        session_id: SessionId,
        node_id: NodeId,
        reply: tokio::sync::oneshot::Sender<Option<String>>,
    },
    InspectPrompt {
        session_id: SessionId,
        reply: tokio::sync::oneshot::Sender<Result<quip_types::PromptInspection, String>>,
    },
    ObserverSettings {
        session_id: SessionId,
        change: Option<ObserverSettings>,
        reply: tokio::sync::oneshot::Sender<Result<ObserverSettings, String>>,
    },
    /// `/reload` for the attached chat: restarts its extensions and reloads
    /// its resources in the daemon. The answer arrives as
    /// [`Update::Reloaded`].
    Reload(SessionId),
    /// Lists the chat's extension commands again after the agent permissions
    /// changed, without reloading them.
    RefreshExtensionCommands(SessionId),
    /// Runs on a separate connection; the outcome arrives as an update.
    RunExtensionCommand(ExtensionCommandRequest),
    /// Closes the running command's connection, which cancels it.
    CancelExtensionCommand(SessionId),
    /// The `/mcp` manager opened, which connects the chat's enabled servers.
    /// The chat's view arrives as updates until the manager drops the sender
    /// of `closed`, however it closes.
    McpPanel {
        session_id: SessionId,
        closed: tokio::sync::oneshot::Receiver<()>,
    },
    /// One `/mcp` control, sent on the manager's connection.
    McpControl(McpSessionRequest),
    /// An `/mcp` Enable or Disable, saved after the switches before it and
    /// then applied to the chat.
    McpSwitch(McpSwitch),
    /// A `/mcp` subcommand, which the chat's view answers once the
    /// connects that attaching it started settled.
    McpCommand {
        session_id: SessionId,
        command: McpCommand,
    },
    /// `/mcp reconnect`'s server; the view after its attempt settled
    /// arrives as an update.
    McpReconnect(McpReconnect),
    /// The chat's resources were reloaded: connect its servers again and report
    /// on them once they settle, as the reference agent's reload starts its
    /// session again.
    McpReloaded(SessionId),
    ReadChatModels(SessionId),
    SetChatModels(ChatModelUpdate),
    ReduceContext(Box<reduction::Decision>),
    /// A capacity request the user made: `/probe`, its subcommands and the
    /// re-probe actions. A status naming an unfinished run is followed
    /// until it ends.
    Capacity(CapacityCommand),
    /// A capacity status read in the background: for the banner, after a
    /// settings save and when `/model` opens. Its refusal is not a notice.
    CapacityCheck,
    /// Explicit confirmation in the host-wide `/engine restart` dialog.
    RestartEngine,
    /// The Quip service's model install jobs: read, followed, started and
    /// stopped for `/model`'s install screens and the footer. Answers
    /// arrive as [`Update::ModelJobs`].
    ModelJobs(ModelJobs),
    /// `/login`'s Recheck. Runs on a separate connection; the report
    /// arrives as an update.
    CheckProvider {
        session_id: SessionId,
        provider: ExternalProviderId,
    },
    ReadTree {
        session_id: SessionId,
        after: Option<NodeId>,
    },
    CopyLastAssistant(SessionId),
    SessionStats(SessionId),
    CopyTreeEntry {
        session_id: SessionId,
        node_id: NodeId,
    },
    SetTreeLabel {
        session_id: SessionId,
        expected_revision: Revision,
        expected_context_revision: Revision,
        node_id: NodeId,
        label: Option<String>,
    },
    ApplyTree {
        session: Session,
        branch: Branch,
        mutation: TreeMutation,
    },
    SummarizeBranch(BranchSummaryRequest),
    Compact(CompactionRequest),
    CancelSummary(CommandId),
    RunShell(UserShellRequest),
    CancelShell {
        scope: UserShellScope,
        id: CommandId,
    },
    Submit {
        #[cfg(test)]
        review: Option<crate::terminal::input::TurnSender>,
        session: Session,
        branch: Branch,
        text: String,
        attachments: Vec<Attachment>,
        from_queue: Option<QueuedText>,
        /// On a saved root before the first goal card, keep Enter and
        /// Alt+Enter distinct so the worker can resolve their destination.
        check_goal: Option<QueuedInputKind>,
        /// The paused or interrupted turn the new one replaces.
        supersede: Option<RunLease>,
    },
    QueueInput {
        session_id: SessionId,
        branch_id: BranchId,
        target: QueueTarget,
        literal: bool,
        kind: QueuedInputKind,
        text: String,
        attachments: Vec<Attachment>,
    },
    TakeQueuedInput {
        session_id: SessionId,
        branch_id: BranchId,
        id: NodeId,
        max_bytes: usize,
    },
    TakeQueuedInputs {
        session_id: SessionId,
        branch_id: BranchId,
        max_bytes: usize,
        /// The paused turn's lease, or None for an explicit Alt+Up.
        after_pause: Option<RunLease>,
    },
    Rename {
        ephemeral: bool,
        session: Session,
        name: String,
    },
    /// Archive a chat. A picker row that is not the attached chat is
    /// archived over a fresh connection bound to that row.
    Delete {
        session: Session,
        ephemeral: bool,
    },
    Goal {
        session_id: SessionId,
        action: goal::Action,
        draft: String,
    },
    AgentActivity {
        session: Session,
        action: crate::agents::Action,
        draft: String,
        /// The settings' agent permissions, read for a list when it was
        /// asked for, so it shows what each child can use now.
        ceiling: Option<AgentPermissions>,
    },
    Pause(RunLease),
    CancelTimer(Timer),
    CancelWakeTimer(Timer),
    CancelAgents {
        session_id: SessionId,
        assignments: Vec<(SessionId, u64)>,
    },
    SteerTurn(SteeringRequest),
    Resume(Run),
    Older(NodeId),
    Latest,
    /// Write a persistent chat to a file in the client's directory.
    Export {
        session_id: SessionId,
        path: PathBuf,
        format: SessionExportFormat,
    },
    /// Verify a file, then create a chat from it and attach to it. A file
    /// that records a directory missing here waits for [`Action::CommitImport`].
    Import {
        path: PathBuf,
        /// The path as typed, which upstream repeats in its messages.
        display: String,
    },
    /// Create the chat for the staged import in the current directory.
    CommitImport,
    /// Discard the staged import.
    CancelImport,
    /// Fetch these edit patches of the attached chat, in this order,
    /// instead of any asked for before.
    ToolPatches {
        session_id: SessionId,
        tool_ids: Vec<ToolInvocationId>,
        /// The serial of the last patch the terminal took in. A listed
        /// patch answered at or before it was dropped from the cache and is
        /// wanted again.
        seen: u64,
    },
    /// Read the dimensions of tool-result images from their stored headers.
    /// The reads run beside a pending chat command.
    ImageDimensions(Vec<BlobRef>),
    /// Read a saved image in full and make it ready for a terminal that speaks the
    /// protocol. The read runs beside a pending chat command, and the image is made ready off
    /// the worker.
    FetchImage(BlobRef, crate::terminal_caps::ImageProtocol, ImageScope),
    /// Prepare bytes held only in the editor. This never goes over IPC.
    PrepareDraftImage(Attachment, crate::terminal_caps::ImageProtocol, ImageScope),
    /// Copy text the client already holds, such as a fullscreen mouse
    /// selection. It needs no daemon, so it runs beside a pending command.
    CopyText(String),
    /// Open the target of the link a fullscreen click chose with the
    /// system's opener. It needs no daemon, so it runs beside a pending
    /// command.
    OpenLink(String),
    /// The user's choice for a chat whose directory is missing. Cancel is
    /// handled by the UI alone.
    AnswerDirectory {
        question: Box<DirectoryQuestion>,
        choice: DirectoryChoice,
    },
    /// `/env`: compare the chat's snapshot with this client's environment.
    ShowEnvironment(SessionId),
    /// `/env refresh`: bind the chat to this client's environment.
    RefreshEnvironment(SessionId),
    /// Change only the saved directory of the displayed chat.
    Move {
        session_id: SessionId,
        revision: Revision,
        path: PathBuf,
        draft: String,
    },
    /// A project trust choice from the question or `/trust`.
    TrustChoice(Box<trust::Choice>),
    /// Escape at the trust question for these resources: nothing is saved,
    /// the chat is shown, and this client does not ask about them again.
    TrustCancel {
        session_id: SessionId,
        digest: String,
    },
    /// `/trust`: read the chat's project trust for its dialog.
    OpenTrust(SessionId),
    /// Read the attached chat's project trust again, after a run ended,
    /// `/reload` or a new `default_project_trust`.
    ReadTrust {
        session_id: SessionId,
        read: trust::Read,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TreeMutation {
    Navigate(NodeId),
    Fork(NodeId),
    Clone,
}

pub(crate) enum SummaryUpdate {
    Running,
    Reconnecting,
    Opening,
    Cancelled,
    Failed(String),
    Interrupted,
    Finished(&'static str),
}

pub(crate) enum Update {
    #[cfg(any(test, feature = "native-secrets"))]
    ReviewBoundary(CommandId),
    GentEntry(Box<GentEntry>),
    GentFinished {
        session_id: SessionId,
        review: CommandId,
        acknowledged: bool,
    },
    /// The daemon specifically refused this client's older protocol. Never
    /// act on a version hint in ordinary error text.
    Upgrade {
        draft: Option<String>,
    },
    /// A blank local draft. If launch settings failed, an early Enter
    /// must stay in the editor for review when the error arrives.
    Fresh {
        id: SessionId,
        /// Only a verified /move continues a different preview's draft.
        moved_from: Option<SessionId>,
        ready: bool,
    },
    /// Only the editor that staged this turn can release the original input.
    ConfirmFirstTurn {
        target: SessionId,
        trust: Box<FirstTurnTrust>,
        revision: Revision,
        branch: BranchId,
        reply: tokio::sync::oneshot::Sender<FirstInput>,
    },
    FirstTurnRefused {
        target: SessionId,
        message: String,
    },
    /// Another client archived the saved chat before we could show it.
    FirstTurnDeleted {
        target: SessionId,
        message: String,
    },
    AnonymousOpened(SessionId),
    AnonymousLost,
    Attached {
        ephemeral: bool,
        session: Box<Session>,
        branch: Branch,
        nodes: Vec<ConversationNode>,
        run: Option<Run>,
        /// Every display fact known for the calls in `nodes`.
        summaries: Vec<ToolSummary>,
        /// The names of the agents `nodes` refer to.
        names: crate::transcript::AgentNames,
    },
    History {
        branch: Branch,
        nodes: Vec<ConversationNode>,
        older: bool,
        /// Every display fact known for the calls in `nodes`.
        summaries: Vec<ToolSummary>,
        /// The names of the agents `nodes` refer to.
        names: crate::transcript::AgentNames,
    },
    /// Display facts that changed for calls already painted.
    ToolSummaries(Vec<ToolSummary>),
    /// An edit's patch, converted for display. `None`: the daemon has none.
    ToolPatch {
        tool_id: ToolInvocationId,
        view: Option<std::sync::Arc<crate::transcript::DiffView>>,
        /// Counts the patch task's answers, this one included.
        serial: u64,
    },
    /// The daemon could not send this patch; it is not asked for again
    /// until the worker reconnects.
    ToolPatchFailed(ToolInvocationId),
    /// Whether the daemon can send patches; it is too old when it cannot.
    /// `true` after a reconnection also means patches that failed are worth
    /// asking for again.
    ToolPatchSupport(bool),
    Session(Session),
    Checkout {
        session_id: SessionId,
        cwd: String,
        label: Option<String>,
    },
    Renamed(Session),
    Deleted(Session),
    SessionStats {
        session_id: SessionId,
        stats: SessionStats,
    },
    SessionStatsFailed(SessionId),
    /// The chat's token totals for the footer, every branch included; `None`
    /// when the daemon could not count them.
    Totals {
        session_id: SessionId,
        usage: Option<TokenUsage>,
        /// An anonymous count is still pending on the owner connection.
        counting: bool,
    },
    Branch(Branch),
    Run(Option<Run>),
    Preview(TurnPreview),
    /// The provider notices of a run that ended between two polls, from its
    /// last preview, which the daemon keeps after the run.
    EndedRunNotices {
        lease: RunLease,
        notices: Vec<String>,
    },
    Picker(Vec<PickerRow>),
    Resources {
        session_id: SessionId,
        inventory: ResourceInventory,
    },
    MemoryMigration {
        session_id: SessionId,
        result: Result<Option<AgentId>, String>,
    },
    /// The daemon's answer to `/reload`, or why it could not be had.
    Reloaded {
        session_id: SessionId,
        result: Result<ResourceReload, String>,
    },
    ActiveEphemeral(Vec<SessionId>),
    ExtensionCommands {
        session_id: SessionId,
        /// `Err` means the client could not ask the daemon.
        result: Result<ExtensionCommandList, String>,
    },
    /// The chat's commands, listed again after the agent permissions changed.
    ExtensionCommandsRefreshed {
        session_id: SessionId,
        result: Result<ExtensionCommandList, String>,
    },
    ExtensionCommand {
        session_id: SessionId,
        command: String,
        /// `Err` means the client could not deliver the command or read its outcome.
        result: Result<ExtensionCommandOutcome, String>,
    },
    ExtensionCommandCancelled {
        session_id: SessionId,
        command: String,
    },
    /// A chat's MCP view, why the manager's request failed, or a switch
    /// that was not saved.
    McpSession {
        session_id: SessionId,
        update: McpUpdate,
    },
    ReducedContext {
        request: CommandId,
        result: Result<Box<ChatModelState>, String>,
    },
    ModelLoad {
        session_id: SessionId,
        model: String,
        load: ModelLoad,
        observed: Instant,
    },
    ChatModels {
        session_id: SessionId,
        state: Option<Box<ChatModelState>>,
        change: Option<ChatModelChange>,
        error: Option<String>,
    },
    ProviderCheck {
        session_id: SessionId,
        provider: ExternalProviderId,
        /// `Err` means the client could not deliver the check or read its
        /// report.
        result: Result<Box<ProviderCheckReport>, String>,
    },
    GoalCard {
        session_id: SessionId,
        goal: Option<GoalCard>,
    },
    GoalNotice(String),
    /// The goal the daemon accepted, before its refreshed card arrives.
    GoalStarted(SessionId, GoalId),
    GoalQueued(SessionId, GoalId, String),
    TreePage {
        page: Box<SessionTreePage>,
        after: Option<NodeId>,
    },
    TreeApplied {
        session_id: SessionId,
        mutation: TreeMutation,
        draft: Option<String>,
    },
    /// A copy of chat text finished. `copied` is set when the text reached
    /// the clipboard; `message` reports the outcome either way.
    Clipboard {
        message: String,
        copied: bool,
    },
    Shell(Box<UserShellRecord>),
    ShellProblem {
        request: UserShellRequest,
        message: String,
    },
    TreeLabelSaved {
        node: Box<ConversationNode>,
        branch: Branch,
    },
    AgentCard {
        session_id: SessionId,
        agent: Option<AgentCard>,
    },
    /// The attached chat's agent mail changed.
    MailboxSummary {
        session_id: SessionId,
        summary: Option<Box<MailboxSummary>>,
    },
    TimerCancelled {
        timer: Timer,
        cancelled: bool,
    },
    WakeTimerCancelled {
        timer: Timer,
        cancelled: bool,
    },
    AgentsCancelled {
        session_id: SessionId,
        assignments: Vec<(SessionId, u64)>,
        count: u32,
    },
    /// Delivery details can arrive after Accepted released the editor.
    MailDelivery(String),
    AgentNotice(String),
    BranchSummary {
        id: CommandId,
        state: SummaryUpdate,
    },
    Compaction {
        id: CommandId,
        state: SummaryUpdate,
    },
    Accepted,
    /// Release the editor and show the saved input together. Escape can
    /// arrive before the next full queue read.
    SteeringAccepted {
        waiting_for_workspace: bool,
        branch_id: BranchId,
        input_id: NodeId,
        preview: String,
        images: Vec<BlobRef>,
    },
    /// Why the run's model dispatch waits for the GPU, or `None` once it
    /// does not.
    GpuWait(Option<String>),
    EngineRestarted(Result<(), RestartFailure>),
    /// A shared pool changed since the last capacity or model read.
    Pool(Option<PoolStatus>),
    /// The daemon's capacity and probe run, or why it refused the request,
    /// with the daemon generation that answered, and whether the user made
    /// the request or it was read in the background.
    Capacity {
        status: Result<Box<CapacityStatus>, String>,
        generation: Option<String>,
        requested: bool,
    },
    /// The service's model install jobs, or what became of a request about
    /// them.
    ModelJobs(ModelJobsUpdate),
    /// One preview or confirmation, matched to the open removal dialog.
    ModelRemoval {
        request: CommandId,
        result: Result<Box<ModelReply>, String>,
    },
    SubmittingAttachments(SessionId, Vec<Attachment>),
    InputQueue {
        branch_id: BranchId,
        items: Vec<QueuedInputPreview>,
    },
    QueuedDraft {
        session_id: SessionId,
        branch_id: BranchId,
        draft: QueuedDraftId,
        input: Box<QueuedInput>,
    },
    RestoredInputs(Vec<QueuedInput>),
    /// The branch's queue, taken after Escape paused its turn.
    RestoredAfterPause {
        branch_id: BranchId,
        items: Vec<QueuedInput>,
    },
    Error {
        message: String,
        draft: Option<String>,
    },
    Status(String),
    /// The daemon stopped answering, or (`None`) answered again.
    Connection(Option<ConnectionView>),
    /// A slow owner request keeps its socket. None clears the wait.
    AnonymousWait(Option<u64>),
    /// The footer's note on the user service's update queue: an update that
    /// is installing or one that waits for the daemon to be free.
    ServiceNotice(Option<ServiceNotice>),
    /// An export or import finished; upstream reports this as a status line.
    Transferred(String),
    /// An export or import failed; upstream reports this as an error line.
    TransferFailed(String),
    /// A verified import records a working directory that does not exist
    /// here. The worker keeps it staged until the user chooses.
    ImportDirectoryMissing {
        recorded: String,
        fallback: String,
    },
    /// A `/skill:` command names a skill the daemon could not read. The
    /// reference agent reports it as an error line and then sends the command
    /// as typed.
    SkillLoadFailed(String),
    /// Image dimensions by SHA-256. `None` means the header named none, the
    /// daemon refused the read, or the read lost its connection three times in
    /// a row. Images a lost connection left come in a later update, once the
    /// worker reaches the daemon again.
    ImageDimensions(Vec<(String, Option<quip_types::image::ImageDimensions>)>),
    /// An [`Action::FetchImage`] finished for the image with this SHA-256 and the protocol it
    /// named: the image ready for that protocol, or why it cannot be drawn. A read that loses
    /// its connection is made again once the worker reaches the daemon, and reports only then.
    ImageFetched(
        String,
        crate::terminal_caps::ImageProtocol,
        Result<std::sync::Arc<crate::images::Prepared>, String>,
        ImageScope,
    ),
    /// The worker left the requested chat or branch before reading it.
    ImageReadStopped(ImageScope),
    /// A [`Action::CopyText`] finished, with the clipboard's error if it failed.
    Copied(Result<crate::terminal::Delivery, String>),
    /// An [`Action::OpenLink`] failed, saying why.
    LinkFailed(String),
    /// A chat about to be shown has no directory to run in. It is shown
    /// only after the user's choice.
    DirectoryMissing(Box<DirectoryQuestion>),
    /// The upstream status line after the chat a choice opened is shown.
    StatusNotice(String),
    /// A warning line, such as a saved tool selection the chat flags
    /// replaced, shown after the chat it concerns.
    Warning(String),
    /// The chat flags did not all apply to a chat opened after the launch
    /// chat, which stays open; the message says why, for an error line.
    ChatFlagsFailed(String),
    /// No choice could be made. In a chat the message is the status; at
    /// launch the client exits 1 and prints it in red, as upstream does.
    DirectoryFailed {
        message: String,
        startup: bool,
    },
    /// What `/env` shows.
    Environment(Box<EnvironmentReport>),
    /// The directory already matches. End the move without reattaching.
    MoveUnchanged(String),
    /// A directory or environment change committed. Say when it applies.
    EnvironmentRefreshed(String),
    /// The chat's folder has project resources waiting for a decision: ask,
    /// or draw the question again for a folder or resources that changed.
    /// `status` says why it is drawn again.
    TrustQuestion {
        view: Box<ProjectTrustView>,
        status: Option<String>,
    },
    /// The trust question for this chat closed.
    TrustAnswered(SessionId),
    /// `/trust`'s dialog, or the dialog again after a refused choice.
    TrustDialog {
        view: Box<ProjectTrustView>,
        status: Option<String>,
    },
    /// A `/trust` choice was saved.
    TrustSaved {
        session_id: SessionId,
        trusted: bool,
    },
    /// The chat's project trust, read for `read`.
    Trust {
        view: Box<ProjectTrustView>,
        read: trust::Read,
    },
}

/// A verified import waiting for the user's choice of directory. The daemon
/// discards the staged file when this connection closes.
struct StagedImport {
    client: Client,
    preview: SessionImportPreview,
    display: String,
}

struct Pending {
    action: ClientAction,
    after: After,
}

enum After {
    OpeningPrompt(Box<goals::OpeningPrompt>),
    FirstTurn {
        uncertain: bool,
        shell_cancel: Option<CancellationToken>,
    },
    Create {
        draft: bool,
        uncertain: bool,
        prompt: Option<UserPrompt>,
    },
    Submit {
        draft: String,
        queue_source: Option<Box<workspace::Source>>,
    },
    Rename {
        session_id: SessionId,
        ephemeral: bool,
    },
    Delete {
        session: Box<Session>,
        ephemeral: bool,
    },
    QueueInput {
        draft: String,
        steering: Option<BranchId>,
        uncertain: bool,
    },
    TakeQueuedInputs,
    /// The take after Escape paused the turn on this branch.
    TakeAfterPause {
        branch_id: BranchId,
    },
    Goal {
        draft: String,
        uncertain: bool,
        /// Keep the requested boundary even when a refresh finds the
        /// goal between attempts, where the wire command has no lease.
        stop_boundary: goals::StopBoundary,
        /// How often a refused pause or cancel went again at the goal's
        /// new revision.
        refreshes: u32,
    },
    Agent {
        draft: String,
        uncertain: bool,
    },
    RunControl,
    Tree {
        mutation: TreeMutation,
        draft: Option<String>,
    },
    TreeLabel,
    Upload {
        expected: BlobRef,
        remaining: VecDeque<PromptUpload>,
        submit: Box<Pending>,
    },
    Directory(Box<directory::Step>),
    Refresh(Box<environment::Refresh>),
    Move {
        session_id: SessionId,
        environment: EnvironmentId,
        cwd: String,
        draft: String,
    },
}

impl Pending {
    fn with_uploads(self, mut remaining: VecDeque<PromptUpload>) -> Self {
        let Some(upload) = remaining.pop_front() else {
            return self;
        };
        Pending {
            action: upload.action(),
            after: After::Upload {
                expected: upload.reference,
                remaining,
                submit: Box::new(self),
            },
        }
    }

    fn rejected_draft(self) -> Option<String> {
        match self.after {
            After::OpeningPrompt(opening) => Some(opening.prompt.text),
            After::Submit { draft, .. }
            | After::QueueInput { draft, .. }
            | After::Goal { draft, .. }
            | After::Move { draft, .. }
            | After::Agent { draft, .. } => Some(draft),
            After::Create { prompt, .. } => prompt.map(|prompt| prompt.text),
            After::Upload { submit, .. } => submit.rejected_draft(),
            _ => None,
        }
    }
}

/// The daemon's error for a `/skill:` command whose skill `name` it found but
/// could not read.
fn skill_load_error<'a>(name: &str, error: &'a TuiError) -> Option<&'a str> {
    match error {
        TuiError::Runtime(RuntimeError::Remote(error))
            if error.code == ErrorCode::InvalidRequest
                && skill_block::is_skill_load_error(name, &error.message) =>
        {
            Some(&error.message)
        }
        _ => None,
    }
}

fn prompt_pending(
    session: Session,
    branch: Branch,
    prompt: &UserPrompt,
    expanded: Option<&str>,
    supersede: Option<RunLease>,
    from_queue: Option<QueuedDraftId>,
) -> Result<Pending, TuiError> {
    let (message, uploads) = prompt.prepare_with_text(expanded)?;
    let mut pending = start_pending(
        session,
        branch,
        message,
        prompt.text.clone(),
        supersede,
        from_queue,
    );
    if supersede.is_none()
        && from_queue.is_none()
        && let After::Submit { queue_source, .. } = &mut pending.after
    {
        *queue_source = Some(Box::new(workspace::Source::new(prompt, expanded)?));
    }
    Ok(pending.with_uploads(uploads.into()))
}

fn queue_pending(
    session_id: SessionId,
    branch_id: BranchId,
    target: QueueTarget,
    kind: QueuedInputKind,
    prompt: &UserPrompt,
    expanded: Option<&str>,
) -> Result<Pending, TuiError> {
    let expanded = freeze_template(prompt, expanded)?;
    let (input, uploads) = prompt.prepare_queued(kind, expanded.as_deref())?;
    let command = match target {
        QueueTarget::Run(lease) => Command::QueueInput {
            session_id,
            branch_id,
            lease,
            input,
        },
        QueueTarget::Goal(goal_id) => Command::QueueGoalInput {
            session_id,
            branch_id,
            goal_id,
            input,
        },
    };
    Ok(Pending {
        action: ClientAction::Execute(Box::new(CommandRequest::new(command))),
        after: After::QueueInput {
            draft: prompt.text.clone(),
            steering: (kind == QueuedInputKind::Steering).then_some(branch_id),
            uncertain: false,
        },
    }
    .with_uploads(uploads.into()))
}

fn freeze_template(
    prompt: &UserPrompt,
    expanded: Option<&str>,
) -> Result<Option<String>, TuiError> {
    Ok(expanded.map(|text| prompt.expand_body(text)).transpose()?)
}

fn start_pending(
    session: Session,
    branch: Branch,
    message: Message,
    draft: String,
    supersede: Option<RunLease>,
    from_queue: Option<QueuedDraftId>,
) -> Pending {
    Pending {
        action: ClientAction::StartTurn(Box::new(CommandRequest::new(Command::BeginTurn {
            id: RunId::new(),
            session_id: session.id,
            branch_id: branch.id,
            expected_revision: branch.context_revision,
            user_node_id: NodeId::new(),
            message,
            from_queue,
            supersede,
        }))),
        after: After::Submit {
            draft,
            queue_source: None,
        },
    }
}

/// Reserve the blank chat's identity before the first terminal event.
pub(crate) fn prepare(
    paths: RuntimePaths,
    launch: Launch,
    rebind: Option<SessionId>,
    connect_command: Option<String>,
    actions: mpsc::Receiver<Action>,
    updates: mpsc::Sender<Update>,
    #[cfg(any(test, feature = "native-secrets"))] review: Option<
        tokio::sync::oneshot::Sender<ReviewBinding>,
    >,
) -> (Option<SessionId>, impl Future<Output = ()>) {
    let launch = launch_prompt::without_protected_input(launch);
    let fresh = fresh::State::launch(&launch.mode, &launch.setup, paths.is_remote());
    (
        fresh.id,
        run_worker(
            paths,
            launch,
            fresh,
            rebind,
            connect_command,
            (actions, updates),
            #[cfg(any(test, feature = "native-secrets"))]
            review,
        ),
    )
}

#[cfg(any(test, feature = "bench"))]
pub(crate) fn work(
    paths: RuntimePaths,
    launch: Launch,
    actions: mpsc::Receiver<Action>,
    updates: mpsc::Sender<Update>,
) -> impl Future<Output = ()> {
    prepare(
        paths,
        launch,
        None,
        None,
        actions,
        updates,
        #[cfg(any(test, feature = "native-secrets"))]
        None,
    )
    .1
}

async fn run_worker(
    paths: RuntimePaths,
    launch: Launch,
    fresh: fresh::State,
    rebind: Option<SessionId>,
    connect_command: Option<String>,
    channels: (mpsc::Receiver<Action>, mpsc::Sender<Update>),
    #[cfg(any(test, feature = "native-secrets"))] review: Option<
        tokio::sync::oneshot::Sender<ReviewBinding>,
    >,
) {
    let (mut actions, updates) = channels;
    let Launch {
        mode,
        setup,
        warnings,
    } = launch;
    let picker = matches!(mode, LaunchMode::Resume { session: None, .. });
    // `--approve` and `--no-approve` apply through the trust state, once to
    // each chat the client opens; the other flags through `chat_flags`.
    let approve = setup.approve;
    let setup = quip_runtime::chat_setup::PreparedSetup {
        approve: None,
        initial_id: fresh.id.or(setup.initial_id),
        ..setup
    };
    let mut worker = Worker {
        #[cfg(any(test, feature = "native-secrets"))]
        review,
        #[cfg(any(test, feature = "native-secrets"))]
        review_lifetime: None,
        paths,
        connect_command,
        chat_flags: chat_flags::ChatFlags::launch(setup, warnings),
        ephemeral_launch: matches!(
            mode,
            LaunchMode::New {
                ephemeral: true,
                ..
            }
        ),
        fresh,
        private_scope: None,
        opened: None,
        anonymous: None,
        client: None,
        updates,
        attached: None,
        branch: None,
        run: None,
        goal_card: None,
        agent_card: None,
        mailbox: None,
        gent_review: None,
        goal_refresh: None,
        chat_model_state: None,
        retry_model_read: false,
        preview: None,
        input_queue: None,
        pending: None,
        pending_attach: None,
        deferred_prompt: None,
        launch_prompt: None,
        launch_prefix: None,
        deferred_tree: None,
        summary: None,
        shell: None,
        unread_images: Default::default(),
        clipboard: Default::default(),
        extensions: Default::default(),
        mcp: Default::default(),
        resources: Default::default(),
        provider_checks: Default::default(),
        viewing_older: false,
        staged_import: None,
        gpu_wait: GpuWaitPoll::default(),
        capacity: CapacityPoll::default(),
        model_jobs: Default::default(),
        tool_summaries: Default::default(),
        patches: Default::default(),
        agent_names: Default::default(),
        directory: Default::default(),
        trust: trust::State::new(approve),
        link: Default::default(),
        totals: Default::default(),
        checkout: None,
        report: Default::default(),
        window: Default::default(),
    };
    let initial = match mode {
        LaunchMode::New {
            cwd,
            initial_prompt,
            ..
        } => {
            worker
                .handle(Action::New {
                    cwd,
                    prompt: initial_prompt,
                })
                .await
        }
        LaunchMode::Resume {
            session: Some(id),
            initial_prompt,
        } => {
            // This saved chat was already open. Respect any changes made
            // since then, including while a failed bind is retried. Keep
            // the invocation flags for the next chat the user opens.
            if rebind == Some(id) && !worker.paths.is_remote() {
                if worker.chat_flags.setup.tools.is_some() {
                    worker.chat_flags.target = None;
                }
                worker.trust.flags_applied(id);
            }
            worker.deferred_prompt = initial_prompt.map(|prompt| (id, prompt));
            worker.attach(id).await
        }
        LaunchMode::Resume {
            session: None,
            initial_prompt,
        } => {
            worker.launch_prompt = initial_prompt;
            worker.picker().await
        }
        LaunchMode::Continue {
            cwd,
            initial_prompt,
        } => {
            worker.launch_prompt = initial_prompt;
            worker.continue_at(cwd).await
        }
    };
    worker.chat_flags.launch_step_done(picker);
    if let Err(error) = initial {
        // A launch prompt that no chat will get returns to the editor. The
        // startup picker keeps its prompt for the chat chosen there, and a
        // chat whose bind is retried still gets it.
        let draft = if picker || worker.pending_attach.is_some() {
            None
        } else {
            worker
                .launch_prompt
                .take()
                .or_else(|| worker.deferred_prompt.take().map(|(_, prompt)| prompt))
                .map(|prompt| prompt.text)
        };
        // A daemon that is away shows in the progress row. A returned prompt
        // still comes with a status, which then says to try again once the
        // daemon is back.
        if draft.is_some() || !worker.connection_failed(&error).await {
            worker.error(error, draft).await;
        }
    }
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let result = tokio::select! {
            biased;
            action = actions.recv() => match action { Some(action) => worker.handle(action).await, None => break },
            update = worker.report.reading() => {
                worker.emit(update).await;
                Ok(())
            }
            result = worker.totals.reading() => {
                worker.finish_totals(result).await;
                Ok(())
            }
            _ = tick.tick() => worker.tick().await,
        };
        if worker.anonymous.is_some() && worker.client.is_none() {
            worker.emit(Update::AnonymousLost).await;
            break;
        }
        if let Err(error) = result
            && !worker.connection_failed(&error).await
        {
            worker.error(error, None).await;
        }
        if worker.updates.is_closed() {
            break;
        }
    }
}

struct Worker {
    #[cfg(any(test, feature = "native-secrets"))]
    review: Option<tokio::sync::oneshot::Sender<ReviewBinding>>,
    #[cfg(any(test, feature = "native-secrets"))]
    review_lifetime: Option<reviewed::Primary>,
    paths: RuntimePaths,
    connect_command: Option<String>,
    /// The chat flags the client was started with, and the chat they apply
    /// to next.
    chat_flags: chat_flags::ChatFlags,
    ephemeral_launch: bool,
    fresh: fresh::State,
    private_scope: Option<SessionId>,
    /// Only the opener can issue background requests while the chat is idle.
    /// Keep the command ID, never another copy of the inline environment.
    opened: Option<(SessionId, CommandId)>,
    /// An anonymous binding is valid only on its original socket.
    anonymous: Option<SessionId>,
    client: Option<Client>,
    updates: mpsc::Sender<Update>,
    attached: Option<Session>,
    branch: Option<Branch>,
    run: Option<Run>,
    /// The attached chat's goal card as last reported, or `None` until it
    /// is first read after the attach.
    goal_card: Option<Option<GoalCard>>,
    agent_card: Option<AgentCard>,
    mailbox: Option<Box<MailboxSummary>>,
    /// Only a live poll on this exact connection can enable a decision.
    gent_review: Option<CommandId>,
    goal_refresh: Option<Instant>,
    chat_model_state: Option<Box<ChatModelState>>,
    /// Keep polling after a transient first read failure. A refused
    /// operation or a daemon with no model support needs no polling.
    retry_model_read: bool,
    preview: Option<PreviewCursor>,
    input_queue: Option<(BranchId, Vec<QueuedInputPreview>)>,
    pending: Option<Pending>,
    pending_attach: Option<SessionId>,
    deferred_prompt: Option<(SessionId, UserPrompt)>,
    /// The command line's prompt while the launch has yet to find its chat:
    /// the chat `--continue` finds, or the one chosen in the startup picker,
    /// which keeps it until a chat is shown, since a choice can fail.
    launch_prompt: Option<UserPrompt>,
    /// CLI file wrappers can precede a slash template in the recovered editor draft.
    launch_prefix: Option<(SessionId, String)>,
    deferred_tree: Option<(SessionId, TreeMutation, Option<String>)>,
    summary: Option<tree::SummaryJob>,
    shell: Option<shell::Job>,
    unread_images: images::Unread,
    clipboard: clipboard::Queue,
    extensions: extensions::Tasks,
    mcp: mcp::Watch,
    resources: resources::Reads,
    provider_checks: providers::Checks,
    viewing_older: bool,
    staged_import: Option<StagedImport>,
    gpu_wait: GpuWaitPoll,
    capacity: CapacityPoll,
    /// The model install jobs this terminal reads and follows.
    model_jobs: models::Poll,
    tool_summaries: summaries::Summaries,
    patches: patches::Patches,
    agent_names: names::Names,
    directory: directory::State,
    trust: trust::State,
    /// The daemon connection's health and the update queue's footer note.
    link: outage::Link,
    /// The footer's token totals for the attached chat.
    totals: totals::Totals,
    /// Last remote checkout delivered to the editor. A silent socket
    /// replacement and a new token count leave that line on screen.
    checkout: Option<(String, String)>,
    /// The user's /session request, separate from interactive commands.
    report: totals::Report,
    /// The newest page of the attached chat's active branch, while the
    /// client shows it.
    window: window::Window,
}

/// How often a running capacity probe is asked for its progress.
const CAPACITY_POLL: Duration = Duration::from_secs(1);

/// The capacity probe this terminal follows, and the daemon generation of
/// this connection.
#[derive(Default)]
struct CapacityPoll {
    follow: bool,
    /// Updated by both status reads and the regular model refresh.
    pool_notice: Option<String>,
    /// Presence also matters for the settings page when the pool is healthy.
    pool: Option<PoolStatus>,
    /// When the daemon last answered a capacity request, however it
    /// answered.
    checked: Option<Instant>,
    generation: Option<String>,
    /// The app reads capacity, so a new connection, which may reach a new
    /// daemon, reads it again.
    asked: bool,
    /// A new connection since the last answer.
    reconnected: bool,
}

/// How often the engine is asked why a run waiting for its model is held.
/// Engine status reads the router, so it is polled slower than the run.
const GPU_WAIT_POLL: Duration = Duration::from_secs(2);
/// How long one engine status request may take, as for `quip status`. The
/// daemon answers it in its main loop.
const GPU_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// What the engine last said about a run that waits for its model.
#[derive(Default)]
struct GpuWaitPoll {
    /// The phase of the run's latest preview.
    phase: Option<TurnPhase>,
    message: Option<String>,
    checked: Option<Instant>,
    /// The daemon's engine, once a status named it. Only managed llama.cpp
    /// waits for the GPU, so other engines are not asked again on this
    /// connection.
    backend: Option<EngineBackend>,
}

/// The directory upstream offers for an import whose recorded one is missing.
fn current_directory() -> PathBuf {
    std::env::current_dir()
        .map(|cwd| cwd.canonicalize().unwrap_or(cwd))
        .unwrap_or_else(|_| PathBuf::from("/"))
}

/// Queue-full and similar replies ask for the same command ID again; they
/// say nothing about whether the chat can be deleted.
fn transient_busy(error: &ProtocolError) -> bool {
    error.code == ErrorCode::Busy && error.message.contains("retry the same command ID")
}

/// The daemon's sentence without its error code or store category prefix.
fn refusal(error: &ProtocolError) -> String {
    let message = error.message.trim();
    ["busy: ", "conflict: ", "invalid operation: "]
        .iter()
        .find_map(|prefix| message.strip_prefix(prefix))
        .unwrap_or(message)
        .to_owned()
}

fn connection_timeout(remote: bool, message: &str) -> TuiError {
    if remote {
        TuiError::Runtime(RuntimeError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "SSH connection timed out",
        )))
    } else {
        TuiError::Message(message.into())
    }
}

async fn connect(paths: &RuntimePaths) -> Result<Client, TuiError> {
    Ok(
        tokio::time::timeout(Duration::from_secs(2), Client::connect(paths))
            .await
            .map_err(|_| connection_timeout(paths.is_remote(), "daemon connection timed out"))??,
    )
}

/// Background requests never replay a create. An observer can only join a
/// running chat, while an opener can also inspect an idle one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SideBinding {
    Saved,
    Observer,
    Opener(CommandId),
}

impl SideBinding {
    fn action(self, session_id: SessionId) -> Option<ClientAction> {
        match self {
            Self::Saved => None,
            Self::Observer => Some(ClientAction::BindSession { session_id }),
            Self::Opener(creation) => Some(ClientAction::BindEphemeral {
                session_id,
                creation,
            }),
        }
    }
}

impl Worker {
    fn side_binding(&self, session_id: SessionId) -> SideBinding {
        if self.private_scope != Some(session_id) {
            SideBinding::Saved
        } else if let Some((owner, creation)) = self.opened
            && owner == session_id
        {
            SideBinding::Opener(creation)
        } else {
            SideBinding::Observer
        }
    }
}

/// A connection for a background read, bound to it when it is ephemeral.
async fn open_chat_reader(
    paths: &RuntimePaths,
    session_id: SessionId,
    binding: SideBinding,
) -> Result<Client, TuiError> {
    let mut client = connect(paths).await?;
    if let Some(action) = binding.action(session_id) {
        let bound = exchange(&mut client, action)
            .await
            .map_err(|error| match error {
                TuiError::Runtime(RuntimeError::Remote(ref error))
                    if quip_runtime::refused_unread(error) =>
                {
                    TuiError::Message(refusal(error))
                }
                error => error,
            })?;
        if !matches!(bound, ServerResult::BoundSession { session, ephemeral: true } if session.id == session_id)
        {
            return Err(TuiError::Message("ephemeral session is unavailable".into()));
        }
    }
    Ok(client)
}

/// Like a watch read, inspection must be bound even for saved sessions.
async fn inspection_reader(
    paths: &RuntimePaths,
    session_id: SessionId,
    binding: SideBinding,
) -> Option<Client> {
    let mut client = open_chat_reader(paths, session_id, binding).await.ok()?;
    if binding == SideBinding::Saved
        && !matches!(exchange(&mut client, ClientAction::BindSession { session_id }).await,
            Ok(ServerResult::BoundSession {session, ephemeral: false}) if session.id == session_id)
    {
        return None;
    }
    Some(client)
}

/// How long the worker's connection waits for most replies. A reply that
/// takes longer drops the connection, and with it an ephemeral chat that no
/// running work holds. An anonymous owner cannot reconnect, so its normal
/// exchanges wait for the answer or the socket closing.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

fn request_timeout(remote: bool, action: &ClientAction) -> Duration {
    if remote {
        remote::timeout(action)
    } else {
        REQUEST_TIMEOUT
    }
}

async fn exchange(client: &mut Client, action: ClientAction) -> Result<ServerResult, TuiError> {
    let limit = request_timeout(client.is_remote(), &action);
    exchange_within(client, action, limit).await
}

async fn exchange_within(
    client: &mut Client,
    action: ClientAction,
    limit: Duration,
) -> Result<ServerResult, TuiError> {
    let remote = client.is_remote();
    Ok(tokio::time::timeout(limit, client.request(action))
        .await
        .map_err(|_| connection_timeout(remote, "daemon response timed out; reconnecting"))??)
}

impl Worker {
    /// One tick of the worker's loop: the chat's refresh, or the summary or
    /// command it waits for, then the background reads. The model jobs are
    /// polled even when the refresh failed, since they show for themselves
    /// what an outage means for a download or an install that waits.
    async fn tick(&mut self) -> Result<(), TuiError> {
        // Enter can put a message in the channel during a poll. Snapshot
        // the kind of work before a command or an attach can finish.
        let polling_chat = self.attached.is_some()
            && !self.command_pending()
            && !self.link.retry_picker
            && !self.trust.holds_attach();
        let result = if self.summary.is_some() {
            self.poll_summary().await
        } else if self.pending.is_some() {
            self.finish_pending().await
        } else if self
            .chat_flags
            .waiting_for_tools(self.pending_attach, Instant::now())
        {
            // Keep the same independent polls as after a failed bind. The
            // connection no longer belongs to the previously shown chat.
            self.poll_model_jobs().await;
            self.poll_service().await;
            return Ok(());
        } else {
            self.refresh().await
        };
        let result = if result.is_ok() {
            self.poll_capacity().await;
            self.poll_shell().await
        } else {
            result
        };
        self.poll_model_jobs().await;
        if result.is_ok() {
            self.retry_image_dimensions().await;
            self.retry_image_fetch().await;
        }
        self.poll_service().await;
        if polling_chat {
            self.report_refresh(result).await
        } else {
            result
        }
    }

    async fn ask(&mut self, action: ClientAction) -> Result<ServerResult, TuiError> {
        let limit = request_timeout(self.paths.is_remote(), &action);
        self.ask_within(action, limit).await
    }

    /// Asks on the worker's own connection, waiting up to `limit` for the
    /// reply instead of the usual two seconds.
    async fn ask_within(
        &mut self,
        action: ClientAction,
        limit: Duration,
    ) -> Result<ServerResult, TuiError> {
        if let Some(id) = self.anonymous
            && (self.client.is_none()
                || matches!(
                    action,
                    ClientAction::OpenAnonymous { .. } | ClientAction::OpenEphemeral { .. }
                )
                || matches!(action, ClientAction::BindSession { session_id } if session_id != id))
        {
            return Err(TuiError::Message(
                "Anonymous chats cannot be rebound.".into(),
            ));
        }
        let scope_change = matches!(
            action,
            ClientAction::OpenEphemeral { .. } | ClientAction::BindSession { .. }
        );
        if self.client.is_none() || scope_change {
            self.gent_review = None;
        }
        let mut action = action;
        if self.client.is_none() {
            // While the daemon is away, connections are tried with a
            // growing delay rather than on every refresh.
            if let Some(error) = self.link.hold() {
                return Err(error);
            }
            // A new connection may reach a daemon with another engine.
            self.gpu_wait.backend = None;
            self.capacity.generation = None;
            self.capacity.reconnected = self.capacity.asked;
            self.model_jobs.reconnected();
            let mut client = connect(&self.paths).await?;
            // An archive may have committed before the reply was lost.
            // Its exact receipt is still readable on an unbound connection.
            let archive = matches!(&action, ClientAction::Execute(request) if matches!(request.command, Command::ArchiveSession { .. }));
            if self.paths.is_remote()
                && !scope_change
                && !archive
                && let Some(session_id) = self
                    .pending_attach
                    .or_else(|| self.attached.as_ref().map(|session| session.id))
            {
                match exchange(&mut client, ClientAction::BindSession { session_id }).await {
                    Ok(ServerResult::BoundSession {
                        session,
                        ephemeral: false,
                    }) if session.id == session_id => {}
                    Err(TuiError::Runtime(RuntimeError::Remote(error)))
                        if self.pending_attach.is_none()
                            && error.code == ErrorCode::NotFound
                            && error.message.starts_with("This chat was deleted.") =>
                    {
                        return Box::pin(self.archived_reply(
                            &mut client,
                            session_id,
                            action,
                            limit,
                            error,
                        ))
                        .await;
                    }
                    Err(error) => return Err(error),
                    Ok(_) => {
                        return Err(TuiError::Message(
                            "The selected remote chat is unavailable.".into(),
                        ));
                    }
                }
            } else if let Some(session_id) = self.private_scope {
                // A background reader may still hold this exact chat. Never
                // retry an opener refusal against a reused public session ID.
                let bind = self
                    .side_binding(session_id)
                    .action(session_id)
                    .expect("private scope");
                if matches!(action, ClientAction::BindSession { session_id: id } if id == session_id)
                {
                    action = bind;
                } else if !scope_change {
                    let bound = exchange(&mut client, bind).await?;
                    if !matches!(bound, ServerResult::BoundSession { session, ephemeral: true } if session.id == session_id)
                    {
                        return Err(TuiError::Message("ephemeral session is unavailable".into()));
                    }
                }
            }
            self.client = Some(client);
            self.patches.reconnected();
            self.totals.reconnected();
            if self.tool_summaries.reconnected() {
                self.emit(Update::ToolPatchSupport(true)).await;
            }
        }
        let receipt = if self.paths.is_remote() {
            self.attached
                .as_ref()
                .map(|chat| chat.id)
                .zip(remote::command_id(&action))
        } else {
            None
        };
        let client = self.client.as_mut().expect("connected");
        let result = if self.anonymous.is_some() && limit == REQUEST_TIMEOUT {
            // A journal page may still be finishing when the metadata
            // poll or steering request arrives. Cancelling the exchange
            // drops its stream and the chat with it. Keep the owner alive
            // until the reply, disconnect, or the user closes the UI.
            anonymous::owner_exchange(client, action, &self.updates).await
        } else {
            exchange_within(client, action, limit).await
        };
        if result.as_ref().is_err_and(|error| {
            scope_change || !matches!(error, TuiError::Runtime(RuntimeError::Remote(_)))
        }) {
            self.client = None;
            if receipt.is_some() && result.as_ref().is_err_and(|error| self.is_outage(error)) {
                self.link.lost_receipt = receipt;
            }
        } else if receipt.is_some() && receipt == self.link.lost_receipt {
            self.link.lost_receipt = None;
        }
        // Any answer but the refusal of a draining daemon ends an outage.
        let answered = match &result {
            Ok(_) => true,
            Err(TuiError::Runtime(RuntimeError::Remote(error))) => !is_shutdown_refusal(error),
            Err(_) => false,
        };
        if answered {
            self.answered().await;
        }
        result
    }

    /// Send a capacity request, which the user made or which is read in
    /// the background, and report the answer. A refusal is the daemon's
    /// sentence. Managed engines need the daemon generation once per
    /// connection for the banner. Even a refusal counts toward the poll
    /// interval of at most one request per second. While the daemon
    /// is away, as during an update, a background read reports nothing: the
    /// progress row already says what the service is doing, and a request
    /// the user made says that instead of the connection error.
    async fn capacity(&mut self, command: CapacityCommand, requested: bool) {
        self.capacity.asked = true;
        let answer = self.ask(ClientAction::Capacity(Box::new(command))).await;
        let status = match answer {
            Ok(ServerResult::Capacity(status)) => Ok(status),
            Ok(_) => Err("The daemon answered the probe request with something else.".into()),
            Err(error) => match self.away(&error).await {
                Some(_) if !requested => {
                    self.capacity.checked = Some(Instant::now());
                    return;
                }
                Some(away) => Err(away),
                None => Err(match error {
                    TuiError::Runtime(RuntimeError::Remote(error)) => refusal(&error),
                    error => error.to_string(),
                }),
            },
        };
        self.capacity.checked = Some(Instant::now());
        self.capacity.reconnected = false;
        if let Ok(status) = &status {
            self.capacity.pool_notice = status
                .health
                .as_ref()
                .and_then(|health| health.pool_notice.clone());
            self.capacity.follow = status
                .run
                .as_ref()
                .is_some_and(|run| !run.phase.is_finished());
            if matches!(
                status.backend,
                EngineBackend::External | EngineBackend::None
            ) {
                // No banner or shared pool. Without a generation, model
                // reads won't clear the previous daemon's pool in settings.
                self.capacity.generation = None;
                if self.capacity.pool.take().is_some() {
                    self.emit(Update::Pool(None)).await;
                }
            } else if self.capacity.generation.is_none() {
                let inspected = self
                    .ask(ClientAction::Lifecycle(LifecycleCommand::Inspect))
                    .await;
                if let Ok(ServerResult::Lifecycle(lifecycle)) = inspected {
                    self.capacity.generation = Some(lifecycle.identity.instance_id.to_string());
                }
            }
        }
        let generation = self.capacity.generation.clone();
        self.emit(Update::Capacity {
            status,
            generation,
            requested,
        })
        .await;
    }

    /// Ask a followed probe for its progress, and a daemon reached on a new
    /// connection for its capacity, at most once a second.
    async fn poll_capacity(&mut self) {
        if !(self.capacity.follow || self.capacity.reconnected)
            || self
                .capacity
                .checked
                .is_some_and(|at| at.elapsed() < CAPACITY_POLL)
        {
            return;
        }
        self.capacity(CapacityCommand::Status, false).await;
    }

    async fn chat_models(
        &mut self,
        session_id: SessionId,
        change: Option<ChatModelUpdate>,
        quiet: bool,
    ) {
        // Charge the whole round trip against an idle countdown. A delayed
        // SSH response must not make an expired interval look fresh.
        let mut observed = Instant::now();
        let result = match change.as_ref() {
            Some(update) => self.ask(ClientAction::SetChatModels(update.clone())).await,
            None => self.ask(ClientAction::GetChatModels { session_id }).await,
        };
        if change.is_none() && self.chat_model_state.is_none() {
            self.retry_model_read = match &result {
                Err(TuiError::Runtime(RuntimeError::Remote(error))) => {
                    error.code == ErrorCode::Busy
                }
                Err(_) => true,
                Ok(_) => false,
            };
        }
        let (mut state, error) = match result {
            Ok(ServerResult::ChatModels(state)) if state.session_id == session_id => {
                (Some(Box::new(state)), None)
            }
            result => {
                let message = match result {
                    Err(error) => self.said(&error).await,
                    Ok(_) => "Unexpected chat model response.".into(),
                };
                // A competing client may have changed the revision, or the
                // response may have been lost after the write. Read the
                // current state instead of replaying a possibly applied edit.
                let state = if change.is_some() {
                    observed = Instant::now();
                    match self.ask(ClientAction::GetChatModels { session_id }).await {
                        Ok(ServerResult::ChatModels(state)) if state.session_id == session_id => {
                            Some(Box::new(state))
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                (state, Some(message))
            }
        };
        // The regular model read carries the fixed pool's current state,
        // even when the user who cancelled a request is in another chat.
        // Extract it before comparing picker rows. A notice alone need
        // never disturb an open picker or request the probe's list of chats.
        if let Some(state) = &mut state {
            // A changing countdown must not refresh the picker, interrupt
            // its draft or interfere with a pending model selection.
            for model in &mut state.models {
                if let Some(load) = model.local.as_mut().and_then(|local| local.load.take())
                    && model.id == state.display.model
                {
                    self.emit(Update::ModelLoad {
                        session_id,
                        model: model.id.clone(),
                        load,
                        observed,
                    })
                    .await;
                }
            }
            let pool = state
                .models
                .iter_mut()
                .find_map(|model| model.local.as_mut()?.pool.take());
            let notice = pool.and_then(PoolStatus::notice);
            if self.capacity.generation.is_some()
                && !self.capacity.follow
                && (self.capacity.pool != pool || self.capacity.pool_notice != notice)
            {
                self.capacity.pool = pool;
                self.capacity.pool_notice = notice;
                self.emit(Update::Pool(pool)).await;
            }
        }
        if quiet && (state.is_none() || state == self.chat_model_state) {
            return;
        }
        if state.is_some() {
            self.chat_model_state = state.clone();
        }
        if self.fresh.id == Some(session_id)
            && error.is_none()
            && let Some(update) = &change
        {
            self.fresh.changes.push(update.change.clone());
        }
        self.emit(Update::ChatModels {
            session_id,
            state,
            change: change.map(|update| update.change),
            error,
        })
        .await;
    }

    fn editor_prompt(
        &self,
        session: SessionId,
        text: String,
        attachments: Vec<Attachment>,
    ) -> UserPrompt {
        let mut prompt = UserPrompt::new(text, attachments);
        if let Some((id, prefix)) = &self.launch_prefix
            && *id == session
        {
            prompt.restore_prefix(prefix);
        }
        prompt
    }

    /// A queued template already includes any CLI input prefix. Rebuild
    /// its prompt without that prefix marker so it cannot be added twice.
    /// Literal messages stay literal even if a template now has their name.
    async fn submitted_body(
        &mut self,
        session_id: SessionId,
        branch_id: BranchId,
        prompt: &mut UserPrompt,
        from_queue: Option<QueuedText>,
    ) -> Result<Option<String>, TuiError> {
        if let Some(QueuedText::Borrowed(draft)) = from_queue {
            let saved = self.read_queued_draft(session_id, branch_id, draft).await?;
            // The daemon's copy can have changed since the editor borrowed
            // this message. Check its frozen expansion and labels as well.
            if !crate::app::queued_draft::public_item(&saved) {
                return Err(TuiError::Message(launch_prompt::BLOCKED.into()));
            }
            if saved.text.complete() == Some(prompt.text.as_str()) {
                if prompt
                    .attachments
                    .iter()
                    .any(|file| !saved.attachments.contains(&file.item))
                {
                    return Err(TuiError::Message(
                        "The attachments changed. Review the queued message before sending.".into(),
                    ));
                }
                *prompt = UserPrompt::new(
                    std::mem::take(&mut prompt.text),
                    saved
                        .attachments
                        .into_iter()
                        .map(Attachment::stored)
                        .collect(),
                );
                return Ok(saved
                    .expanded
                    .as_ref()
                    .and_then(QueuedBody::complete)
                    .map(str::to_owned));
            }
            if saved.expanded.is_none() {
                return Ok(None);
            }
        }
        let literal = from_queue == Some(QueuedText::Literal);
        self.expand_template(
            session_id,
            branch_id,
            prompt,
            PromptOrigin::Editor { literal },
        )
        .await
    }

    /// The daemon's expansion of `prompt` as a `/skill:` command or a prompt
    /// template, or `None` to send it as typed. `editor` marks the editor's
    /// submitted or queued text: the reference agent's editor trims it before
    /// expansion, and the listing named its template, so a daemon without one
    /// reports a stale listing. A launch prompt is expanded as given, as the
    /// reference agent's initial message is, and sent as typed when nothing has
    /// its name.
    async fn expand_template(
        &mut self,
        session_id: SessionId,
        branch_id: BranchId,
        prompt: &UserPrompt,
        origin: PromptOrigin,
    ) -> Result<Option<String>, TuiError> {
        if self
            .attached
            .as_ref()
            .is_none_or(|session| session.id != session_id || session.active_branch != branch_id)
        {
            return Err(TuiError::Message(
                "The active chat or branch changed before submission.".into(),
            ));
        }
        // The first-turn confirmation can arrive outside Action::Submit.
        let blocked = match origin {
            PromptOrigin::Launch => launch_prompt::blocked_launch(prompt),
            PromptOrigin::Editor { .. } => {
                launch_prompt::blocked(&prompt.text, &prompt.attachments)
            }
        };
        if blocked {
            return Err(TuiError::Message(launch_prompt::BLOCKED.into()));
        }
        let editor = match origin {
            PromptOrigin::Editor { literal: true } => return Ok(None),
            PromptOrigin::Editor { literal: false } => true,
            PromptOrigin::Launch => false,
        };
        let Some(input) = prompt
            .template_input()
            .filter(|input| crate::prompt_template_name(input).is_some())
        else {
            return Ok(None);
        };
        // A trailing newline or tab would otherwise end a skill's name.
        let input = if editor {
            input.trim_end_matches(fuzzy::is_js_whitespace)
        } else {
            input
        };
        // The reference agent sends a `/skill:` command as typed when neither a
        // skill nor a template has its name. The daemon runs skill discovery
        // for the command, which can take as long as an inventory read.
        let skill = skill_block::split_skill_command(input).map(|(name, _)| name);
        let ask = |templates_only| ClientAction::ExpandPromptTemplate {
            session_id,
            input: input.to_owned(),
            templates_only,
        };
        let mut result = match skill {
            Some(_) => self.ask_within(ask(false), resources::REPLY_TIMEOUT).await,
            None => self.ask(ask(false)).await,
        };
        // The reference agent reports a skill it could not read, and then
        // expands the command as a template.
        if let Some(name) = skill
            && let Err(error) = &result
            && let Some(message) = skill_load_error(name, error)
        {
            self.emit(Update::SkillLoadFailed(message.to_owned())).await;
            result = self.ask_within(ask(true), resources::REPLY_TIMEOUT).await;
            // A daemon from before `templates_only` answers the same.
            if result
                .as_ref()
                .is_err_and(|error| skill_load_error(name, error).is_some())
            {
                return Ok(None);
            }
        }
        match result? {
            ServerResult::ExpandedPrompt(Some(text))
                if text.len()
                    <= MAX_STORED_TEXT_BYTES.saturating_sub(prompt.input_prefix().len())
                    && !text.trim().is_empty() =>
            {
                let text = launch_prompt::check_expansion(prompt, text)?;
                Ok(Some(text))
            }
            ServerResult::ExpandedPrompt(Some(_)) => Err(TuiError::Message(
                "Expanded template is empty or exceeds 4 MiB.".into(),
            )),
            ServerResult::ExpandedPrompt(None) if !editor || skill.is_some() => Ok(None),
            ServerResult::ExpandedPrompt(None) => Err(TuiError::Message(
                "This template is no longer available. Use /reload to refresh commands.".into(),
            )),
            _ => Err(TuiError::Message(
                "Unexpected prompt expansion response.".into(),
            )),
        }
    }

    /// Commit a staged import, then attach to the chat it made.
    async fn finish_import(
        &mut self,
        mut client: Client,
        preview: SessionImportPreview,
        directory: Result<Option<PathBuf>, TuiError>,
        display: String,
    ) -> Result<(), TuiError> {
        let imported = async {
            let directory = directory?;
            Ok::<_, TuiError>(
                tokio::time::timeout(
                    TRANSFER_TIMEOUT,
                    quip_runtime::commit_import(
                        &mut client,
                        &self.paths,
                        &preview,
                        directory.as_deref(),
                    ),
                )
                .await
                .map_err(|_| TuiError::Message("the import timed out".into()))??,
            )
        }
        .await;
        match imported {
            Ok(receipt) => {
                let done = if receipt.applied {
                    format!("Session imported from: {display}")
                } else {
                    format!("Session already imported from: {display}")
                };
                // A file imported before returns its chat, which may since
                // have been deleted; the refusal says how to restore it.
                self.chat_flags.chosen(receipt.session.id);
                let update = match self.attach(receipt.session.id).await {
                    Ok(()) => Update::Transferred(done),
                    Err(error) => Update::TransferFailed(format!("{done}. {error}")),
                };
                self.emit(update).await;
            }
            Err(error) => self.import_failed(error).await,
        }
        Ok(())
    }

    async fn import_failed(&self, error: TuiError) {
        self.emit(Update::TransferFailed(format!(
            "Failed to import session: {error}"
        )))
        .await;
    }

    async fn emit(&self, update: Update) {
        let _ = self.updates.send(update).await;
    }
    async fn error(&mut self, error: TuiError, draft: Option<String>) {
        // A daemon updated while this chat was open speaks a protocol this
        // process cannot; only a new process can talk to it.
        let message = match &error {
            TuiError::Runtime(RuntimeError::Remote(remote))
                if matches!(
                    remote.detail,
                    Some(quip_types::ErrorDetail::StorageFull { .. })
                ) =>
            {
                format!("Error: {}", remote.message)
            }
            TuiError::Runtime(RuntimeError::Remote(remote))
                if quip_runtime::refused_as_older(remote) =>
            {
                self.emit(Update::Upgrade { draft }).await;
                return;
            }
            // While the daemon is away the progress row shows the service's
            // state, and the status line says to try again.
            _ => self.said(&error).await,
        };
        // An outstanding bind is retried on the next refresh. A local
        // timeout or a second socket drop may still need a visible error,
        // but the old editor must stay guarded until the switch resolves.
        if self.pending_attach.is_some() && self.attached.is_some() && draft.is_none() {
            self.emit(Update::Status(message)).await;
        } else {
            self.emit(Update::Error { message, draft }).await;
        }
    }

    fn command_pending(&self) -> bool {
        self.pending.is_some() || self.pending_attach.is_some() || self.summary.is_some()
    }

    async fn handle(&mut self, mut action: Action) -> Result<(), TuiError> {
        // Check before template expansion, remote work, or an error that
        // would return the message as a draft. Include literal queue edits.
        let rejected = match &mut action {
            Action::Submit {
                text, attachments, ..
            }
            | Action::QueueInput {
                text, attachments, ..
            } => launch_prompt::blocked(text, attachments).then_some(text),
            Action::New {
                prompt: Some(prompt),
                ..
            } => launch_prompt::blocked_launch(prompt).then_some(&mut prompt.text),
            _ => None,
        };
        if let Some(text) = rejected {
            zeroize::Zeroize::zeroize(text);
            self.emit(Update::Error {
                message: launch_prompt::BLOCKED.into(),
                draft: None,
            })
            .await;
            return Ok(());
        }
        // An older daemon accepts the ordinary prompt envelope but would
        // send this question to the parent. Confirm support on the bound
        // connection first, including for a re-opened queued draft.
        let addressed = match &action {
            Action::Submit { session, text, .. } => Some((session.id, text)),
            Action::QueueInput {
                session_id, text, ..
            } => Some((*session_id, text)),
            _ => None,
        };
        if let Some((session_id, text)) = addressed
            && text.trim_start().starts_with("/observer ")
            && Box::pin(self.observer_settings(session_id, None))
                .await
                .is_err()
        {
            self.emit(Update::Error {
                message: "Couldn’t confirm /observer support in this chat. Question not sent."
                    .into(),
                draft: Some(text.clone()),
            })
            .await;
            return Ok(());
        }
        // The dispatcher includes every command's state machine. Keeping
        // it out of callers also bounds stack use on the minimum compiler.
        match action {
            #[cfg(any(test, feature = "native-secrets"))]
            Action::ReviewBoundary(id) => {
                self.emit(Update::ReviewBoundary(id)).await;
                Ok(())
            }
            #[cfg(any(test, feature = "native-secrets"))]
            Action::VerifyPrimary(check) => {
                Box::pin(self.check_primary(*check)).await;
                Ok(())
            }
            Action::InspectSaved { .. } | Action::InspectTurnPreview { .. } => {
                Box::pin(self.inspect(action)).await
            }
            Action::ObserverSettings {
                session_id,
                change,
                reply,
            } => {
                // This dialog owns its reply even when a turn receipt is
                // pending. A cancelled read cannot update a later dialog.
                if !reply.is_closed() {
                    let result = Box::pin(self.observer_settings(session_id, change)).await;
                    let _ = reply.send(result);
                }
                Ok(())
            }
            Action::PrepareDraftImage(file, protocol, scope) => {
                self.prepare_draft_image(file, protocol, scope);
                Ok(())
            }
            Action::GentDecision {
                session_id,
                review,
                decision,
            } => {
                let acknowledged = Box::pin(self.gent_decision(session_id, review, decision)).await;
                self.emit(Update::GentFinished {
                    session_id,
                    review,
                    acknowledged,
                })
                .await;
                Ok(())
            }
            Action::DecideMedia {
                session_id,
                review,
                allow,
            } => {
                Box::pin(self.decide_media(session_id, review, allow)).await;
                Ok(())
            }
            Action::DecideMemoryMigration {
                session_id,
                prompt,
                run,
            } => {
                Box::pin(self.decide_memory_migration(session_id, prompt, run)).await;
                Ok(())
            }
            // An agent switch can nest a full chat bind. Keep the large
            // dispatcher off that stack. Pending commands still take the
            // usual refusal path below so the editor recovers its draft.
            Action::AgentActivity {
                session,
                action,
                draft,
                ceiling,
            } if !self.command_pending() => {
                let source = session.id;
                if self
                    .attached
                    .as_ref()
                    .is_none_or(|attached| attached.id != source)
                {
                    self.error(
                        TuiError::Message(
                            "The chat changed before the agent command was submitted.".into(),
                        ),
                        Some(draft),
                    )
                    .await;
                } else if let Err(error) =
                    Box::pin(self.agent_activity(session, action, &draft, ceiling)).await
                {
                    // Once a bind is retrying or the destination is already
                    // shown, use the normal attach error path. Restoring the
                    // command would unlock or overwrite the wrong editor.
                    if self.pending_attach.is_some()
                        || self.attached.as_ref().is_none_or(|chat| chat.id != source)
                    {
                        return Err(error);
                    }
                    self.error(error, Some(draft)).await;
                }
                Ok(())
            }
            _ => Box::pin(self.dispatch(action)).await,
        }
    }

    async fn observer_settings(
        &mut self,
        session_id: SessionId,
        change: Option<ObserverSettings>,
    ) -> Result<ObserverSettings, String> {
        if self.pending_attach.is_some()
            || self.private_scope.is_some()
            || self.anonymous.is_some()
            || self.attached.as_ref().is_none_or(|session| {
                session.id != session_id || session.parent_id.is_some() || session.archived
            })
        {
            return Err("Open /observer in a saved parent chat.".into());
        }
        let action = match change {
            Some(settings) => ClientAction::SetObserverSettings {
                session_id,
                settings,
            },
            None => ClientAction::GetObserverSettings { session_id },
        };
        match self.ask(action).await {
            Ok(ServerResult::ObserverSettings(settings))
                if (1..=50).contains(&settings.context_percent) =>
            {
                Ok(settings)
            }
            Ok(_) => Err("Unexpected observer settings response.".into()),
            Err(error) => Err(self.said(&error).await),
        }
    }

    // Inspection has no command receipt. Keep its read futures separate
    // from dispatch, especially when an agent switch nests another bind.
    async fn inspect(&mut self, action: Action) -> Result<(), TuiError> {
        if let Action::InspectSaved {
            session_id,
            node_id,
            mut reply,
        } = action
        {
            if reply.is_closed()
                || self.pending_attach.is_some()
                || self.attached.as_ref().is_none_or(|s| s.id != session_id)
            {
                return Ok(());
            }
            if self.anonymous.is_some() {
                // Preserve the unique owner socket. Cancel only between
                // exchanges so a late chunk cannot become the next reply.
                let text = tree::saved_text(session_id, node_id, &mut (&mut *self, &reply)).await;
                let _ = reply.send(text);
                return Ok(());
            }
            let binding = self.side_binding(session_id);
            let paths = self.paths.clone();
            tokio::spawn(async move {
                let read = async move {
                    let mut client = inspection_reader(&paths, session_id, binding).await?;
                    tree::saved_text(session_id, node_id, &mut client).await
                };
                tokio::select! {
                    _ = reply.closed() => {}
                    text = read => { let _ = reply.send(text); }
                }
            });
            return Ok(());
        }
        if let Action::InspectTurnPreview {
            session_id,
            lease,
            stream_id,
            mut reply,
        } = action
        {
            if reply.is_closed()
                || self.pending_attach.is_some()
                || self.attached.as_ref().is_none_or(|s| s.id != session_id)
                || self.run.as_ref().is_none_or(|run| run.lease() != lease)
            {
                return Ok(());
            }
            let inspect = ClientAction::InspectTurnPreview { lease, stream_id };
            // An anonymous chat has exactly one owner socket. It cannot
            // rebind, or cancel an exchange once a request was written.
            if self.anonymous.is_some() {
                if let Ok(ServerResult::TurnPreview(view)) = self.ask(inspect).await {
                    let _ = reply.send(view);
                }
                return Ok(());
            }
            // A larger reply should never delay a steer, pause or the
            // watch cursor. Closing the view cancels only this reader.
            let binding = self.side_binding(session_id);
            let paths = self.paths.clone();
            tokio::spawn(async move {
                let read = async {
                    let mut client = inspection_reader(&paths, session_id, binding).await?;
                    match exchange(&mut client, inspect).await {
                        Ok(ServerResult::TurnPreview(view)) => view,
                        _ => None,
                    }
                };
                tokio::select! {
                    _ = reply.closed() => {}
                    view = read => { let _ = reply.send(view); }
                }
            });
            return Ok(());
        }
        unreachable!("only inspection actions reach this reader")
    }

    async fn decide_media(&mut self, session_id: SessionId, review: MediaReview, allow: bool) {
        let current = self
            .attached
            .as_ref()
            .is_some_and(|s| s.id == session_id && s.parent_id.is_none())
            && self.private_scope.is_none()
            && self.anonymous.is_none()
            && self.mailbox.as_ref().and_then(|m| m.media_review) == Some(review);
        let message = if !current {
            "This media setup request is no longer current."
        } else {
            let answer = ClientAction::AgentCommand(Box::new(AgentControlRequest {
                id: CommandId::new(),
                session_id,
                command: AgentUserCommand::DecideMedia {
                    review: review.id,
                    allow,
                },
            }));
            let receipt = self.ask(answer).await;
            self.refresh_mailbox(session_id).await;
            match receipt {
                Ok(ServerResult::MediaDecisionRecorded) if allow => "Starting local media setup…",
                Ok(ServerResult::MediaDecisionRecorded) => "Media installation declined.",
                _ => "Media decision unconfirmed. Check this chat before trying again.",
            }
        };
        self.emit(Update::AgentNotice(message.into())).await;
    }

    // Only send the displayed prompt to its original chat. Like inspection,
    // this decision has no command receipt and must never be replayed.
    async fn decide_memory_migration(&mut self, session_id: SessionId, prompt: String, run: bool) {
        let result = if self.command_pending()
            || self.private_scope.is_some()
            || self.anonymous.is_some()
            || self
                .attached
                .as_ref()
                .is_none_or(|s| s.id != session_id || s.parent_id.is_some())
        {
            Err("Wait for this saved chat to finish connecting.".into())
        } else {
            match self
                .ask(ClientAction::DecideMemoryMigration {
                    session_id,
                    prompt,
                    run,
                })
                .await
            {
                Ok(ServerResult::MemoryMigrationDecided { agent_id }) => Ok(agent_id),
                Err(TuiError::Runtime(RuntimeError::Remote(error))) => Err(refusal(&error)),
                _ => Err(
                    "Memory migration unconfirmed. Check /agents and /reload before retrying."
                        .into(),
                ),
            }
        };
        self.emit(Update::MemoryMigration { session_id, result })
            .await;
    }

    async fn dispatch(&mut self, action: Action) -> Result<(), TuiError> {
        // An update offer is optional and specific to the opener. Never
        // wait for a daemon to come back to send one or replay it later.
        if let Action::PreviewUpdate { id, allow } = action {
            if !self.paths.is_remote()
                && self.client.is_some()
                && self.pending.is_none()
                && self.pending_attach.is_none()
                && self.blank_draft(id)
                && let Some((owner, creation)) = self.opened
                && owner == id
            {
                let _ = self
                    .ask(ClientAction::PreviewUpdate {
                        session_id: id,
                        creation,
                        allow,
                    })
                    .await;
            }
            return Ok(());
        }
        // The remote daemon cannot resolve a local environment snapshot,
        // and local environment variables must never be sent over SSH.
        if self.paths.is_remote()
            && matches!(
                &action,
                Action::Anonymous { .. }
                    | Action::PrepareFirstTurn { .. }
                    | Action::New { .. }
                    | Action::Move { .. }
                    | Action::RefreshEnvironment(_)
                    | Action::AnswerDirectory { .. }
                    | Action::ShowEnvironment(_)
                    | Action::Import { .. }
                    | Action::CommitImport
            )
        {
            let message = if matches!(action, Action::New { .. }) {
                "To create a remote chat, use quip connect --new HOST [DIR] [CHAT]."
            } else {
                "This action needs the remote filesystem and environment. Run it on the remote host."
            };
            let draft = match action {
                Action::New { prompt, .. } => prompt.map(|prompt| prompt.text),
                Action::Move { draft, .. } => Some(draft),
                _ => None,
            };
            self.emit(Update::Error {
                message: message.into(),
                draft,
            })
            .await;
            return Ok(());
        }
        if self.anonymous.is_some()
            && matches!(
                action,
                Action::Anonymous { .. }
                    | Action::PrepareFirstTurn { .. }
                    | Action::New { .. }
                    | Action::Picker
                    | Action::Attach(_)
                    | Action::AttachAgent(_)
                    | Action::Import { .. }
                    | Action::Export { .. }
                    | Action::CommitImport
                    | Action::AnswerDirectory { .. }
                    | Action::Move { .. }
                    | Action::Delete { .. }
                    | Action::ApplyTree {
                        mutation: TreeMutation::Clone | TreeMutation::Fork(_),
                        ..
                    }
            )
        {
            return Err(TuiError::Message(
                "Close the anonymous chat before switching sessions.".into(),
            ));
        }
        if let Action::RunShell(request) = action {
            return self.start_shell(request).await;
        }
        if let Action::CancelShell { scope, id } = action {
            return self.cancel_shell(scope, id).await;
        }
        if let Action::CancelSummary(id) = action {
            return self.cancel_summary(id).await;
        }
        if let Action::RestartEngine = action {
            self.restart_engine();
            return Ok(());
        }
        if let Action::Capacity(command) = action {
            self.capacity(command, true).await;
            return Ok(());
        }
        if let Action::CapacityCheck = action {
            self.capacity(CapacityCommand::Status, false).await;
            return Ok(());
        }
        if let Action::ModelJobs(request) = action {
            self.model_jobs(request).await;
            return Ok(());
        }
        if let Action::ToolPatches {
            session_id,
            tool_ids,
            seen,
        } = action
        {
            if self.anonymous == Some(session_id) {
                self.anonymous_patches(tool_ids, seen).await;
            } else if self.anonymous.is_none() {
                self.want_patches(session_id, tool_ids, seen);
            }
            return Ok(());
        }
        if let Action::CancelImport = action {
            // Closing the transfer connection discards the staged file.
            self.staged_import = None;
            return Ok(());
        }
        if let Action::ImageDimensions(sources) = action {
            self.image_dimensions(sources).await;
            return Ok(());
        }
        if let Action::FetchImage(source, protocol, scope) = action {
            self.fetch_image(source, protocol, scope).await;
            return Ok(());
        }
        if let Action::CopyText(text) = action {
            self.copy_selection(text).await;
            return Ok(());
        }
        if let Action::OpenLink(target) = action {
            self.open_link(target);
            return Ok(());
        }
        // Extension commands use their own connections and never wait for a
        // chat command receipt.
        if let Action::RunExtensionCommand(request) = action {
            self.run_extension_command(request).await;
            return Ok(());
        }
        if let Action::CancelExtensionCommand(session_id) = action {
            self.cancel_extension_command(session_id).await;
            return Ok(());
        }
        // So does the `/mcp` manager.
        if let Action::McpPanel { session_id, closed } = action {
            self.mcp_panel(session_id, closed);
            return Ok(());
        }
        if let Action::McpControl(request) = action {
            self.mcp_control(request);
            return Ok(());
        }
        if let Action::McpSwitch(switch) = action {
            self.mcp_switch(switch);
            return Ok(());
        }
        if let Action::McpCommand {
            session_id,
            command,
        } = action
        {
            self.mcp_command(session_id, command);
            return Ok(());
        }
        if let Action::McpReconnect(request) = action {
            self.mcp_reconnect(request);
            return Ok(());
        }
        if let Action::McpReloaded(session_id) = action {
            self.mcp_reloaded(session_id);
            return Ok(());
        }
        // So do a chat's inventory reads and reloads, except an idle
        // ephemeral chat's, which use the worker's connection.
        if let Action::InspectPrompt { session_id, reply } = action {
            if reply.is_closed() {
                return Ok(());
            }
            let result = if !self.attached.as_ref().is_some_and(|s| s.id == session_id)
                || self.pending.is_some()
                || self.pending_attach.is_some()
            {
                Err("Wait for this chat to finish connecting.".into())
            } else {
                match self
                    .ask_within(
                        ClientAction::InspectPrompt { session_id },
                        Duration::from_secs(5),
                    )
                    .await
                {
                    Ok(ServerResult::PromptInspection(view)) => Ok(view),
                    Ok(_) => Err("The daemon could not inspect this prompt.".into()),
                    Err(error) => Err(error.to_string()),
                }
            };
            let _ = reply.send(result);
            return Ok(());
        }
        if let Action::ReadResources(session_id) = action {
            self.read_resources(session_id).await;
            return Ok(());
        }
        if let Action::Reload(session_id) = action {
            self.reload_resources(session_id).await;
            return Ok(());
        }
        // So does `/login`'s Recheck.
        if let Action::CheckProvider {
            session_id,
            provider,
        } = action
        {
            self.check_provider(session_id, provider).await;
            return Ok(());
        }
        if let Action::RefreshExtensionCommands(session_id) = action {
            self.refresh_extension_commands(session_id);
            return Ok(());
        }
        // Project trust answers its question while the attach waits for it.
        match action {
            Action::TrustChoice(choice) => return self.trust_choice(*choice).await,
            Action::TrustCancel { session_id, digest } => {
                return self.trust_cancel(session_id, digest).await;
            }
            Action::OpenTrust(session_id) => {
                self.open_trust(session_id).await;
                return Ok(());
            }
            Action::ReadTrust { session_id, read } => {
                self.reread_trust(session_id, read).await;
                return Ok(());
            }
            _ => {}
        }
        if let Action::ReduceContext(decision) = action {
            Box::pin(self.reduce_context(*decision)).await;
            return Ok(());
        }
        let model_session = match &action {
            Action::ReadChatModels(session_id) => Some(*session_id),
            Action::SetChatModels(update) => Some(update.session_id),
            _ => None,
        };
        if let Some(session_id) = model_session {
            let change = match action {
                Action::SetChatModels(update) => Some(update),
                _ => None,
            };
            // This read or revision-checked update has its own reply. Keep
            // any pending command intact for its normal receipt retry.
            if self
                .attached
                .as_ref()
                .is_some_and(|session| session.id == session_id)
                && self.pending_attach.is_none()
            {
                self.chat_models(session_id, change, false).await;
            } else {
                self.emit(Update::ChatModels {
                    session_id,
                    state: None,
                    change: change.map(|update| update.change),
                    error: Some("Wait for the current chat command to finish.".into()),
                })
                .await;
            }
            return Ok(());
        }
        if self.command_pending() {
            let draft = match action {
                Action::CheckEphemeral => return Ok(()),
                Action::Submit { text, .. } | Action::QueueInput { text, .. } => Some(text),
                Action::Move { draft, .. }
                | Action::Goal { draft, .. }
                | Action::AgentActivity { draft, .. } => Some(draft),
                _ => None,
            };
            self.emit(Update::Error {
                message:
                    "Waiting for the previous command's receipt. This new action was not submitted."
                        .into(),
                draft,
            })
            .await;
            return Ok(());
        }
        match action {
            Action::Anonymous { cwd, source } => {
                self.open_anonymous(cwd, source).await?;
            }
            Action::PrepareFirstTurn {
                draft,
                target,
                revision,
            } => match Box::pin(self.prepare_first_turn(draft, target, revision)).await {
                Ok(Some((client, request, shell_cancel))) => {
                    Box::pin(self.finish_first_turn(Some(client), request, false, shell_cancel))
                        .await?;
                }
                Ok(None) => {}
                Err(error) => self.refuse_first_turn(target, error).await,
            },
            Action::New { cwd, prompt } => {
                self.chat_flags.user_opens();
                // A chat made before the launch flags applied, the launch chat,
                // is created with their tool selection, so it never runs
                // without it, and with their name.
                let creation = SessionCreation {
                    tools: self.chat_flags.creation_tools(),
                    name: self.chat_flags.creation_name(),
                    id: self
                        .chat_flags
                        .setup
                        .initial_id
                        .filter(|_| self.chat_flags.opens_launch_chat()),
                };
                // A blank /new after launch has no reserved identity. Keep it
                // in memory too, unless this is a deliberately ephemeral chat.
                let temporary = self.ephemeral_launch
                    || self
                        .private_scope
                        .is_some_and(|id| self.fresh.id != Some(id));
                let draft = !temporary
                    && prompt.is_none()
                    && (!self.chat_flags.opens_launch_chat()
                        || creation.id.is_some_and(|id| self.fresh.id == Some(id)));
                let ephemeral = temporary || draft;
                let action = EnvironmentStore::create_session_with(
                    &self.paths.state,
                    &cwd,
                    ephemeral,
                    creation,
                )?;
                self.pending = Some(Pending {
                    action,
                    after: After::Create {
                        draft,
                        prompt,
                        uncertain: false,
                    },
                });
                self.finish_pending().await?;
            }
            Action::AttachAgent(id) => self.attach_agent(id).await?,
            // `/resume ID` or a picker choice.
            Action::Attach(id) => {
                self.chat_flags.chosen(id);
                // The startup picker's choice gets the command line's prompt.
                if self.chat_flags.opens_launch_chat()
                    && let Some(prompt) = &self.launch_prompt
                {
                    self.deferred_prompt = Some((id, prompt.clone()));
                }
                self.attach(id).await?;
            }
            Action::AnswerDirectory { question, choice } => {
                self.answer_directory(*question, choice).await?;
            }
            Action::ShowEnvironment(session_id) => self.show_environment(session_id).await?,
            Action::Move {
                session_id,
                revision,
                path,
                draft,
            } => {
                self.move_chat(session_id, revision, path, draft).await?;
            }
            Action::RefreshEnvironment(session_id) => {
                self.refresh_environment(session_id).await?;
            }
            Action::Export {
                session_id,
                path,
                format,
            } => {
                // Transfers use their own connection without the short
                // interactive timeout: a long chat can take a while to render.
                let exported = async {
                    let mut client = connect(&self.paths).await?;
                    Ok::<_, TuiError>(
                        tokio::time::timeout(
                            TRANSFER_TIMEOUT,
                            quip_runtime::export_session(&mut client, session_id, format, &path),
                        )
                        .await
                        .map_err(|_| TuiError::Message("the export timed out".into()))??,
                    )
                }
                .await;
                self.emit(match exported {
                    // Upstream prints an HTML destination as given and a JSONL one resolved.
                    Ok(exported) => Update::Transferred(format!(
                        "Session exported to: {}",
                        match format {
                            SessionExportFormat::Html => path.display(),
                            SessionExportFormat::Jsonl => exported.path.display(),
                        }
                    )),
                    Err(error) => {
                        Update::TransferFailed(format!("Failed to export session: {error}"))
                    }
                })
                .await;
            }
            Action::Import { path, display } => {
                self.staged_import = None;
                let staged = async {
                    let mut client = connect(&self.paths).await?;
                    let preview = tokio::time::timeout(
                        TRANSFER_TIMEOUT,
                        quip_runtime::stage_import(&mut client, &path),
                    )
                    .await
                    .map_err(|_| TuiError::Message("the import timed out".into()))??;
                    Ok::<_, TuiError>((client, preview))
                }
                .await;
                match staged {
                    Ok((client, preview)) => {
                        if let Some(recorded) = quip_runtime::missing_import_directory(&preview) {
                            let recorded = recorded.to_owned();
                            self.staged_import = Some(StagedImport {
                                client,
                                preview,
                                display,
                            });
                            self.emit(Update::ImportDirectoryMissing {
                                recorded,
                                fallback: current_directory().display().to_string(),
                            })
                            .await;
                        } else {
                            let directory = match &preview.existing {
                                Some(_) => Ok(None),
                                None => {
                                    quip_runtime::import_directory(None, preview.cwd.as_deref())
                                        .map(Some)
                                        .map_err(TuiError::from)
                                }
                            };
                            self.finish_import(client, preview, directory, display)
                                .await?;
                        }
                    }
                    Err(error) => self.import_failed(error).await,
                }
            }
            Action::CommitImport => match self.staged_import.take() {
                Some(staged) => {
                    self.finish_import(
                        staged.client,
                        staged.preview,
                        Ok(Some(current_directory())),
                        staged.display,
                    )
                    .await?;
                }
                None => {
                    self.import_failed(TuiError::Message(
                        "the verified file is no longer staged; run /import again".into(),
                    ))
                    .await;
                }
            },
            Action::CancelImport
            | Action::ToolPatches { .. }
            | Action::ImageDimensions(_)
            | Action::FetchImage(..)
            | Action::PrepareDraftImage(..)
            | Action::CopyText(_)
            | Action::OpenLink(_) => {
                unreachable!("handled before action admission")
            }
            Action::Picker => self.picker().await?,
            Action::ReadChatModels(_)
            | Action::SetChatModels(_)
            | Action::ReduceContext(_)
            | Action::Capacity(_)
            | Action::CapacityCheck
            | Action::RestartEngine
            | Action::ModelJobs(_)
            | Action::CheckProvider { .. }
            | Action::RunExtensionCommand(_)
            | Action::CancelExtensionCommand(_)
            | Action::McpPanel { .. }
            | Action::McpControl(_)
            | Action::McpSwitch(_)
            | Action::McpCommand { .. }
            | Action::McpReconnect(_)
            | Action::McpReloaded(_)
            | Action::InspectTurnPreview { .. }
            | Action::InspectSaved { .. }
            | Action::InspectPrompt { .. }
            | Action::ObserverSettings { .. }
            | Action::AgentActivity { .. }
            | Action::GentDecision { .. }
            | Action::DecideMedia { .. }
            | Action::DecideMemoryMigration { .. }
            | Action::ReadResources(_)
            | Action::Reload(_)
            | Action::RefreshExtensionCommands(_) => {
                unreachable!("handled before action admission")
            }
            #[cfg(any(test, feature = "native-secrets"))]
            Action::VerifyPrimary(_) | Action::ReviewBoundary(_) => {
                unreachable!("handled before action admission")
            }
            Action::PreviewUpdate { .. } => unreachable!("handled before action admission"),
            Action::CheckEphemeral => {
                let mut client = connect(&self.paths).await?;
                let sessions = picker::list_ephemeral(&mut client).await?;
                self.emit(Update::ActiveEphemeral(
                    sessions.into_iter().map(|session| session.id).collect(),
                ))
                .await;
            }
            Action::ReadTree { session_id, after } => {
                let ServerResult::SessionTree(page) = self
                    .ask(ClientAction::ReadSessionTree {
                        session_id,
                        after,
                        limit: 256,
                    })
                    .await?
                else {
                    return Err(TuiError::Message("unexpected session tree response".into()));
                };
                self.emit(Update::TreePage { page, after }).await;
            }
            Action::SessionStats(session_id) => {
                if self.anonymous == Some(session_id) {
                    self.anonymous_report(session_id).await;
                } else if self.attached.as_ref().is_some_and(|s| s.id == session_id) {
                    self.report
                        .begin(&self.paths, session_id, self.side_binding(session_id));
                }
            }
            Action::CopyLastAssistant(session_id) => {
                let branch = self.session(session_id).await?.active_branch;
                let text = self.last_assistant_text(branch).await?;
                self.copy_text(
                    text,
                    "Copied last agent message to clipboard",
                    "No agent messages to copy yet.",
                )
                .await;
            }
            Action::CopyTreeEntry {
                session_id,
                node_id,
            } => {
                let entry = self.tree_entry(session_id, node_id).await?;
                let text = match entry.payload {
                    NodePayload::Message(message) => self.tree_text(message.content).await?,
                    NodePayload::UserShell(shell) => {
                        Some(format!("$ {}\n{}", shell.command, shell.output))
                    }
                    NodePayload::CustomMessage { content, .. } => self.tree_text(content).await?,
                    NodePayload::InterruptedAssistant {
                        content, reason, ..
                    } => self.tree_text(content).await?.or(Some(reason)),
                    NodePayload::Compaction { summary, .. }
                    | NodePayload::BranchSummary { summary, .. } => Some(summary),
                    _ => None,
                };
                self.copy_text(
                    text.filter(|text| !text.trim().is_empty()),
                    "Copied entry text",
                    "No text to copy",
                )
                .await;
            }
            Action::SetTreeLabel {
                session_id,
                expected_revision,
                expected_context_revision,
                node_id,
                label,
            } => {
                self.pending = Some(Pending {
                    action: ClientAction::Execute(Box::new(CommandRequest::new(
                        Command::SetTreeLabel {
                            session_id,
                            expected_revision,
                            expected_context_revision,
                            node_id,
                            label,
                        },
                    ))),
                    after: After::TreeLabel,
                });
                self.finish_pending().await?;
            }
            Action::ApplyTree {
                session,
                branch,
                mutation,
            } => {
                self.apply_tree(session, branch, mutation).await?;
            }
            Action::SummarizeBranch(request) => self.start_branch_summary(request).await?,
            Action::Compact(request) => self.start_compaction(request).await?,
            Action::RunShell(_)
            | Action::CancelShell { .. }
            | Action::CancelSummary(_)
            | Action::TrustChoice(_)
            | Action::TrustCancel { .. }
            | Action::OpenTrust(_)
            | Action::ReadTrust { .. } => {
                unreachable!("handled before action admission")
            }
            Action::Submit { .. } => Box::pin(self.submit_prompt(action)).await?,
            Action::QueueInput {
                session_id,
                branch_id,
                target,
                literal,
                kind,
                text,
                attachments,
            } => {
                let prompt = self.editor_prompt(session_id, text, attachments);
                let pending = match self
                    .expand_template(
                        session_id,
                        branch_id,
                        &prompt,
                        PromptOrigin::Editor { literal },
                    )
                    .await
                    .and_then(|expanded| {
                        queue_pending(
                            session_id,
                            branch_id,
                            target,
                            kind,
                            &prompt,
                            expanded.as_deref(),
                        )
                    }) {
                    Ok(pending) => pending,
                    Err(error) => {
                        self.error(error, Some(prompt.text)).await;
                        return Ok(());
                    }
                };
                self.pending = Some(pending);
                self.finish_pending().await?;
            }
            Action::TakeQueuedInput {
                session_id,
                branch_id,
                id,
                max_bytes,
            } => {
                self.pending = Some(Pending {
                    action: ClientAction::Execute(Box::new(CommandRequest::new(
                        Command::TakeQueuedInput {
                            session_id,
                            branch_id,
                            id,
                            max_bytes,
                        },
                    ))),
                    after: After::TakeQueuedInputs,
                });
                self.finish_pending().await?;
            }
            Action::TakeQueuedInputs {
                session_id,
                branch_id,
                max_bytes,
                after_pause,
            } => {
                let (command, after) = match after_pause {
                    Some(lease) => (
                        Command::TakePausedInputs {
                            session_id,
                            branch_id,
                            lease,
                            max_bytes,
                        },
                        After::TakeAfterPause { branch_id },
                    ),
                    None => (
                        Command::TakeQueuedInputs {
                            session_id,
                            branch_id,
                            max_bytes,
                        },
                        After::TakeQueuedInputs,
                    ),
                };
                self.pending = Some(Pending {
                    action: ClientAction::Execute(Box::new(CommandRequest::new(command))),
                    after,
                });
                self.finish_pending().await?;
            }
            Action::Rename {
                session,
                name,
                ephemeral,
            } => {
                self.pending = Some(Pending {
                    action: ClientAction::Execute(Box::new(CommandRequest::new(
                        Command::RenameSession {
                            session_id: session.id,
                            expected_revision: session.metadata_revision,
                            name,
                        },
                    ))),
                    after: After::Rename {
                        session_id: session.id,
                        ephemeral,
                    },
                });
                self.finish_pending().await?;
            }
            Action::Delete { session, ephemeral } => {
                self.pending = Some(Pending {
                    action: ClientAction::Execute(Box::new(CommandRequest::new(
                        Command::ArchiveSession {
                            session_id: session.id,
                            expected_revision: session.metadata_revision,
                        },
                    ))),
                    after: After::Delete {
                        session: Box::new(session),
                        ephemeral,
                    },
                });
                self.finish_pending().await?;
            }
            Action::Goal {
                session_id,
                action,
                draft,
            } => self.goal_action(session_id, action, draft).await?,
            Action::SteerTurn(request) => {
                // The input already has a durable receipt. Never re-submit it
                // or clear the draft on account of this best-effort signal.
                match self.ask(ClientAction::SteerTurn(request)).await? {
                    ServerResult::SteeringRequested(true) => {}
                    ServerResult::SteeringRequested(false) => {
                        self.emit(Update::Status(
                            "The stream changed. Steering will follow normal queue order.".into(),
                        ))
                        .await;
                    }
                    _ => return Err(TuiError::Message("Unexpected steering reply.".into())),
                }
            }
            Action::CancelAgents {
                session_id,
                assignments,
            } => {
                self.pending = Some(Pending {
                    action: ClientAction::CancelActiveAgents {
                        session_id,
                        assignments,
                    },
                    after: After::RunControl,
                });
                self.finish_pending().await?;
            }
            Action::CancelTimer(timer) | Action::CancelWakeTimer(timer) => {
                // A lost reply can retry only this invocation. It must never
                // select a new timer or pause a turn that has since started.
                let Timer {
                    session_id,
                    invocation,
                } = timer;
                self.pending = Some(Pending {
                    action: if matches!(action, Action::CancelWakeTimer(_)) {
                        ClientAction::CancelWakeTimer {
                            session_id,
                            invocation,
                        }
                    } else {
                        ClientAction::CancelTimer {
                            session_id,
                            invocation,
                        }
                    },
                    after: After::RunControl,
                });
                self.finish_pending().await?;
            }
            Action::Pause(lease) => {
                self.pending = Some(Pending {
                    action: ClientAction::CancelTurn(Box::new(CommandRequest::new(
                        Command::RequestRunPause { lease },
                    ))),
                    after: After::RunControl,
                });
                self.finish_pending().await?;
            }
            Action::Resume(run) => {
                self.pending = Some(Pending {
                    action: ClientAction::ResumeTurn(Box::new(CommandRequest::new(
                        Command::ResumeRun {
                            run_id: run.id,
                            expected_epoch: run.epoch,
                        },
                    ))),
                    after: After::RunControl,
                });
                self.finish_pending().await?;
            }
            Action::Older(before) => {
                if let Some(branch) = self.branch.clone() {
                    let nodes = match self.history(branch.id, Some(before)).await {
                        Ok(nodes) => nodes,
                        Err(error) => return self.report_refresh(Err(error)).await,
                    };
                    if nodes.is_empty() {
                        self.emit(Update::Status("Beginning of this branch.".into()))
                            .await;
                    } else {
                        self.viewing_older = true;
                        // The client leaves the newest page.
                        self.window.forget();
                        let summaries = self.summaries_for(branch.session_id, &nodes).await;
                        let names = match self.attached.clone() {
                            Some(session) => self.names_for(&session, &nodes).await,
                            None => Default::default(),
                        };
                        self.emit(Update::History {
                            branch,
                            nodes,
                            older: true,
                            summaries,
                            names,
                        })
                        .await;
                    }
                }
            }
            Action::Latest => {
                self.viewing_older = false;
                self.branch = None;
                // `/latest` reads the newest page in full.
                self.window.forget();
                self.refresh_while_editing().await?;
            }
        }
        Ok(())
    }

    // Keep prompt preparation and the optional terminal handoff out of
    // the dispatcher frame shared with directory, chat and agent actions.
    async fn submit_prompt(&mut self, action: Action) -> Result<(), TuiError> {
        let Action::Submit {
            #[cfg(test)]
            review,
            session,
            branch,
            text,
            attachments,
            from_queue,
            supersede,
            check_goal,
        } = action
        else {
            unreachable!("only prompt submissions reach this handler");
        };
        #[cfg(test)]
        if review.is_some()
            && (from_queue.is_some()
                || supersede.is_some()
                || check_goal.is_some()
                || !attachments.is_empty()
                || !self.review_destination(&session, &branch))
        {
            self.review_refused(text).await;
            return Ok(());
        }
        let mut prompt = self.editor_prompt(session.id, text, attachments);
        let expanded = match self
            .submitted_body(session.id, branch.id, &mut prompt, from_queue)
            .await
        {
            Ok(expanded) => expanded,
            Err(error) => {
                self.error(error, Some(prompt.text)).await;
                return Ok(());
            }
        };
        if let Some(kind) = check_goal {
            self.stage_opening_prompt(goals::OpeningPrompt {
                session,
                branch,
                prompt,
                expanded,
                kind,
            })
            .await;
            return self.finish_pending().await;
        }
        let assignment = if self.agent_card.is_some()
            && self
                .attached
                .as_ref()
                .is_some_and(|attached| attached.id == session.id)
        {
            Ok(self.agent_card.clone())
        } else {
            self.own_agent(&session).await
        };
        match assignment {
            #[cfg(test)]
            Ok(Some(_)) if review.is_some() => self.review_refused(prompt.text).await,
            Ok(Some(_)) => {
                self.attach_agent_guidance(&session, prompt, expanded)
                    .await?
            }
            Ok(None) => match prompt_pending(
                session,
                branch,
                &prompt,
                expanded.as_deref(),
                supersede,
                from_queue.and_then(QueuedText::id),
            ) {
                Ok(pending) => {
                    #[cfg(test)]
                    if let Some(sender) = review {
                        return Box::pin(self.submit_reviewed(sender, pending)).await;
                    }
                    self.stage_interactive_prompt(pending).await;
                    self.finish_pending().await?;
                }
                Err(error) => self.error(error, Some(prompt.text)).await,
            },
            Err(error) => self.error(error, Some(prompt.text)).await,
        }
        Ok(())
    }

    async fn send_pending(&mut self, pending: &Pending) -> Result<ServerResult, TuiError> {
        // A private upload and its command always use the opening socket.
        if self.anonymous.is_some() {
            return self.ask(pending.action.clone()).await;
        }
        // The chat shown may be ephemeral, and its connection reaches only it.
        if self.private_scope.is_some()
            && (matches!(pending.after, After::Directory(_))
                || (self.private_scope == self.fresh.id
                    && matches!(pending.after, After::Create { .. })
                    && matches!(pending.action, ClientAction::Execute(_))))
        {
            let mut client = connect(&self.paths).await?;
            return exchange(&mut client, pending.action.clone()).await;
        }
        let row = match &pending.after {
            After::Rename {
                session_id,
                ephemeral,
            } => Some((*session_id, *ephemeral, true)),
            // A durable chat needs no binding, so a retried delete can replay
            // its receipt even after the chat stopped accepting bindings.
            After::Delete { session, ephemeral } => Some((session.id, *ephemeral, *ephemeral)),
            _ => None,
        };
        if let Some((session_id, ephemeral, bind)) = row
            && self
                .attached
                .as_ref()
                .is_none_or(|current| current.id != session_id)
        {
            // A picker rename or delete targets its row while the chat socket stays attached.
            let mut client = connect(&self.paths).await?;
            if !bind {
                return exchange(&mut client, pending.action.clone()).await;
            }
            let bound = exchange(&mut client, ClientAction::BindSession { session_id }).await?;
            if !matches!(bound, ServerResult::BoundSession { session, ephemeral: actual } if session.id == session_id && actual == ephemeral)
            {
                return Err(ProtocolError::new(
                    ErrorCode::NotFound,
                    "Selected session is unavailable.",
                )
                .into());
            }
            return exchange(&mut client, pending.action.clone()).await;
        }
        self.ask(pending.action.clone()).await
    }

    /// Sends the pending command and handles its reply. A refused directory
    /// choice or environment refresh that is tried again stages its next
    /// command, which this loop sends instead of a nested call, so a retry
    /// adds no stack: in a debug build a nested retry under `handle`
    /// overflowed the 2 MiB thread stack.
    async fn finish_pending(&mut self) -> Result<(), TuiError> {
        // Receipt handling may reattach a chat. Keep that future off the
        // stack shared by all the commands that can reach this loop.
        while Box::pin(self.finish_pending_once()).await? {}
        Ok(())
    }

    /// One command and its reply. True when a retry is staged in
    /// `self.pending` to go at once.
    async fn finish_pending_once(&mut self) -> Result<bool, TuiError> {
        let Some(mut pending) = self.pending.take() else {
            return Ok(false);
        };
        if let After::FirstTurn {
            uncertain,
            shell_cancel,
        } = pending.after
        {
            self.finish_first_turn(None, pending.action, uncertain, shell_cancel)
                .await?;
            return Ok(false);
        }
        let reply = match self.send_pending(&pending).await {
            Ok(reply) => reply,
            Err(TuiError::Runtime(RuntimeError::Remote(error)))
                if workspace::refused(&pending, &error) =>
            {
                return Ok(self.workspace_refused(pending, &error).await);
            }
            // An active goal owns this turn until it ends. Retrying the same
            // command would tie up the worker and prevent /goal resume.
            Err(TuiError::Runtime(RuntimeError::Remote(error)))
                if matches!(
                    pending.action,
                    ClientAction::ResumeTurn(_)
                        | ClientAction::StartTurn(_)
                        | ClientAction::StartHeldTurn { .. }
                ) && ((error.code == ErrorCode::Busy
                    && refusal(&error)
                        == "this chat has an active goal; use its goal controls")
                    || (error.code == ErrorCode::Conflict
                        && refusal(&error).starts_with("This chat has an active goal."))) =>
            {
                self.goal_refresh = Some(Instant::now());
                let message = if error.code == ErrorCode::Conflict {
                    refusal(&error)
                } else {
                    "This chat has an active goal. Use /goal for status or /goal resume to continue.".into()
                };
                self.emit(Update::Error {
                    message,
                    draft: pending.rejected_draft(),
                })
                .await;
                return Ok(false);
            }
            Err(TuiError::Runtime(RuntimeError::Remote(error)))
                if error.code != ErrorCode::Busy
                    || matches!(
                        pending.after,
                        After::Goal {
                            uncertain: false,
                            ..
                        } | After::Agent {
                            uncertain: false,
                            ..
                        } | After::QueueInput {
                            uncertain: false,
                            ..
                        }
                    )
                    || (matches!(pending.after, After::Delete { .. } | After::Move { .. })
                        && !transient_busy(&error)) =>
            {
                if matches!(
                    pending.after,
                    After::Create {
                        uncertain: false,
                        ..
                    }
                ) {
                    EnvironmentStore::discard_refused_creation(
                        &self.paths.state,
                        &pending.action,
                        &error,
                    );
                }
                if error.code == ErrorCode::Conflict
                    && let Some(again) = self.refreshed_stop(&pending).await
                {
                    // A stop to a goal that moved on goes again at once.
                    self.pending = Some(again);
                    return Ok(true);
                }
                if error.code == ErrorCode::Conflict
                    && let Some(ErrorDetail::GoalOnHold {
                        status: status @ (GoalStatusKind::Blocked | GoalStatusKind::Paused),
                        target,
                        context_revision,
                        stopped_goal,
                    }) = error.detail
                    && let Some(turn) = self.chat_after_goal_stopped(
                        &pending,
                        target,
                        context_revision,
                        stopped_goal,
                    )
                {
                    self.show_held_goal(target, status).await;
                    self.input_queue = None;
                    self.pending = Some(turn);
                    return Ok(true);
                }
                if let After::Directory(step) = pending.after {
                    // A retry stages its next command for the loop above.
                    return self.directory_refused(*step, error).await;
                }
                if let After::Refresh(refresh) = pending.after {
                    return self.refresh_refused(*refresh, error).await;
                }
                let refused = match (&pending.after, &pending.action) {
                    (After::Submit { draft, .. }, _) => Some(Refused::Turn(draft.clone())),
                    (After::RunControl, ClientAction::ResumeTurn(_)) => Some(Refused::RunResume),
                    _ => None,
                };
                if !self.paths.is_remote()
                    && let Some(refused) = refused
                    && let Some(question) =
                        directory::refused_question(&error, self.private_scope.is_some(), refused)
                {
                    self.emit(Update::DirectoryMissing(Box::new(question)))
                        .await;
                    return Ok(false);
                }
                // Resuming the original run requires its tool results.
                // A new message or goal resume can instead move past an
                // unconfirmed call without repeating it.
                if matches!(pending.action, ClientAction::ResumeTurn(_))
                    && self.private_scope.is_none()
                    && self.agent_card.is_none()
                    && self
                        .attached
                        .as_ref()
                        .is_some_and(|chat| chat.parent_id.is_none())
                    && error.code == ErrorCode::Conflict
                    && refusal(&error)
                        == "unknown tool outcomes require reconciliation before resume"
                {
                    let held = matches!(&self.goal_card, Some(Some(card))
                        if matches!(card.status, GoalStatusKind::Paused | GoalStatusKind::Blocked));
                    let next = if held {
                        "Send a new message to chat or use /goal resume to continue the goal."
                    } else {
                        "Send a new message to continue without repeating the tool call."
                    };
                    self.emit(Update::Error {
                        message: format!("Error: The tool result is unknown. {next}"),
                        draft: None,
                    })
                    .await;
                    return Ok(false);
                }
                if let Some(update) = supersede::refused(&pending, &error)
                    .or_else(|| interrupt::refused(&pending, &error))
                {
                    self.emit(update).await;
                    return Ok(false);
                }
                if let After::Delete { session, .. } = pending.after {
                    // An ephemeral chat refuses rebinding once deleted, so a
                    // retry after a lost receipt learns the outcome this way.
                    if error.code == ErrorCode::NotFound
                        && error.message.starts_with("This chat was deleted.")
                    {
                        let mut session = *session;
                        session.archived = true;
                        return self.deleted(session).await.map(|()| false);
                    }
                    // An archive refusal is final: show the daemon's advice
                    // without codes. Transient queue replies retry below.
                    self.emit(Update::Error {
                        message: refusal(&error),
                        draft: None,
                    })
                    .await;
                    return Ok(false);
                }
                if matches!(pending.after, After::QueueInput { .. })
                    && error.code == ErrorCode::Conflict
                {
                    self.goal_refresh = Some(Instant::now());
                    // A clear can finish while Enter is in flight. Never
                    // steer the next goal with text intended for the old one.
                    if matches!(&pending.action, ClientAction::Execute(request)
                        if matches!(request.command, Command::QueueGoalInput { .. }))
                        && refusal(&error)
                            == "the goal or branch changed before the input was queued"
                    {
                        // Publish the current branch, run and goal before
                        // returning the draft. Enter can race the next poll.
                        let refresh = self.refresh_while_editing().await;
                        let message = if refresh.is_ok() {
                            "The goal or branch changed. Check the chat and press Enter to send your draft."
                        } else {
                            "The goal or branch changed. Check the chat after reconnecting before sending your draft."
                        };
                        self.emit(Update::Error {
                            message: message.into(),
                            draft: pending.rejected_draft(),
                        })
                        .await;
                        refresh?;
                        return Ok(false);
                    }
                }
                let draft = pending.rejected_draft();
                match environment::unavailable(&error) {
                    Some(message) => self.emit(Update::Error { message, draft }).await,
                    None => self.error(error.into(), draft).await,
                }
                return Ok(false);
            }
            Err(error) => {
                // Never change the target of a refused start to a turn
                // launched by another client. Return the draft for review.
                if let TuiError::Runtime(RuntimeError::Remote(problem)) = &error
                    && problem.code == ErrorCode::Busy
                    && refusal(problem) == "session already has a live run"
                    && let (After::Submit { draft, .. }, ClientAction::StartTurn(request)) =
                        (&pending.after, &pending.action)
                    && let Command::BeginTurn {
                        session_id,
                        branch_id,
                        ..
                    } = request.command
                {
                    let message = match self.active_run(session_id).await {
                        Ok(Some(run)) if run.branch_id != branch_id => OTHER_BRANCH_RUN,
                        _ => {
                            "The active turn changed. Check the chat and press Enter to send your draft."
                        }
                    };
                    self.emit(Update::Error {
                        message: message.into(),
                        draft: Some(draft.clone()),
                    })
                    .await;
                    return Ok(false);
                }
                if let After::Goal { uncertain, .. }
                | After::Agent { uncertain, .. }
                | After::Create { uncertain, .. }
                | After::QueueInput { uncertain, .. } = &mut pending.after
                {
                    *uncertain = true;
                }
                if let After::Directory(step) = &mut pending.after {
                    step.went_unanswered();
                }
                if let After::Refresh(refresh) = &mut pending.after {
                    refresh.went_unanswered();
                }
                // A daemon that is gone or draining keeps the command for
                // the next one, and the progress row says what happens.
                if self.is_outage(&error) {
                    self.connection_failed(&error).await;
                    self.pending = Some(pending);
                    return Ok(false);
                }
                let status = match (&pending.after, &error) {
                    (After::Delete { .. }, TuiError::Runtime(RuntimeError::Remote(error)))
                        if transient_busy(error) =>
                    {
                        "The daemon is busy; retrying the delete…".to_owned()
                    }
                    // Nothing was accepted; the same command goes again
                    // until the probe has ended.
                    (_, TuiError::Runtime(RuntimeError::Remote(error))) if is_probe_hold(error) => {
                        let doing = error
                            .message
                            .trim_end_matches("; retry the same command ID");
                        format!("Waiting: {doing}; retrying…")
                    }
                    (After::Submit { .. }, TuiError::Runtime(RuntimeError::Remote(error)))
                        if supersede::waits_for_executor(&pending, error) =>
                    {
                        supersede::WAITING.to_owned()
                    }
                    (After::RunControl, TuiError::Runtime(RuntimeError::Remote(error)))
                        if matches!(pending.action, ClientAction::ResumeTurn(_))
                            && error.code == ErrorCode::Busy
                            && error.message == EXECUTOR_FINISHING =>
                    {
                        "Waiting for the previous turn to stop before resuming…".to_owned()
                    }
                    _ => format!("{error}. Command receipt pending; reconnecting."),
                };
                self.pending = Some(pending);
                self.emit(Update::Status(status)).await;
                return Ok(false);
            }
        };
        if let After::OpeningPrompt(opening) = pending.after {
            return Ok(self.opening_prompt_reply(*opening, reply).await);
        }
        if let ClientAction::CancelActiveAgents {
            session_id,
            assignments,
        } = pending.action
        {
            let ServerResult::ActiveAgentsCancelled(count) = reply else {
                return Err(TuiError::Message(
                    "Unexpected agent cancellation reply.".into(),
                ));
            };
            self.mailbox = None;
            self.emit(Update::AgentsCancelled {
                session_id,
                assignments,
                count,
            })
            .await;
            return Ok(false);
        }
        if let ClientAction::CancelWakeTimer {
            session_id,
            invocation,
        } = pending.action
        {
            let ServerResult::WakeTimerCancelled(cancelled) = reply else {
                return Err(TuiError::Message(
                    "Unexpected wake timer cancellation reply.".into(),
                ));
            };
            // The UI removes this invocation at once. Republish the next
            // authoritative snapshot even after an intervening branch change.
            self.mailbox = None;
            self.emit(Update::WakeTimerCancelled {
                timer: Timer {
                    session_id,
                    invocation,
                },
                cancelled,
            })
            .await;
            return Ok(false);
        }
        if let ClientAction::CancelTimer {
            session_id,
            invocation,
        } = pending.action
        {
            let ServerResult::TimerCancelled(cancelled) = reply else {
                return Err(TuiError::Message(
                    "Unexpected timer cancellation reply.".into(),
                ));
            };
            self.emit(Update::TimerCancelled {
                timer: Timer {
                    session_id,
                    invocation,
                },
                cancelled,
            })
            .await;
            return Ok(false);
        }
        let queued = if let ClientAction::Execute(request) = &pending.action
            && let Command::QueueInput { input, .. }
            | Command::QueueWorkspaceInput { input, .. }
            | Command::QueueGoalInput { input, .. } = &request.command
        {
            Some((request, input))
        } else {
            None
        };
        if let Some((request, input)) = queued
            && !matches!(&reply, ServerResult::Command(receipt)
                if receipt.command_id == request.id
                    && receipt.result == CommandResult::QueuedInput(input.id))
        {
            self.client = None;
            if let After::QueueInput { uncertain, .. } = &mut pending.after {
                *uncertain = true;
            }
            self.pending = Some(pending);
            self.emit(Update::Status(
                "Checking the saved message after a mismatched queue receipt…".into(),
            ))
            .await;
            return Ok(false);
        }
        if let ClientAction::StartHeldTurn { request, .. } = &pending.action
            && !goals::matches_held_turn(request, &reply)
        {
            self.client = None;
            self.pending = Some(pending);
            self.emit(Update::Status(
                "Checking the original chat request after a mismatched receipt…".into(),
            ))
            .await;
            return Ok(false);
        }
        if let ClientAction::GoalCommand(request) = &pending.action {
            if let ServerResult::GoalCommand(receipt) = reply
                && receipt.command_id == request.id
            {
                let started = match &request.command {
                    GoalUserCommand::Create { .. }
                    | GoalUserCommand::CreateAfterChat { .. }
                    | GoalUserCommand::Replace { .. } => Some(GoalId(request.id.0)),
                    GoalUserCommand::Resume { target, .. }
                    | GoalUserCommand::ResumeAfterChat { target, .. }
                    | GoalUserCommand::Reopen { target } => Some(target.id),
                    GoalUserCommand::Queue { .. } => {
                        // A queue request can start right away on an idle chat.
                        // The receipt has no slot. Only a fresh card for this
                        // exact ID can turn a pending keypress into a pause.
                        self.goal_card = None;
                        self.refresh_mailbox_state(request.session_id, true).await;
                        goals::promoted(request, self.goal_card.as_ref().and_then(Option::as_ref))
                    }
                    _ => None,
                };
                if let Some(id) = started {
                    self.goal_card = None;
                    self.emit(Update::GoalStarted(request.session_id, id)).await;
                }
                let queued =
                    started.is_none() && matches!(request.command, GoalUserCommand::Queue { .. });
                // The notice releases the editor. Refresh the goal first so
                // the next Enter after a pause chats instead of steering.
                // A failed read cannot undo the confirmed stop.
                if matches!(
                    request.command,
                    GoalUserCommand::Pause { .. } | GoalUserCommand::Cancel { .. }
                ) {
                    if matches!(&request.command, GoalUserCommand::Cancel { target }
                        if self.mailbox.as_ref().and_then(|m| m.waiting_goal) == Some(target.id))
                    {
                        self.refresh_mailbox_state(request.session_id, true).await;
                    } else {
                        self.refresh_goal_card(request.session_id).await;
                    }
                    if self.run.is_some()
                        && let Ok(previous) = self.refresh_run_changes().await
                        && self.run != previous
                    {
                        self.emit(Update::Run(self.run.clone())).await;
                    }
                }
                let notice = goals::goal_receipt(request, started.is_some());
                self.emit(if queued {
                    Update::GoalQueued(request.session_id, GoalId(request.id.0), notice)
                } else {
                    Update::GoalNotice(notice)
                })
                .await;
                if !matches!(request.command, GoalUserCommand::Queue { .. }) {
                    self.goal_refresh = Some(Instant::now());
                }
            } else {
                self.client = None;
                if let After::Goal { uncertain, .. } = &mut pending.after {
                    *uncertain = true;
                }
                self.pending = Some(pending);
                self.emit(Update::Status(
                    "Goal receipt did not match the request. Reconnecting to retry the same command."
                        .into(),
                ))
                .await;
            }
            return Ok(false);
        }
        if let ClientAction::AgentCommand(request) = &pending.action {
            if let ServerResult::AgentCommand(receipt) = reply
                && let AgentCommandResult::Mail(mail) = receipt.result
                && receipt.command_id == request.id
                && mail.context.id == MailId(request.id.0)
            {
                self.emit(Update::Accepted).await;
                let name = self.chat_name(mail.item.mail.to).await;
                let delivery = mail
                    .delivery
                    .as_ref()
                    .map_or("Sent.", |delivery| delivery.text.as_str());
                self.emit(Update::MailDelivery(crate::agents::sent_notice(
                    &name, delivery,
                )))
                .await;
                self.goal_refresh = Some(Instant::now());
            } else {
                self.client = None;
                if let After::Agent { uncertain, .. } = &mut pending.after {
                    *uncertain = true;
                }
                self.pending = Some(pending);
                self.emit(Update::Status("Agent receipt did not match the request. Reconnecting to retry the same command.".into())).await;
            }
            return Ok(false);
        }
        if let After::Upload {
            expected,
            remaining,
            submit,
        } = pending.after
        {
            if matches!(reply, ServerResult::StoredBlob(actual) if actual == expected) {
                self.pending = Some(submit.with_uploads(remaining));
            } else {
                self.error(
                    TuiError::Message("daemon returned an incorrect attachment receipt".into()),
                    submit.rejected_draft(),
                )
                .await;
            }
            return Ok(false);
        }
        let ServerResult::Command(receipt) = reply else {
            return Err(TuiError::Message(
                "daemon returned an unexpected command receipt".into(),
            ));
        };
        match (pending.after, receipt.result) {
            (After::Create { prompt, draft, .. }, CommandResult::Session(session)) => {
                if draft {
                    // Only a confirmed create replaces the previous draft and
                    // its pending model choices.
                    self.fresh = fresh::State {
                        id: Some(session.id),
                        ..Default::default()
                    };
                }
                if let ClientAction::OpenEphemeral { request, .. } = pending.action {
                    self.private_scope = Some(session.id);
                    self.opened = Some((session.id, request.id));
                }
                self.deferred_prompt = prompt.map(|text| (session.id, text));
                self.chat_flags.created(session.id);
                self.attach(session.id).await?;
            }
            (After::Rename { .. }, CommandResult::Session(session)) => {
                if self
                    .attached
                    .as_ref()
                    .is_some_and(|current| current.id == session.id)
                {
                    #[cfg(any(test, feature = "native-secrets"))]
                    {
                        self.review_lifetime = None;
                    }
                    self.attached = Some(session.clone());
                }
                self.emit(Update::Renamed(session)).await;
                self.emit(Update::Accepted).await;
            }
            (
                After::Delete {
                    session: target, ..
                },
                CommandResult::Session(session),
            ) => {
                if session.id != target.id || !session.archived {
                    return Err(TuiError::Message(
                        "daemon returned the wrong deleted chat".into(),
                    ));
                }
                self.deleted(session).await?;
            }
            (After::Tree { mutation, draft }, CommandResult::Session(session)) => {
                if matches!(mutation, TreeMutation::Fork(_) | TreeMutation::Clone) {
                    self.chat_flags.chosen(session.id);
                }
                self.deferred_tree = Some((session.id, mutation, draft));
                self.attach(session.id).await?;
            }
            (After::TreeLabel, CommandResult::Node { node, branch }) => {
                self.emit(Update::TreeLabelSaved {
                    node: Box::new(node),
                    branch,
                })
                .await;
                self.refresh_while_editing().await?;
            }
            (After::Submit { .. } | After::RunControl, CommandResult::Run(run)) => {
                self.accept_run(run).await?;
            }
            (
                After::QueueInput {
                    draft, steering, ..
                },
                CommandResult::QueuedInput(input_id),
            ) => {
                // Force a fresh authoritative queue even between goal attempts.
                // It can already have consumed this receipt's input.
                self.input_queue = None;
                self.emit(match steering {
                    Some(branch_id) => Update::SteeringAccepted {
                        images: queued.map(|(_, input)| {
                            QueuedInputPreview::recent_images(
                                input.attachments.iter().map(|file| file.source.clone()),
                            )
                        }).unwrap_or_default(),
                        waiting_for_workspace: matches!(&pending.action, ClientAction::Execute(command)
                            if matches!(command.command, Command::QueueWorkspaceInput { .. })),
                        branch_id,
                        input_id,
                        preview: draft.chars().take(256).collect(),
                    },
                    None => Update::Accepted,
                })
                .await;
                self.refresh_while_editing().await?;
            }
            (After::TakeQueuedInputs, CommandResult::TakenInputs(items))
                if items.iter().all(QueuedInput::complete) =>
            {
                self.emit(Update::RestoredInputs(items)).await;
                self.refresh_while_editing().await?;
            }
            (After::TakeAfterPause { branch_id }, CommandResult::TakenInputs(items))
                if items.iter().all(QueuedInput::complete) =>
            {
                self.emit(Update::RestoredAfterPause { branch_id, items })
                    .await;
                self.refresh_while_editing().await?;
            }
            (After::Directory(step), result) => self.directory_done(*step, result).await?,
            (After::Refresh(refresh), result) => self.refresh_done(*refresh, result).await?,
            (
                After::Move {
                    session_id,
                    environment,
                    cwd,
                    ..
                },
                CommandResult::EnvironmentBound {
                    session,
                    descendants,
                    live_run,
                },
            ) if session.id == session_id
                && session.environment == Some(environment)
                && session.cwd == cwd
                && session.effective_cwd() == cwd
                && descendants.is_empty() =>
            {
                // Re-read project trust and the destination's resources through
                // the same gate as opening this chat from the picker.
                self.directory.moved = Some((session_id, cwd, live_run));
                self.attach(session_id).await?;
            }
            _ => {
                return Err(TuiError::Message(
                    "daemon receipt does not match the requested operation".into(),
                ));
            }
        }
        Ok(false)
    }

    async fn accept_run(&mut self, run: Run) -> Result<(), TuiError> {
        self.viewing_older = false;
        self.branch = None;
        self.run = Some(run.clone());
        self.preview = None;
        self.emit(Update::Run(Some(run))).await;
        self.emit(Update::Accepted).await;
        self.refresh_while_editing().await
    }

    async fn refresh_while_editing(&mut self) -> Result<(), TuiError> {
        let result = Box::pin(self.refresh()).await;
        self.report_refresh(result).await
    }

    // The editor can submit during a poll, while paging history, or as
    // soon as it sees a receipt. A read error must leave that draft alone.
    async fn report_refresh(&mut self, result: Result<(), TuiError>) -> Result<(), TuiError> {
        if let Err(error) = result {
            // Outages are handled by the reconnect loop, which never
            // rejects a draft. A protocol mismatch needs an upgrade.
            if self.is_outage(&error)
                || matches!(&error, TuiError::Runtime(RuntimeError::Remote(remote)) if quip_runtime::refused_as_older(remote))
            {
                return Err(error);
            }
            if !self.connection_failed(&error).await {
                self.emit(Update::Status(error.to_string())).await;
            }
        }
        Ok(())
    }

    async fn session(&mut self, id: SessionId) -> Result<Session, TuiError> {
        match self
            .ask(ClientAction::GetSession { session_id: id })
            .await?
        {
            ServerResult::Session(value) => Ok(value),
            _ => Err(TuiError::Message("unexpected session response".into())),
        }
    }
    async fn branch(&mut self, id: BranchId) -> Result<Branch, TuiError> {
        match self.ask(ClientAction::GetBranch { branch_id: id }).await? {
            ServerResult::Branch(value) => Ok(value),
            _ => Err(TuiError::Message("unexpected branch response".into())),
        }
    }
    async fn history(
        &mut self,
        id: BranchId,
        before: Option<NodeId>,
    ) -> Result<Vec<ConversationNode>, TuiError> {
        match self
            .ask(ClientAction::ReadBranch {
                branch_id: id,
                before,
                limit: window::PAGE,
                compact: true,
            })
            .await?
        {
            ServerResult::Nodes(mut nodes) => {
                nodes.reverse();
                Ok(nodes)
            }
            ServerResult::BranchPage(page) => page
                .into_chronological()
                .ok_or_else(|| TuiError::Message("invalid history page".into())),
            _ => Err(TuiError::Message("unexpected history response".into())),
        }
    }
    async fn active_run(&mut self, session_id: SessionId) -> Result<Option<Run>, TuiError> {
        match self.ask(ClientAction::GetActiveRun { session_id }).await? {
            ServerResult::ActiveRun(run) => Ok(run),
            _ => Err(TuiError::Message("unexpected active-run response".into())),
        }
    }

    async fn attach_agent(&mut self, id: SessionId) -> Result<(), TuiError> {
        // A cancelled directory question leaves the old picker choice in
        // the worker. Even the same root keeps its own model and tools here.
        self.chat_flags.clear_target();
        self.attach(id).await
    }

    async fn attach(&mut self, id: SessionId) -> Result<(), TuiError> {
        // Keep the full bind and setup future out of each command and retry frame.
        let result = Box::pin(self.bind_chat(id)).await;
        self.finish_switch(result).await
    }

    async fn bind_chat(&mut self, id: SessionId) -> Result<(), TuiError> {
        if self.anonymous.is_some_and(|owner| owner != id) {
            return Err(TuiError::Message(
                "Anonymous chats cannot change bindings.".into(),
            ));
        }
        self.link.retry_picker = false;
        self.pending_attach = Some(id);
        let leaving_private = self.private_scope.is_some_and(|scope| scope != id);
        if leaving_private && !self.directory_ready_before_bind(id).await {
            self.pending_attach = None;
            return Ok(());
        }
        // A failed switch must not cost an idle draft its only connection.
        // Try the new binding on a fresh socket and release the owner only
        // when the daemon confirms the requested chat.
        let owner = if leaving_private {
            self.client.take()
        } else {
            None
        };
        // This opt-in belongs to one attempted binding. Even a failed
        // switch or an automatic retry invalidates it.
        #[cfg(any(test, feature = "native-secrets"))]
        let review = {
            drop(self.review_lifetime.take());
            self.review.take()
        };
        let response = self.ask(ClientAction::BindSession { session_id: id }).await;
        let (mut session, ephemeral) = match response {
            Ok(ServerResult::BoundSession { session, ephemeral })
                if session.id == id && !(ephemeral && self.fresh.accepted == Some(id)) =>
            {
                (session, ephemeral)
            }
            Ok(_) => {
                self.client = owner;
                return Err(TuiError::Message("unexpected session binding".into()));
            }
            Err(TuiError::Runtime(RuntimeError::Remote(error)))
                if error.code == ErrorCode::NotFound =>
            {
                self.client = owner;
                let deleted = error.message.starts_with("This chat was deleted.");
                if self.fresh.accepted == Some(id) && !deleted {
                    return Err(error.into());
                }
                self.pending_attach = None;
                if self.fresh.accepted == Some(id) {
                    // The opening draft was consumed at acceptance. A
                    // confirmed deletion ends only the pending bind.
                    self.fresh = Default::default();
                    if let Some(draft) = self.forget_attached() {
                        self.forget_trust(draft).await;
                    }
                    self.forget_trust(id).await;
                    self.emit(Update::FirstTurnDeleted {
                        target: id,
                        message: error.message,
                    })
                    .await;
                    self.link.retry_picker = true;
                    return self.picker().await;
                }
                // A deleted chat's refusal is advice for the user, not a code.
                return Err(if deleted {
                    TuiError::Message(error.message)
                } else {
                    error.into()
                });
            }
            Err(error) => {
                self.client = owner;
                return Err(error);
            }
        };
        // Pin the socket that actually confirmed this chat, before any
        // later lookups could silently reconnect to another process.
        #[cfg(any(test, feature = "native-secrets"))]
        if let Some(reply) = review
            && !ephemeral
            && self.private_scope.is_none()
            && self.anonymous.is_none()
            && let Some(client) = self.client.as_mut()
        {
            if let Some(binding) =
                Box::pin(ReviewBinding::capture(client, &self.paths, &session)).await
            {
                self.review_lifetime = Some(reviewed::Primary::new(&binding));
                let _ = reply.send(binding);
            } else if client.needs_reconnect() {
                // An interrupted capture consumed the stream. Leave pending_attach
                // set for a fresh ordinary bind before the project trust read.
                // The review channel is spent even when that bind succeeds.
                self.client = None;
                return Ok(());
            }
        }
        if self.paths.is_remote() && ephemeral {
            self.client = None;
            self.pending_attach = None;
            return Err(TuiError::Message(
                "Choose a saved remote chat to allow reconnection.".into(),
            ));
        }
        if self.private_scope == Some(id) && !ephemeral {
            self.client = None;
            self.pending_attach = None;
            return Err(TuiError::Message("ephemeral session is unavailable".into()));
        }
        if !ephemeral
            && !leaving_private
            && self.fresh.accepted != Some(id)
            && !self.directory_ready(&mut session).await
        {
            self.pending_attach = None;
            return Ok(());
        }
        self.private_scope = ephemeral.then_some(id);
        self.opened = self
            .opened
            .filter(|(owner, _)| Some(*owner) == self.private_scope);
        // Before the chat is shown, so its first chat model state already
        // has the flags' model and level. They stay until the chat is shown:
        // a bind that fails first applies them again when it is retried.
        let flags_error = match self
            .chat_flags
            .application(&session)
            .filter(|_| self.fresh.accepted != Some(id))
        {
            Some(application) => match self.apply_chat_flags(id, application).await {
                Ok(()) => None,
                // Shown without the flags' tool selection, the chat could
                // run with tools they exclude. So it waits, and the bind is
                // tried again, as after a failed bind, with the reason in
                // the status meanwhile.
                Err(chat_flags::FlagsFailure::Tools(error)) => {
                    self.chat_flags.tools_failed(id, Instant::now());
                    return Err(error);
                }
                Err(chat_flags::FlagsFailure::Later(error)) => Some((application, error)),
            },
            None => None,
        };
        // `--approve` and `--no-approve` apply once to each chat the client
        // opens, before its trust is read.
        let mut verified = None;
        let setup_error = match self.trust.approve_for(id) {
            Some(false) if ephemeral && self.fresh.previous.is_some() => {
                verified = Some(self.disable_moved_project(id).await?);
                self.trust.flags_applied(id);
                None
            }
            Some(trusted) => {
                let applied = self.apply_trust_flags(id, trusted).await;
                if applied.is_ok() {
                    self.trust.flags_applied(id);
                }
                applied.err()
            }
            None => None,
        };
        let held = trust::Held {
            session,
            ephemeral,
            flags_error,
            setup_error,
        };
        let Some((held, view)) = self.trust_gate(held, verified).await else {
            return Ok(());
        };
        self.finish_attach(held, view, None).await
    }

    /// Shows a bound chat whose trust step passed: its history, then its
    /// models, resources and extension commands, then the deferred tree
    /// change and launch prompt. `view` gives the chat's trust warnings,
    /// and `status` follows them.
    async fn finish_attach(
        &mut self,
        held: trust::Held,
        view: Option<ProjectTrustView>,
        status: Option<String>,
    ) -> Result<(), TuiError> {
        let trust::Held {
            session,
            ephemeral,
            flags_error,
            setup_error,
        } = held;
        let id = session.id;
        let branch = self.branch(session.active_branch).await?;
        let nodes = self.history(branch.id, None).await?;
        let unfinished = self.active_run(id).await?;
        // A lost card read must retry the bind with the same accepted
        // objective. The queue receipt alone cannot identify the live slot.
        let queued_card = if self.fresh.goal.as_ref().is_some_and(|goal| {
            goal.session_id == id && matches!(goal.command, GoalUserCommand::Queue { .. })
        }) {
            match self
                .ask(ClientAction::GetGoalCard { session_id: id })
                .await?
            {
                ServerResult::GoalCard(card) => Some(card),
                _ => {
                    return Err(TuiError::Message(
                        "Waiting for the saved goal status.".into(),
                    ));
                }
            }
        } else {
            None
        };
        let moved_from = self.fresh.previous.take().map(|previous| previous.id);
        self.leave_extension_command(Some(id));
        self.leave_mcp(Some(id));
        self.attached = Some(session.clone());
        self.branch = Some(branch.clone());
        self.shell = None;
        self.run = None;
        self.goal_card = None;
        self.agent_card = None;
        self.mailbox = None;
        self.preview = None;
        self.viewing_older = false;
        self.show_run(unfinished.as_ref(), session.active_branch)
            .await;
        let summaries = self.summaries_for(id, &nodes).await;
        let names = self.names_for(&session, &nodes).await;
        self.pending_attach = None;
        let warnings = self.chat_flags.shown(id);
        // The launch has its chat now, and the command line's prompt is this
        // chat's or no chat's: one meant for another was not shown.
        self.launch_prompt = None;
        let mut prompt = self
            .deferred_prompt
            .take()
            .filter(|(owner, _)| *owner == id)
            .map(|(_, prompt)| prompt);
        let offer_draft = !ephemeral && session.parent_id.is_none() && prompt.is_none();
        // A refusal of the flags is shown with the chat, which then keeps
        // whatever the user decides after it.
        self.trust.flags_applied(id);
        self.report = totals::Report::default();
        self.totals = totals::Totals::default();
        self.checkout = None;
        self.update_totals(&branch, &nodes).await;
        let shown = window::Shown::new(branch.id, nodes.clone());
        let first_shell = self
            .fresh
            .shell
            .take()
            .filter(|shell| shell.record.request.session_id == id);
        let first_goal = self
            .fresh
            .goal
            .take()
            .filter(|request| request.session_id == id);
        let ready = flags_error.is_none()
            && setup_error.is_none()
            && unfinished.is_none()
            && branch.head.is_none()
            && session.parent_id.is_none();
        if self.fresh.id == Some(id) && ephemeral {
            let ready = ready && view.as_ref().is_some_and(trust::checked_for_send);
            self.emit(Update::Fresh {
                id,
                moved_from,
                ready,
            })
            .await;
        } else {
            self.fresh = Default::default();
        }
        self.emit(Update::Attached {
            ephemeral,
            session: Box::new(session.clone()),
            branch,
            nodes,
            run: self.run.clone(),
            summaries,
            names,
        })
        .await;
        self.window.keep(window::Change::Replace(shown));
        if let Some(first_shell) = first_shell {
            self.accept_first_shell(first_shell).await?;
        }
        if let Some(request) = first_goal {
            let started = if let Some(goal) = queued_card {
                let started = goals::promoted(&request, goal.as_ref());
                self.goal_card = Some(goal.clone());
                self.emit(Update::GoalCard {
                    session_id: id,
                    goal,
                })
                .await;
                started
            } else {
                Some(GoalId(request.id.0))
            };
            if let Some(goal_id) = started {
                self.emit(Update::GoalStarted(id, goal_id)).await;
            }
            self.emit(Update::GoalNotice(goals::goal_receipt(
                &request,
                started.is_some(),
            )))
            .await;
        }
        // Read the owner of an unfinished turn before slower resource
        // discovery and before advising how to resume a launch prompt.
        if unfinished.is_some() {
            self.refresh_goal_card(id).await;
        }
        self.directory_shown(&session).await;
        if !ephemeral
            && !self.paths.is_remote()
            && let Some(warning) = environment::attach_warning(&self.paths.state, &session)
        {
            self.emit(Update::Status(warning.into())).await;
        }
        // After the restored history and before any launch prompt is sent,
        // with the error of a later step when one failed.
        for warning in warnings {
            self.emit(Update::Warning(warning)).await;
        }
        if let Some((application, error)) = flags_error {
            // As upstream does, the launch message goes only to the model the flags
            // chose. When they did not apply, it waits in the editor.
            match prompt.take() {
                Some(prompt) => self.return_launch_prompt(id, prompt, error).await,
                None if application.launch => self.error(error, None).await,
                // A later chat stays open with the flags that did apply,
                // and the error line says which did not, once for the chat.
                None => {
                    // While the daemon is away, the service's state, as
                    // the other requests the user made show it.
                    let message = self.said(&error).await;
                    if self.chat_flags.unreported_error(id, &message) {
                        self.emit(Update::ChatFlagsFailed(message)).await;
                    }
                }
            }
        }
        if let Some(error) = setup_error {
            // A chat whose trust flag did not apply keeps the launch message
            // in the editor, as for the other flags.
            match prompt.take() {
                Some(prompt) => self.return_launch_prompt(id, prompt, error).await,
                None => self.error(error, None).await,
            }
        }
        if let Some(view) = view {
            self.emit(Update::Trust {
                view: Box::new(view),
                read: trust::Read::Attached,
            })
            .await;
        }
        if let Some(status) = status {
            self.emit(Update::Status(status)).await;
        }
        self.chat_model_state = None;
        self.chat_models(id, None, false).await;
        self.read_resources(id).await;
        self.list_extension_commands(id, false);
        self.mcp_attached(id);
        self.input_queue = None;
        if let Err(error) = self
            .refresh_input_queue(session.id, session.active_branch)
            .await
        {
            if let Some(prompt) = prompt {
                self.return_launch_prompt(id, prompt, error).await;
                return Ok(());
            }
            // Attached already opened the editor. The next poll can
            // retry the queue read without rejecting new input.
            self.report_refresh(Err(error)).await?;
        }
        if offer_draft {
            self.restore_queued_draft(&session).await;
        }
        self.refresh_agent_card(&session).await;
        self.goal_refresh = Some(Instant::now());
        if self
            .deferred_tree
            .as_ref()
            .is_some_and(|(session_id, ..)| *session_id == id)
            && let Some((session_id, mutation, draft)) = self.deferred_tree.take()
        {
            self.emit(Update::TreeApplied {
                session_id,
                mutation,
                draft,
            })
            .await;
        }
        if let Some(prompt) = prompt {
            self.stage_launch_prompt(id, &prompt).await;
            self.send_launch_prompt(session, prompt, unfinished).await?;
        }
        quip_runtime::perf_trace::mark("attach_done");
        Ok(())
    }

    /// Keeps a launch prompt's CLI prefix and attachments, so a refusal that
    /// returns its text to the editor returns them too.
    async fn stage_launch_prompt(&mut self, id: SessionId, prompt: &UserPrompt) {
        let prefix = prompt.input_prefix();
        self.launch_prefix = (!prefix.is_empty() && !crate::terminal::markers::marked(prefix))
            .then(|| (id, prefix.to_owned()));
        if !prompt.attachments.is_empty() {
            self.emit(Update::SubmittingAttachments(
                id,
                prompt.attachments.clone(),
            ))
            .await;
        }
    }

    /// Reads the attached chat's unfinished run, which the client shows
    /// when it is on the active branch, and returns it on whichever branch:
    /// the daemon allows one per chat.
    async fn refresh_runs(&mut self) -> Result<Option<Run>, TuiError> {
        let Some(session) = &self.attached else {
            return Ok(None);
        };
        let id = session.id;
        let branch_id = session.active_branch;
        let run = self.active_run(id).await?;
        self.show_run(run.as_ref(), branch_id).await;
        Ok(run)
    }

    async fn show_run(&mut self, run: Option<&Run>, branch_id: BranchId) {
        if run.is_some_and(|run| run.branch_id != branch_id) {
            self.emit(Update::Status(OTHER_BRANCH_RUN.into())).await;
        }
        self.run = run.filter(|run| run.branch_id == branch_id).cloned();
    }

    /// Refresh the run and collect any final notices before publishing
    /// its new state, both on a regular poll and after a goal stop.
    async fn refresh_run_changes(&mut self) -> Result<Option<Run>, TuiError> {
        let previous_run = self.run.clone();
        self.refresh_runs().await?;
        // A run that was running at the last poll and has ended since may
        // have carried a one-time provider notice in a preview this client
        // never fetched, as a chat's first turn can end within one poll;
        // the daemon counts a notice as shown only once a client has it.
        // They go out before the history that holds the run's reply, so they
        // sit above it, as a running turn's notices do.
        if let Some(ended) = previous_run.as_ref().filter(|previous| {
            matches!(previous.state, RunState::Running | RunState::Waiting)
                && self.run.as_ref().is_none_or(|run| {
                    run.id != previous.id
                        || !matches!(run.state, RunState::Running | RunState::Waiting)
                })
        }) && let Ok(ServerResult::TurnPreview(Some(preview))) = self
            .ask(ClientAction::GetTurnPreview {
                run_id: ended.id,
                after: None,
            })
            .await
            && !preview.notices.is_empty()
        {
            self.emit(Update::EndedRunNotices {
                lease: preview.lease,
                notices: preview.notices,
            })
            .await;
        }
        Ok(previous_run)
    }

    /// Report a delete. Only leaving the attached chat reloads the picker; a
    /// picker row delete keeps the open picker's query, scope, and selection.
    async fn deleted(&mut self, session: Session) -> Result<(), TuiError> {
        let attached = self
            .attached
            .as_ref()
            .is_some_and(|current| current.id == session.id || current.root_id == session.id);
        if attached && let Some(id) = self.forget_attached() {
            self.forget_trust(id).await;
        }
        self.emit(Update::Deleted(session)).await;
        if attached {
            self.picker().await
        } else {
            Ok(())
        }
    }

    /// Drop every per-chat cache after the attached chat was deleted, and
    /// return the chat's id. An ephemeral chat also releases its private
    /// connection scope.
    fn forget_attached(&mut self) -> Option<SessionId> {
        #[cfg(any(test, feature = "native-secrets"))]
        {
            self.review_lifetime = None;
        }
        let session = self.attached.take()?;
        self.link.lost_receipt = None;
        let id = session.id;
        self.leave_extension_command(None);
        self.leave_mcp(None);
        self.branch = None;
        self.run = None;
        self.goal_card = None;
        self.agent_card = None;
        self.mailbox = None;
        self.goal_refresh = None;
        self.chat_model_state = None;
        self.retry_model_read = false;
        self.preview = None;
        self.input_queue = None;
        self.shell = None;
        self.viewing_older = false;
        self.tool_summaries.forget();
        self.patches.forget();
        self.report = totals::Report::default();
        self.totals = totals::Totals::default();
        self.checkout = None;
        self.agent_names.forget();
        self.window.forget();
        if self.pending_attach == Some(id) {
            self.pending_attach = None;
        }
        if self
            .deferred_prompt
            .as_ref()
            .is_some_and(|(owner, _)| *owner == id)
        {
            self.deferred_prompt = None;
        }
        if self
            .launch_prefix
            .as_ref()
            .is_some_and(|(owner, _)| *owner == id)
        {
            self.launch_prefix = None;
        }
        if self
            .deferred_tree
            .as_ref()
            .is_some_and(|(owner, ..)| *owner == id)
        {
            self.deferred_tree = None;
        }
        if self.private_scope == Some(id) {
            self.private_scope = None;
            self.opened = None;
            self.client = None;
        }
        Some(id)
    }

    async fn refresh(&mut self) -> Result<(), TuiError> {
        if self.link.retry_picker {
            if let Some(error) = self.link.hold() {
                return Err(error);
            }
            return self.picker().await;
        }
        // An attach waiting at the trust question shows nothing yet.
        if self.trust.holds_attach() {
            return self.poll_trust().await;
        }
        if let Some(id) = self.pending_attach {
            return self.attach(id).await;
        }
        let Some(session) = &self.attached else {
            return Ok(());
        };
        // The foreground terminal can receive a start receipt on a
        // separate socket. Keep this fact across an attachment change.
        #[cfg(any(test, feature = "native-secrets"))]
        let reviewed = self.review_lifetime.is_some();
        let session = self.refresh_session(session.id).await?;
        #[cfg(any(test, feature = "native-secrets"))]
        if self.attached.as_ref().is_some_and(|old| {
            old.id != session.id
                || old.root_id != session.root_id
                || old.parent_id != session.parent_id
                || old.active_branch != session.active_branch
                || old.metadata_revision != session.metadata_revision
                || old.environment_revision() != session.environment_revision()
        }) {
            self.review_lifetime = None;
        }
        if session.archived {
            // Another client deleted this chat; leave it like a local delete.
            // The client drops an open import question, so closing the
            // transfer connection discards any file it staged.
            self.staged_import = None;
            if let Some(id) = self.forget_attached() {
                self.forget_trust(id).await;
            }
            self.emit(Update::Session(session)).await;
            return self.picker().await;
        }
        if self
            .attached
            .as_ref()
            .is_some_and(|old| old.active_branch != session.active_branch)
        {
            self.run = None;
            self.preview = None;
            self.branch = None;
            self.viewing_older = false;
        }
        if self.attached.as_ref() != Some(&session) {
            self.attached = Some(session.clone());
            self.emit(Update::Session(session.clone())).await;
        }
        // The history and branch updates wait for the ended run's notices
        // below; a failure before them leaves the branch to fetch again.
        let mut history = Vec::new();
        let mut fresh = None;
        let mut shown = None;
        let branch = self.branch(session.active_branch).await?;
        #[cfg(any(test, feature = "native-secrets"))]
        let mut branch = branch;
        if self
            .branch
            .as_ref()
            .map(|old| (old.id, old.context_revision))
            != Some((branch.id, branch.context_revision))
        {
            if !self.viewing_older {
                let (nodes, change) = self.newest_page(branch.id).await?;
                // ReadBranch and ReadBranchAfter use the current head. A
                // fast answer may have committed since GetBranch. Never
                // offer another approval against a revision older than
                // what the user sees. Check once, then defer without
                // advancing the page or run if the head is still moving.
                #[cfg(any(test, feature = "native-secrets"))]
                if reviewed {
                    let head = nodes.last().map(|node| node.id);
                    if head != branch.head {
                        let latest = self.branch(branch.id).await?;
                        if latest.head != head
                            || latest.id != branch.id
                            || latest.session_id != session.id
                            || latest.context_revision <= branch.context_revision
                        {
                            return Ok(());
                        }
                        branch = latest;
                    }
                }
                let summaries = self.summaries_for(session.id, &nodes).await;
                let names = self.names_for(&session, &nodes).await;
                history.push(Update::History {
                    branch: branch.clone(),
                    nodes,
                    older: false,
                    summaries,
                    names,
                });
                shown = Some(change);
            }
            history.push(Update::Branch(branch.clone()));
            fresh = Some(branch);
        }
        let previous_run = self.refresh_run_changes().await?;
        // Even an internally consistent page can predate the commit that
        // ended a reviewed run. Before publishing idle, require the same
        // branch after sampling the run. Leave the page and run pending
        // for the next poll if they moved or the read failed.
        #[cfg(any(test, feature = "native-secrets"))]
        if reviewed && self.run.is_none() && (previous_run.is_some() || fresh.is_some()) {
            let latest = self.branch(session.active_branch).await;
            if latest.is_err() || latest.as_ref().ok() != fresh.as_ref().or(self.branch.as_ref()) {
                self.run = previous_run;
                return latest.map(|_| ());
            }
        }
        // A turn that just stopped can have paused or blocked a goal.
        // Don't keep routing Enter by a running card until the next poll.
        if self.run != previous_run
            && matches!(&self.goal_card, Some(Some(card)) if !card.status.is_terminal())
            && self.run.as_ref().is_none_or(|run| {
                run.pause_requested || !matches!(run.state, RunState::Running | RunState::Waiting)
            })
        {
            self.refresh_goal_card(session.id).await;
        }
        for update in history {
            // Only advance the count once the matching page can be shown.
            if let Update::History { branch, nodes, .. } = &update {
                self.update_totals(branch, nodes).await;
            }
            self.emit(update).await;
        }
        if let Some(change) = shown {
            self.window.keep(change);
        }
        let publish_run = self.run != previous_run;
        // A reviewed turn can finish between polls. The editor saw the
        // receipt and shows it running even if both polls returned idle.
        // Publish the authoritative idle state after the new history.
        #[cfg(any(test, feature = "native-secrets"))]
        let publish_run = publish_run || (reviewed && fresh.is_some() && self.run.is_none());
        if let Some(branch) = fresh {
            self.branch = Some(branch);
        }
        self.retry_idle_totals(session.id, session.active_branch)
            .await;
        if publish_run {
            self.emit(Update::Run(self.run.clone())).await;
        }
        if self.run.is_some()
            || previous_run.is_some()
            // A second terminal can queue while a goal is idle or a
            // shared child owns the directory. Reuse the slower poll.
            || (self.goal_refresh.is_some_and(|at| Instant::now() >= at)
                && (matches!(&self.goal_card, Some(Some(card)) if !card.status.is_terminal())
                    || (session.parent_id.is_none()
                        && self.mailbox.as_ref().is_some_and(|mail| !mail.active_agents.is_empty()))))
            || self
                .input_queue
                .as_ref()
                .is_none_or(|(branch, items)| *branch != session.active_branch || !items.is_empty())
        {
            self.refresh_input_queue(session.id, session.active_branch)
                .await?;
        }
        if let Some(run) = &self.run
            && matches!(run.state, RunState::Running | RunState::Waiting)
        {
            let run_id = run.id;
            if let ServerResult::TurnPreview(Some(preview)) = self
                .ask(ClientAction::GetTurnPreview {
                    run_id,
                    after: self.preview.clone(),
                })
                .await?
            {
                self.preview = Some(PreviewCursor {
                    stream_id: preview.stream_id.clone(),
                    revision: preview.revision,
                });
                self.gpu_wait.phase = Some(preview.phase);
                self.emit(Update::Preview(preview)).await;
            }
        } else {
            self.gpu_wait.phase = None;
        }
        self.refresh_gpu_wait().await;
        self.retry_summaries().await;
        self.refresh_mailbox(session.id).await;
        // `/reload`'s question reads the folder again while it waits.
        self.poll_trust().await?;
        if self.goal_refresh.is_some_and(|at| Instant::now() >= at) {
            self.refresh_goal_card(session.id).await;
            self.refresh_agent_card(&session).await;
            if self.chat_model_state.is_some() || self.retry_model_read {
                self.chat_models(session.id, None, true).await;
            }
        }
        Ok(())
    }

    /// While the run waits for its model, ask a managed llama.cpp engine
    /// whether the model dispatch waits for the GPU. A daemon that cannot
    /// say, such as one from before the GPU wait, shows nothing, and one that
    /// does not answer within two seconds is asked again at the next poll.
    async fn refresh_gpu_wait(&mut self) {
        let message = if self.gpu_wait.phase == Some(TurnPhase::WaitingForModel) {
            if self
                .gpu_wait
                .checked
                .is_some_and(|at| at.elapsed() < GPU_WAIT_POLL)
                || self
                    .gpu_wait
                    .backend
                    .is_some_and(|backend| backend != EngineBackend::LlamaCpp)
            {
                return;
            }
            self.gpu_wait.checked = Some(Instant::now());
            // Engine status needs no chat binding. Cancelling a slow read
            // on the anonymous owner socket would destroy the chat.
            let anonymous = self.anonymous.is_some();
            let status = async {
                let action = ClientAction::Engine(EngineCommand::Status);
                if anonymous {
                    let mut reader = connect(&self.paths).await?;
                    exchange(&mut reader, action).await
                } else {
                    self.ask(action).await
                }
            };
            match tokio::time::timeout(GPU_WAIT_TIMEOUT, status).await {
                Ok(Ok(ServerResult::Engine(status))) => {
                    self.gpu_wait.backend = Some(status.backend);
                    status.gpu_wait
                }
                Ok(_) => None,
                Err(_) => {
                    // The reply may still arrive on the polled connection.
                    if !anonymous {
                        self.client = None;
                    }
                    None
                }
            }
        } else {
            self.gpu_wait.checked = None;
            None
        };
        if message != self.gpu_wait.message {
            self.gpu_wait.message = message.clone();
            self.emit(Update::GpuWait(message)).await;
        }
    }

    /// Only on attach. A missing capability or a race leaves the item
    /// safely in the queue for the usual edit shortcut.
    async fn restore_queued_draft(&mut self, session: &Session) {
        let Some((branch_id, items)) = &self.input_queue else {
            return;
        };
        let [item] = items.as_slice() else { return };
        let Some(input_id) = item.id else { return };
        if *branch_id != session.active_branch
            || item.reply_during_tool.is_some()
            || item.goal_id.is_some()
            || self
                .run
                .as_ref()
                .is_some_and(|run| matches!(run.state, RunState::Running | RunState::Waiting))
        {
            return;
        }
        let branch_id = *branch_id;
        if self.goal_card.is_none() {
            self.refresh_goal_card(session.id).await;
        }
        let Some(Some(GoalCard {
            id: Some(goal_id),
            status: GoalStatusKind::Blocked,
            ..
        })) = &self.goal_card
        else {
            return;
        };
        let draft = QueuedDraftId {
            goal_id: *goal_id,
            input_id,
        };
        if let Ok(input) = self.read_queued_draft(session.id, branch_id, draft).await {
            self.emit(Update::QueuedDraft {
                session_id: session.id,
                branch_id,
                draft,
                input: Box::new(input),
            })
            .await;
        }
    }

    /// Read the exact saved item on attach and again before building a
    /// submission. BeginTurn checks the selection once more at commit.
    async fn read_queued_draft(
        &mut self,
        session_id: SessionId,
        branch_id: BranchId,
        draft: QueuedDraftId,
    ) -> Result<QueuedInput, TuiError> {
        let stale = || {
            TuiError::Message(
                "The queued message or its goal changed. Review the draft before sending.".into(),
            )
        };
        if self.private_scope.is_some()
            || self.attached.as_ref().is_none_or(|chat| {
                chat.id != session_id || chat.active_branch != branch_id || chat.parent_id.is_some()
            })
        {
            return Err(stale());
        }
        match self
            .ask(ClientAction::GetQueuedDraft {
                session_id,
                branch_id,
                draft,
            })
            .await?
        {
            ServerResult::QueuedDraft(Some(input))
                if input.id == draft.input_id && input.complete() =>
            {
                Ok(input)
            }
            _ => Err(stale()),
        }
    }

    async fn refresh_input_queue(
        &mut self,
        session_id: SessionId,
        branch_id: BranchId,
    ) -> Result<(), TuiError> {
        let ServerResult::QueuedInputs(items) = self
            .ask(ClientAction::GetQueuedInputs {
                session_id,
                branch_id,
            })
            .await?
        else {
            return Err(TuiError::Message("unexpected input queue response".into()));
        };
        if self
            .input_queue
            .as_ref()
            .is_none_or(|(branch, saved)| *branch != branch_id || saved != &items)
        {
            self.input_queue = Some((branch_id, items.clone()));
            self.emit(Update::InputQueue { branch_id, items }).await;
        }
        Ok(())
    }

    async fn sessions(&mut self, before: Option<SessionCursor>) -> Result<Vec<Session>, TuiError> {
        match self
            .ask(ClientAction::ListSessionPage { before, limit: 100 })
            .await?
        {
            ServerResult::Sessions(value) => Ok(value),
            _ => Err(TuiError::Message("unexpected sessions response".into())),
        }
    }
    /// Opens the most recent root chat in `cwd`, or creates one there, with
    /// the launch prompt.
    async fn continue_at(&mut self, cwd: PathBuf) -> Result<(), TuiError> {
        let cwd = std::fs::canonicalize(cwd)?;
        let Some(id) = self.latest_session_at(&cwd).await? else {
            let prompt = self.launch_prompt.take();
            return self.handle(Action::New { cwd, prompt }).await;
        };
        self.deferred_prompt = self.launch_prompt.take().map(|prompt| (id, prompt));
        self.attach(id).await
    }
}

#[cfg(test)]
#[path = "network_tests.rs"]
mod tests;
