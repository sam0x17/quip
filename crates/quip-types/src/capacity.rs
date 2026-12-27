//! Capacity probe requests and status between clients and the daemon
//! (design sections 2.3, 7.2 and 8.2).
//!
//! A probe runs inside the daemon as an engine transition. Clients start,
//! watch and cancel it through [`crate::ClientAction::Capacity`], and engine
//! status carries the running run so a turn held for the probe can say why.
//! Every field a later daemon may add has a default, so older replies still
//! decode.

use crate::{ErrorCode, ProtocolError, SessionId, TimestampMs};
use serde::{Deserialize, Serialize};

/// How the daemon's refusal of a new turn or summary begins while a
/// capacity probe holds new work. The refusal is `Busy`, names what the
/// probe is doing and ends with "retry the same command ID": nothing was
/// accepted, and the same command is accepted once the probe has ended.
pub const PROBE_HOLD_PREFIX: &str = "a hardware probe ";

/// Identifies a completed overlap check in a proposed run's detail. This
/// result has no candidate receipt or separate report.
pub const OVERLAP_DIAGNOSTIC_PREFIX: &str = "Overlap diagnostic";

/// Whether `error` refuses new work only until a capacity probe ends.
pub fn is_probe_hold(error: &ProtocolError) -> bool {
    error.code == ErrorCode::Busy && error.message.starts_with(PROBE_HOLD_PREFIX)
}

/// A capacity request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum CapacityCommand {
    /// Start a probe run. While one runs, nothing new starts: the daemon
    /// refuses the request as busy and names the running run, which
    /// [`CapacityCommand::Status`] reports.
    Start(CapacityProbeRequest),
    /// Start only if the engine would probe the named saved default.
    /// A separate command makes an older daemon refuse this request even
    /// if the service changed after the client obtained its plan.
    ProbeModel {
        model: String,
        request: CapacityProbeRequest,
    },
    /// Measure the context for the GPU selection just saved in /settings.
    /// A separate command keeps an older daemon from silently measuring a
    /// different selection if another editor changed the file.
    ProbeSavedGpus { revision: u64, digest: String },
    /// Verify the fixed Mac plan the user saved. A daemon that predates
    /// this command must refuse it instead of starting an ordinary probe.
    ProbePlan {
        revision: u64,
        digest: String,
        model: String,
        sequences: u8,
        window_tokens: u64,
    },
    /// Check automatic Mac sizing with no fixed rows. A concurrent
    /// save must not turn this into a check of a newly pinned plan.
    ProbeAutomaticMac {
        revision: u64,
        digest: String,
        model: String,
    },
    /// Switch a single resident Mac model to a previously verified layout.
    /// The exact settings and the model must still match at publication.
    /// An explicit null selects automatic sizing. Omitting rows is invalid.
    ApplyPlan {
        revision: u64,
        digest: String,
        model: String,
        #[serde(deserialize_with = "Deserialize::deserialize")]
        rows: Option<(u8, u64)>,
        start: CapacityStart,
        wait_seconds: Option<u64>,
    },
    /// A separate full-window trial. Older daemons refuse an unknown
    /// command before they can run an ordinary probe or replace its report.
    FullContext {
        #[serde(default)]
        start: CapacityStart,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wait_seconds: Option<u64>,
    },
    /// Test two simultaneous 32,768-token slots on managed Linux llama.cpp.
    /// A distinct command prevents an older daemon from measuring or applying
    /// ordinary capacity in response to a diagnostic request.
    Overlap {
        #[serde(default)]
        start: CapacityStart,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wait_seconds: Option<u64>,
    },
    /// The capacity production uses and the latest run.
    Status,
    /// Cancel the running probe. Production comes back with the limits it
    /// had.
    Cancel,
    /// Cancel only the run shown by a probe status request. Unlike a
    /// model picker, a connected chat has no local model directory.
    CancelObserved { run_id: String },
    /// Cancel only the run shown by a model picker. A delayed request
    /// must never cancel a replacement run, even for the same model.
    CancelRun { model: String, run_id: String },
    /// Apply a dry run's candidate receipt without measuring again, while
    /// it still matches the host and profile. It stops and relaunches
    /// production as a probe does and is reported as a run, and it is
    /// refused as busy while a probe runs, as a start is. A daemon from
    /// before this command cannot decode the request and refuses it.
    Apply(CapacityApplyRequest),
}

