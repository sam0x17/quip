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
