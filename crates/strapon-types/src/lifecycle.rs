use crate::CommandId;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// PID is diagnostic only. Operations must target the unpredictable instance ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonIdentity {
    pub instance_id: CommandId,
    pub pid: u32,
    pub state_dir: PathBuf,
    pub config_dir: PathBuf,
    pub executable: PathBuf,
    pub service_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShutdownTicket {
    pub instance_id: CommandId,
    pub operation_id: CommandId,
    pub generation: u64,
    pub force: bool,
}

impl ShutdownTicket {
    pub fn new(status: &LifecycleStatus, force: bool) -> Self {
        Self {
            instance_id: status.identity.instance_id,
            operation_id: CommandId::new(),
            generation: status.generation,
            force,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShutdownPhase {
    Draining,
    Prepared,
    Committed,
    Aborted,
    Refused,
    /// Persistence or cleanup failed. Admission stays closed until explicit abort.
    Failed,
    /// All task owners and the journal worker stopped; recorded before releasing state ownership.
    Stopped,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShutdownOperation {
    pub ticket: ShutdownTicket,
    pub phase: ShutdownPhase,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleStatus {
    pub identity: DaemonIdentity,
    /// Incremented for every new preparation, including a refused busy stop.
    pub generation: u64,
    pub admission_open: bool,
    pub operation: Option<ShutdownOperation>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum LifecycleCommand {
    Inspect,
    Prepare { ticket: ShutdownTicket },
    Commit { ticket: ShutdownTicket },
    Abort { ticket: ShutdownTicket },
}