/// Apply the candidate a dry run wrote.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacityApplyRequest {
    /// The dry run whose candidate to apply.
    pub run_id: String,
    #[serde(default)]
    pub start: CapacityStart,
    /// As in [`CapacityProbeRequest::wait_seconds`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_seconds: Option<u64>,
}

/// One requested probe run.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacityProbeRequest {
    #[serde(default)]
    pub scope: CapacityScope,
    #[serde(default)]
    pub start: CapacityStart,
    /// Measure and write a candidate receipt without applying it.
    #[serde(default)]
    pub dry_run: bool,
    /// How long to wait for turns to finish before deferring, or the
    /// daemon's default of ten minutes. The daemon waits at most an hour,
    /// since new turns wait as long.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_seconds: Option<u64>,
    /// Also validate PLE SSD offload on a Mac when the settings do not pin
    /// it.
    #[serde(default)]
    pub include_offload: bool,
    #[serde(default)]
    pub trigger: CapacityTrigger,
    /// Also measure, on managed llama.cpp, the context a load with part of
    /// the model on the CPU holds, as an alternative the receipt does not
    /// apply. A daemon before this field measures without it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_partial_offload: bool,
    /// Explicit dry run of the model's full window with host or SSD offload.
    /// Clients should send [`CapacityCommand::FullContext`] for a trial.
    /// Older daemons ignore extra fields on a regular start command.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub full_context: bool,
}

/// What a probe measures.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapacityScope {
    /// The context ceiling and, when the count is automatic, how many
    /// instances fit.
    #[default]
    Full,
    /// The context ceiling at the instance count production runs.
    ContextOnly,
}

/// When a probe may stop the production engine (design section 8.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapacityStart {
    /// Only once no turn runs and no inference is active, queued or loading.
    /// Never delays a turn.
    Idle,
    /// Hold new turns and goal continuations, let running turns finish,
    /// then start.
    #[default]
    TurnBoundary,
    /// Start once in-flight requests finish. A running turn's next model
    /// request waits for the probe and then continues.
    RequestBoundary,
}

/// Who asked for a probe.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapacityTrigger {
    /// `quip probe`, `/probe` or a re-probe action.
    #[default]
    Explicit,
    /// The probe at the end of `quip setup`.
    Setup,
    /// `auto_probe = "idle"`.
    Automatic,
}

/// What the daemon does when the host's capacity is not measured: the
/// `[capacity] auto_probe` setting (design section 6.5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoProbe {
    /// Say so in doctor, `quip status` and a TUI banner, and run nothing.
    #[default]
    Prompt,
    /// Also probe once the daemon has been idle for ten minutes, the GPU or
    /// memory is free and no automatic probe was deferred in the last day.
    Idle,
    /// Say so only in doctor.
    Off,
    /// A mode from a later build. Settings refuse it; a client treats it as
    /// [`AutoProbe::Prompt`].
    #[serde(other)]
    Unknown,
}

impl AutoProbe {
    /// The setting's value as `settings.toml` spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prompt => "prompt",
            Self::Idle => "idle",
            Self::Off => "off",
            Self::Unknown => "unknown",
        }
    }

    /// The mode a setting's value names, or `None` for another value.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "prompt" => Some(Self::Prompt),
            "idle" => Some(Self::Idle),
            "off" => Some(Self::Off),
            _ => None,
        }
    }

    /// Clients and the TUI show an unmeasured host's notice outside doctor.
    pub fn notifies(self) -> bool {
        self != Self::Off
    }

    /// The wire default, which older daemon replies leave out.
    pub fn is_prompt(&self) -> bool {
        *self == Self::Prompt
    }
}

/// A probe run's phase, as `probe-run.json` records it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapacityPhase {
    Requested,
    /// Waiting for running work to finish.
    Pending,
    /// Stopping the production engine.
    Stopping,
    Measuring,
    Deciding,
    /// Writing the receipt and launching production with it.
    Applying,
    /// Relaunching production with the previous limits.
    Restoring,
    Applied,
    /// Production kept its limits. The run may have a recommendation or
    /// report a diagnostic result in its detail.
    Proposed,
    Cancelled,
    /// Another workload or busy work stopped the run; nothing changed.
    Deferred,
    Failed,
    /// The daemon stopped during the run.
    Interrupted,
    /// A phase from a later daemon, which this client does not know. Such a
    /// run is not finished as far as this client can tell.
    #[serde(other)]
    Unknown,
}

