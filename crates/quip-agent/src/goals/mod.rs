//! Deterministic goal transitions. The runtime commits the returned event and
//! updated record in the same transaction as the run claim or settlement.
//! The authority of a command and the evidence used to settle it come from
//! the runtime, never the text of a model response.

mod completion;
mod controller;
mod progress;

use quip_types::{
    CommandId, GoalId, JobId, MailId, Revision, RunLease, SessionId, TimestampMs, ToolInvocationId,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub use completion::*;
pub use progress::*;

macro_rules! scoped_id {
    ($($name:ident),+ $(,)?) => {$(
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        // JSON object keys and standalone IDs have one representation, even
        // inside an enum that buffers its fields before deserializing them.
        #[serde(try_from = "String", into = "String")]
        pub struct $name(pub u64);

        impl TryFrom<String> for $name {
            type Error = std::num::ParseIntError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                value.parse().map(Self)
            }
        }

        impl From<$name> for String {
            fn from(id: $name) -> Self {
                id.0.to_string()
            }
        }
    )+};
}

scoped_id!(ArtifactId, CriterionId, CheckId, EvidenceId, WorkItemId);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Digest(pub [u8; 32]);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum GoalOwner {
    Root {
        session: SessionId,
    },
    Delegated {
        session: SessionId,
        parent: SessionId,
    },
}

