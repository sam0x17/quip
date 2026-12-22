use crate::{CommandId, SettingsRevision};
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
    /// Which saved settings the daemon has applied. Only an inspection fills
    /// this in, and only a daemon started from a settings store. Older daemons
    /// omit it and older clients ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<LiveSettingsStatus>,
    /// Goals this daemon paused when it started, because the settings it
    /// started from set `goals.resume_after_restart = false`. Older daemons
    /// omit it and older clients ignore it.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub goals_paused_at_startup: u64,
    /// An inspection saw work that should delay an automatic update.
    /// False (including on older daemons) gives no assurance of idleness.
    /// The controller must still prepare shutdown before replacing the daemon.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub update_busy: bool,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// The two settings revisions a running daemon has applied.
///
/// A daemon reads some settings only when it starts (`structural`). It reads
/// the rest at the next turn or the next use, so a saved change to those takes
/// effect without a restart (`hot`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveSettingsStatus {
    /// The saved revision the daemon started from, if a settings file existed.
    pub structural: Option<SettingsRevision>,
    /// The newest valid saved revision whose turn-boundary and per-use
    /// settings are in effect.
    pub hot: Option<SettingsRevision>,
    /// Settings paths that differ from `structural` in `hot` and take effect
    /// only at the next daemon start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restart_pending: Vec<String>,
    /// Why the daemon could not read the saved settings. It keeps the last
    /// valid ones. The message names keys, never values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum LifecycleCommand {
    Inspect,
    Prepare { ticket: ShutdownTicket },
    Commit { ticket: ShutdownTicket },
    Abort { ticket: ShutdownTicket },
}