impl CapacityPhase {
    pub fn is_finished(self) -> bool {
        matches!(
            self,
            Self::Applied
                | Self::Proposed
                | Self::Cancelled
                | Self::Deferred
                | Self::Failed
                | Self::Interrupted
        )
    }
}

/// The capacity production uses, or will at its next start.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacitySummary {
    pub context_tokens: u64,
    pub instances: u32,
    /// The context follows measurements instead of a pin.
    pub automatic: bool,
    /// When the measurement that set the limit was taken, if one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_at: Option<TimestampMs>,
    /// Why the limit has its value.
    pub reason: String,
    /// How each instance holds the model in memory, one entry per
    /// instance. Empty from a daemon before memory modes, or for an engine
    /// the daemon does not own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub memory: Vec<MemoryMode>,
    /// The GPUs managed llama.cpp runs the model on, by label in CUDA
    /// order, such as `GPU 0 (GPU-e97ced9a…)`. Empty on a host whose
    /// driver lists at most one GPU, for other engines, and from a daemon
    /// that predates the field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpus: Vec<String>,
}

impl CapacitySummary {
    /// The memory mode every instance shares, or `None` when the daemon
    /// did not say or the instances differ.
    pub fn memory_mode(&self) -> Option<MemoryMode> {
        let first = *self.memory.first()?;
        self.memory
            .iter()
            .all(|mode| *mode == first)
            .then_some(first)
    }
}

/// How a managed engine instance holds the model's per-layer embeddings
/// (PLE). The settings choose one mode for every managed oMLX instance;
/// the type is per instance so a later plan can mix them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryMode {
    /// The whole model stays in unified memory.
    #[default]
    Resident,
    /// The per-layer embeddings are read from the SSD-backed weights on
    /// demand, which leaves more memory for context at some speed. Managed
    /// llama.cpp always runs this way.
    SsdPle,
    /// A mode from a later daemon, which this client does not know.
    #[serde(other)]
    Unknown,
}

impl MemoryMode {
    /// The name settings and status show.
    pub fn label(self) -> &'static str {
        match self {
            Self::Resident => "Resident",
            Self::SsdPle => "SSD-backed embeddings",
            Self::Unknown => "an unknown memory mode",
        }
    }
}

/// The chats a probe would affect, as the daemon sees them when it answers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacityWork {
    /// Chats with a turn running.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub running: Vec<CapacityChat>,
    /// Chats whose goal continuation is due, which a probe holds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting: Vec<CapacityChat>,
}

impl CapacityWork {
    pub fn is_empty(&self) -> bool {
        self.running.is_empty() && self.waiting.is_empty()
    }
}

/// A chat [`CapacityWork`] names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacityChat {
    pub session_id: SessionId,
    pub name: String,
}

/// The backend's progress reading the current prompt. Counts include the
/// cached prefix. A fully read prompt may still be awaiting a reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacityPrefill {
    pub processed: u64,
    pub total: u64,
    /// Age of the latest advance at the time of this status poll.
    pub last_update_seconds: u64,
}

/// Estimated time left in the probe at the time of the status poll.
/// Both scenarios include the active step. The longer one models likely
/// retries, without promising a deadline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacityProbeEta {
    pub seconds: u64,
    pub with_retries_seconds: u64,
}

impl CapacityProbeEta {
    /// Age both estimates together between status polls. A missing or
    /// expired estimate should never read as a completed probe.
    pub fn remaining(self, age_seconds: u64) -> Option<Self> {
        if self.seconds <= age_seconds || self.with_retries_seconds < self.seconds {
            return None;
        }
        Some(Self {
            seconds: self.seconds - age_seconds,
            with_retries_seconds: self.with_retries_seconds - age_seconds,
        })
    }
}

/// Where a running probe is.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacityProgress {
    pub step: u32,
    pub steps: u32,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eta_seconds: Option<u64>,
    /// Whole-probe timing, separate from the current prompt or step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_eta: Option<CapacityProbeEta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefill: Option<CapacityPrefill>,
    /// A line to show once, such as what a cold load costs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