/// Authorization is derived from the registered session and command entry
/// point. This is intentionally not a wire command field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Authority {
    User,
    Parent(SessionId),
    Controller,
    Agent,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum WaitReason {
    /// The current attempt registered a one-shot wake in the journal.
    Timer,
    Child {
        session: SessionId,
    },
    AgentAnswer {
        correlation_id: MailId,
    },
    UserAnswer {
        question: DependencyId,
    },
    ModelQueue,
    EngineDisabled,
    Backoff {
        until: TimestampMs,
    },
    /// A background command the attempt's `bash` call detached into still
    /// runs; its exit mail readies the item.
    Job {
        job: JobId,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum BlockReason {
    UserAnswer {
        question: DependencyId,
    },
    Permission {
        permission: String,
        next_action: String,
    },
    UncertainEffect {
        invocation: ToolInvocationId,
    },
    Dependency {
        dependency: DependencyId,
        detail: String,
        next_action: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum WorkAvailability {
    Ready,
    Waiting { reason: WaitReason },
    Blocked { reason: BlockReason },
    Finished,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseReason {
    UserRequested,
    TurnAborted,
    RuntimeStopped,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum GoalBlock {
    Work {
        item: WorkItemId,
        reason: BlockReason,
    },
    NoProgress {
        item: WorkItemId,
    },
    MissingCompletionEvidence,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum GoalStatus {
    Running,
    Waiting {
        item: WorkItemId,
        reason: WaitReason,
    },
    Paused {
        reason: PauseReason,
    },
    Blocked {
        block: GoalBlock,
    },
    Complete,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum WorkReset {
    Progress { delta: ProgressDelta },
    CriteriaEdited { from: Revision, to: Revision },
    UserRecovery,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkRetry {
    consecutive_unchanged: u8,
    eligible_at: Option<TimestampMs>,
    /// Progress resets the unchanged-attempt counter independently of
    /// the provider's deadline. Old goal snapshots have no such deadline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry_not_before: Option<TimestampMs>,
    last_reset: Option<WorkReset>,
    /// Consecutive mail-started attempts without progress.
    #[serde(default, skip_serializing_if = "is_zero")]
    mail_unchanged: u8,
    /// The model failure that ended the latest attempt without progress, at
    /// most [`MAX_RETRY_ERROR_BYTES`](quip_types::MAX_RETRY_ERROR_BYTES).
    /// An older Quip ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_failure: Option<String>,
}

fn is_zero(value: &u8) -> bool {
    *value == 0
}

impl WorkRetry {
    pub fn consecutive_unchanged(&self) -> u8 {
        self.consecutive_unchanged
    }

    pub fn eligible_at(&self) -> Option<TimestampMs> {
        if self.exhausted() {
            None
        } else {
            self.eligible_at.max(self.retry_not_before)
        }
    }

    pub fn exhausted(&self) -> bool {
        self.consecutive_unchanged >= 3
    }

    pub fn last_reset(&self) -> Option<&WorkReset> {
        self.last_reset.as_ref()
    }

    /// Consecutive mail-started attempts without progress.
    pub fn mail_unchanged(&self) -> u8 {
        self.mail_unchanged
    }

    /// The model failure that ended the latest attempt without progress, or
    /// `None` when that attempt ended without one.
    pub fn last_failure(&self) -> Option<&str> {
        self.last_failure.as_deref()
    }

    fn reset(&mut self, reason: WorkReset) {
        *self = Self {
            retry_not_before: self.retry_not_before,
            last_reset: Some(reason),
            ..Self::default()
        };
    }

    /// An attempt without progress, which `failure` ended when it was a
    /// model failure. A mail-started one is charged only from the fourth
    /// such attempt in a row; any other attempt ends that run. Either way
    /// the record keeps what ended it.
    fn unchanged_attempt(&mut self, mail: bool, failure: Option<&str>, now: TimestampMs) {
        self.last_failure = failure.map(quip_types::bound_retry_error);
        if mail {
            self.mail_unchanged = self.mail_unchanged.saturating_add(1);
            if self.mail_unchanged < 4 {
                return;
            }
        } else {
            self.mail_unchanged = 0;
        }
        self.unchanged(now);
    }

    fn unchanged(&mut self, now: TimestampMs) {
        self.consecutive_unchanged = self.consecutive_unchanged.saturating_add(1).min(3);
        self.eligible_at = match self.consecutive_unchanged {
            1 => Some(now.saturating_add(1_000)),
            2 => Some(now.saturating_add(5_000)),
            _ => None,
        };
    }
}

/// The key is assigned by the controller to a recorded action. Changing its
/// display label or presenting the same action again does not mint fresh work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkRegistration {
    pub key: Digest,
    pub label: String,
    pub progress: ProgressSnapshot,
    pub availability: WorkAvailability,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkItem {
    pub id: WorkItemId,
    pub key: Digest,
    pub label: String,
    pub progress: ProgressSnapshot,
    pub availability: WorkAvailability,
    pub retry: WorkRetry,
    /// Input woke the parent before this required child had finished.
    /// The wait came from a completion check, so no tool owns it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interrupted_child: Option<SessionId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptStart {
    pub item: WorkItemId,
    pub lease: RunLease,
    pub criteria_revision: Revision,
    pub started_at: TimestampMs,
    pub progress: ProgressSnapshot,
    pub fingerprint: Digest,
    /// Mail started the attempt.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mail: bool,
}

/// An assessment made against freshly read controller records. Pending
/// actionable mail and controller-owned work items defeat a blocked proposal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockAssessment {
    pub confirmed_blocker: Option<BlockReason>,
    pub actionable_updates: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttemptDirective {
    Continue,
    /// The attempt's model request failed with a transient error after any
    /// retries the policy allowed. It settles as [`Self::Continue`], so it
    /// counts as an attempt without progress unless progress was made, and
    /// the item keeps `error` as its last failure. Never persisted.
    TransientFailure {
        error: String,
        retry_not_before: Option<TimestampMs>,
        /// Work already in flight takes priority over charging a failure.
        pending: Option<WaitReason>,
    },
    Wait(WaitReason),
    ObserveBlocked(BlockReason),
    ProposeBlocked {
        reason: BlockReason,
        assessment: BlockAssessment,
    },
    ProposeCompletion {
        proposal: CompletionProposal,
        context: CompletionContext,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum AttemptVerdict {
    Continue,
    Waiting { reason: WaitReason },
    Blocked { reason: BlockReason },
    BlockProposalRejected { reason: BlockRejection },
    CompletionRejected { detail: String },
    Complete { record: CompletionRecord },
    Halted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockRejection {
    Unconfirmed,
    ActionableUpdate,
    IndependentWork,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptSettlement {
    pub start: AttemptStart,
    pub settled_at: TimestampMs,
    pub progress: ProgressSnapshot,
    pub fingerprint: Digest,
    pub delta: ProgressDelta,
    pub retry: WorkRetry,
    pub verdict: AttemptVerdict,
}

/// Driver-only commands, after command receipts and source-specific access
/// checks. The intent of an assistant statement never becomes authority here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GoalCommand {
    Edit {
        objective: String,
        criteria: GoalCriteria,
    },
    Register(WorkRegistration),
    Rename {
        item: WorkItemId,
        label: String,
    },
    TrackArtifacts {
        item: WorkItemId,
        artifacts: BTreeMap<ArtifactId, Option<Digest>>,
    },
    Observe {
        item: WorkItemId,
        progress: ProgressSnapshot,
        availability: WorkAvailability,
    },
    /// Take input during a completion check's child wait. The runtime
    /// rechecks the child at settlement, including after a restart.
    WakeDuringChildWait {
        item: WorkItemId,
    },
    /// The runtime must look up the durable reconciliation receipt for this
    /// exact invocation before applying this command.
    ReconcileEffect {
        item: WorkItemId,
        invocation: ToolInvocationId,
        receipt: CommandId,
        availability: WorkAvailability,
    },
    Claim {
        item: WorkItemId,
        lease: RunLease,
        /// Mail started this attempt: it is not charged as a no-progress
        /// attempt until the fourth such attempt in a row.
        mail: bool,
    },
    Settle {
        lease: RunLease,
        progress: ProgressSnapshot,
        directive: AttemptDirective,
    },
    Pause(PauseReason),
    Resume {
        retry_item: Option<WorkItemId>,
    },
    Cancel,
    Reopen,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum GoalEvent {
    Edited {
        objective: String,
        criteria: GoalCriteria,
    },
    WorkRegistered {
        item: WorkItem,
    },
    WorkRenamed {
        item: WorkItemId,
        label: String,
    },
    ArtifactsTracked {
        item: WorkItemId,
        artifacts: BTreeMap<ArtifactId, Option<Digest>>,
    },
    WorkObserved {
        item: WorkItemId,
        progress: ProgressSnapshot,
        availability: WorkAvailability,
        delta: ProgressDelta,
    },
    EffectReconciled {
        item: WorkItemId,
        invocation: ToolInvocationId,
        receipt: CommandId,
        availability: WorkAvailability,
    },
    AttemptStarted {
        attempt: AttemptStart,
    },
    AttemptSettled {
        settlement: Box<AttemptSettlement>,
    },
    Paused {
        reason: PauseReason,
    },
    Resumed {
        retry_item: Option<WorkItemId>,
    },
    Cancelled,
    Reopened {
        reset_items: Vec<WorkItemId>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoalTransition {
    pub revision: Revision,
    pub status: GoalStatus,
    pub event: GoalEvent,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
enum Halt {
    Paused { reason: PauseReason },
    Complete { record: CompletionRecord },
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Goal {
    id: GoalId,
    owner: GoalOwner,
    objective: String,
    criteria: GoalCriteria,
    revision: Revision,
    next_item: u64,
    work: BTreeMap<WorkItemId, WorkItem>,
    attempt: Option<AttemptStart>,
    halt: Option<Halt>,
}

#[derive(Debug, thiserror::Error)]
pub enum GoalError {
    #[error("goal command is not authorized")]
    Unauthorized,
    #[error("goal revision changed (current {actual}, expected {expected})")]
    StaleRevision {
        expected: Revision,
        actual: Revision,
    },
    #[error("criteria revision must be {expected}")]
    CriteriaRevision { expected: Revision },
    #[error("unknown work item {0:?}")]
    UnknownWork(WorkItemId),
    #[error("work is already registered as item {0:?}")]
    AlreadyRegistered(WorkItemId),
    #[error("work item is not eligible for a new attempt")]
    NotRunnable,
    #[error("an attempt is still active")]
    ActiveAttempt,
    #[error("no active attempt owns this lease")]
    StaleLease,
    #[error("goal recovery requires resolving {0:?}")]
    RecoveryBlocked(BlockReason),
    #[error("invalid goal transition: {0}")]
    Invalid(&'static str),
    #[error("goal revision or work-item identifiers exhausted")]
    Limit,
    #[error(transparent)]
    Completion(#[from] CompletionError),
    #[error(transparent)]
    Progress(#[from] ProgressError),
}
