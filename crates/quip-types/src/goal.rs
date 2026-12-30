use crate::{
    BlobRef, CommandId, EventSequence, GoalId, Revision, RunLease, SessionId, TimestampMs,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalSlot {
    Active,
    Queued,
    History,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatusKind {
    Running,
    Waiting,
    Paused,
    Blocked,
    Complete,
    Cancelled,
}

impl GoalStatusKind {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Complete | Self::Cancelled)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalAttempt {
    pub item: u64,
    pub lease: RunLease,
}

/// The scheduler projection of one versioned controller snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalCheckpoint {
    pub controller_revision: Revision,
    pub status: GoalStatusKind,
    /// Eligibility time for an active goal without an outstanding attempt.
    /// Event-driven waits have no timestamp.
    pub wake_at: Option<TimestampMs>,
    pub attempt: Option<GoalAttempt>,
    /// A verified blob carrying the complete controller state and its evidence.
    pub state: BlobRef,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalRecord {
    pub id: GoalId,
    pub session_id: SessionId,
    /// The journal CAS revision. Slot changes also advance this revision.
    pub revision: Revision,
    pub slot: GoalSlot,
    pub queue_order: Option<EventSequence>,
    pub checkpoint: GoalCheckpoint,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalRevisionKind {
    Created,
    Transition,
    Promoted,
    Reopened,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalRevision {
    pub goal: GoalRecord,
    pub kind: GoalRevisionKind,
    /// On creation only, the ordinary chat asked to yield at its next
    /// safe boundary. A successor queued behind another goal has no claim
    /// on an unrelated chat, even if its predecessor is later cancelled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_from: Option<crate::RunId>,
    /// Full controller event, including progress fingerprints and evidence.
    pub detail: Option<BlobRef>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalOperationOutcome {
    pub command_id: CommandId,
    pub first_event: EventSequence,
    pub last_event: EventSequence,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalWakeCursor {
    pub wake_at: TimestampMs,
    pub id: GoalId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalSpec {
    pub objective: String,
    #[serde(default)]
    pub criteria: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalTarget {
    pub id: GoalId,
    pub revision: Revision,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalRequest {
    pub id: CommandId,
    pub session_id: SessionId,
    pub command: GoalUserCommand,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum GoalUserCommand {
    Create {
        spec: GoalSpec,
    },
    /// Start a goal after stopping the exact automatic child wake in view.
    CreateAfterChat {
        spec: GoalSpec,
        lease: RunLease,
    },
    Queue {
        spec: GoalSpec,
    },
    Replace {
        target: GoalTarget,
        spec: GoalSpec,
    },
    Edit {
        target: GoalTarget,
        spec: GoalSpec,
    },
    Pause {
        target: GoalTarget,
    },
    /// Record a halt now. The exact attempt may finish its next tool or
    /// final response before yielding. Immediate interrupts use Pause.
    StopAfterTool {
        target: GoalTarget,
        lease: RunLease,
        cancel: bool,
    },
    Resume {
        target: GoalTarget,
        retry_item: Option<u64>,
    },
    /// Resume while replacing the exact stopped chat turn the user saw.
    ResumeAfterChat {
        target: GoalTarget,
        retry_item: Option<u64>,
        lease: RunLease,
    },
    Cancel {
        target: GoalTarget,
    },
    Reopen {
        target: GoalTarget,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalView {
    /// A stopped ordinary chat turn, independent of this held goal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_chat_turn: Option<RunLease>,
    pub record: GoalRecord,
    pub spec: GoalSpec,
    pub reason: Option<String>,
    pub work_items: Vec<GoalWorkView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalCard {
    /// Identifies the displayed goal even if the queue advances before a
    /// shortcut reaches the daemon. Older daemons omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<GoalId>,
    /// At most 512 characters of the objective.
    pub objective: String,
    pub status: GoalStatusKind,
    /// While the goal's work waits for a permission the settings turned
    /// off, what it needs, such as `needs shell commands`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_on: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalWorkView {
    pub id: u64,
    pub label: String,
    pub consecutive_unchanged: u8,
    pub eligible_at: Option<TimestampMs>,
    /// The model failure that ended the item's latest attempt without
    /// progress, such as `Service Unavailable (after 2 retries)`, at most
    /// [`MAX_RETRY_ERROR_BYTES`](crate::MAX_RETRY_ERROR_BYTES). An older
    /// client ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failure: Option<String>,
}