/// A probe run: the one that runs, or the last one recorded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacityRun {
    pub run_id: String,
    pub phase: CapacityPhase,
    pub started_at: TimestampMs,
    pub updated_at: TimestampMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Why a deferred run stopped: `busy`, `gpu_busy`, `memory_pressure` or
    /// `cold_weights`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<CapacityProgress>,
    /// The capacity before the run, while the daemon knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<CapacitySummary>,
    /// The capacity the run applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<CapacitySummary>,
    /// A pin the client may offer to remove.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<String>,
    /// The engine was stopped by `quip engine stop`, so the new receipt
    /// applies at the next `quip engine start`.
    #[serde(default)]
    pub applies_at_next_start: bool,
    /// The daemon started the run by itself under `auto_probe = "idle"`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub automatic: bool,
}

impl CapacityRun {
    /// Recognize a completed diagnostic for display, including after reconnect.
    /// This detail never authorizes applying a plan.
    pub fn overlap_result(&self) -> Option<&str> {
        let detail = self.detail.as_deref()?;
        (self.phase == CapacityPhase::Proposed
            && self.after.is_none()
            && self.proposal.is_none()
            && !self.automatic
            && !self.applies_at_next_start
            && detail.starts_with(OVERLAP_DIAGNOSTIC_PREFIX))
        .then_some(detail)
    }
}

/// What the daemon has seen of the engine's capacity since it launched
/// (design sections 5.5a and 6.6). Every field is a notice for the user.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacityHealth {
    /// A ceiling below the measured one that repeated capacity errors set.
    /// It holds until the engine relaunches or a new measurement applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap_tokens: Option<u64>,
    /// Why the cap was set and what to do about it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap_notice: Option<String>,
    /// Shared memory or a cancelled stream limits concurrency. This
    /// notice says nothing about an individual request's token limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_notice: Option<String>,
    /// Repeated loads that did not land on the GPU make the measurement
    /// suspect; the notice suggests a re-probe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspect: Option<String>,
    /// `allow_partial_offload` kept a load with part of the model on the
    /// CPU, which is slower until the next load lands on the GPU.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degraded: Option<String>,
    /// llama.cpp turned pipeline parallelism off for a load split across
    /// several GPUs, because its compute buffers did not fit with it on, so
    /// prompts prefill more slowly until a later load keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline_off: Option<String>,
}

/// The daemon's capacity and its latest probe run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacityStatus {
    pub backend: crate::EngineBackend,
    /// The model the engine plan measures. A new default for chats can
    /// differ. Older daemons and unmanaged engines omit the target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<CapacitySummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<CapacityRun>,
    /// The chats running or waiting, which a status reply carries for a
    /// client planning a probe. A daemon before this field sends none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<CapacityWork>,
    /// Capacity errors and degraded loads worth a notice. A daemon before
    /// this field sends none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<CapacityHealth>,
    /// Notices for other models served by this generation, keyed by model
    /// ID. Healthy and withdrawn models are absent. Older daemons omit it.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub other_health: std::collections::BTreeMap<String, CapacityHealth>,
    /// The `[capacity] auto_probe` setting the daemon runs with, which
    /// decides whether clients mention an unmeasured host. A daemon before
    /// it sends none, which reads as `prompt`.
    #[serde(default, skip_serializing_if = "AutoProbe::is_prompt")]
    pub auto_probe: AutoProbe,
}

#[cfg(test)]
mod plan_tests {
    use super::*;

    #[test]
    fn a_plan_change_requires_an_explicit_choice() {
        for rows in [None, Some((2, 131_072))] {
            let command = CapacityCommand::ApplyPlan {
                revision: 7,
                digest: "stamp".into(),
                model: "model".into(),
                rows,
                start: CapacityStart::TurnBoundary,
                wait_seconds: None,
            };
            let mut wire = serde_json::to_value(&command).unwrap();
            assert_eq!(
                serde_json::from_value::<CapacityCommand>(wire.clone()).unwrap(),
                command
            );
            wire["data"].as_object_mut().unwrap().remove("rows");
            assert!(serde_json::from_value::<CapacityCommand>(wire).is_err());
        }
    }
}
