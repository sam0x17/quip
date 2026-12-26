//! Private records the capacity probe keeps beside the receipts.
//!
//! - `capacity/report-<backend>-<model>.json`: the raw measurements, the
//!   decision and its alternatives, and the host facts behind the receipt's
//!   fingerprint, so a stale receipt can name what changed.
//! - `capacity/probe-run.json`: the current or last run, for crash recovery.
//! - `capacity/candidates/<run>.json`: a proposed receipt that is not live.
//! - `capacity/applied.json`: what the daemon applied at its last engine
//!   launch.
//! - `capacity/history.json`: an audit of the receipts probes applied, with
//!   the limits before and after, newest last.
//! - `capacity/<backend>-<model>.validations.json`: earlier measurements a
//!   change of GPUs restores, carries over or floors from, kept by
//!   [`validations`](super::validations).
//!
//! Every record is owner-only, versioned, bounded and rejects unknown
//! fields. Older builds ignore these files, so none of them affects a
//! binary rollback.

use super::{
    CapacityProfile, CapacityReceipt, CapacityTarget, ContextCapacity, HostFact,
    MAX_CAPACITY_RECEIPT_BYTES, MeasuredCapacity, ProfileChanges, RECEIPT_DIRECTORY, ReceiptLookup,
    fingerprint, profile_file_stem, settings_io,
};
use crate::{
    capacity::{
        elastic::{KvCache, Layout},
        plan::{LinuxLayout, split::PipelineMode},
    },
    settings::filesystem::Directory,
};
use quip_types::TimestampMs;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    io,
    path::{Path, PathBuf},
};

pub const CAPACITY_RECORD_SCHEMA_VERSION: u32 = 1;
/// Version 2 adds optional per-device Linux and fixed Mac row observations.
pub const CAPACITY_REPORT_SCHEMA_VERSION: u32 = 2;
/// Schema 2 names the GPUs, workers or additional models of a generation.
/// Without these fields, a record keeps schema 1 for earlier readers.
pub const APPLIED_CAPACITY_SCHEMA_VERSION: u32 = 2;
/// The other models one `applied.json` records at most.
pub const MAX_APPLIED_MODELS: usize = 32;
pub const MAX_CAPACITY_REPORT_BYTES: usize = 64 * 1024;
pub const MAX_PROBE_RUN_BYTES: usize = 64 * 1024;
pub const MAX_CANDIDATE_BYTES: usize = 2 * MAX_CAPACITY_RECEIPT_BYTES;
pub const MAX_APPLIED_CAPACITY_BYTES: usize = 16 * 1024;
pub const MAX_CAPACITY_HISTORY_BYTES: usize = 64 * 1024;
/// Entries `history.json` keeps; older ones are dropped first.
pub const CAPACITY_HISTORY_ENTRIES: usize = 32;
/// A candidate receipt expires after 7 days.
pub const CANDIDATE_LIFETIME_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const PROBE_RUN_FILE: &str = "probe-run.json";
const APPLIED_FILE: &str = "applied.json";
const HISTORY_FILE: &str = "history.json";
/// A history entry's reason is a summary, not the whole explanation.
const MAX_HISTORY_REASON_BYTES: usize = 512;
const CANDIDATE_DIRECTORY: &str = "candidates";
const MAX_RECORD_TEXT_BYTES: usize = 4096;
const MAX_RECORD_LIST: usize = 64;
const MAX_RECORD_DEPTH: usize = 8;

/// The probe's raw measurements and decision for one backend and model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapacityProbeReport {
    pub schema_version: u32,
    /// Diagnostic observations from the separate, explicitly pinned Mac
    /// probe. Only the applied receipt and its checks can enable rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<Box<super::MacRowObservations>>,
    pub run_id: String,
    /// The probe algorithm and constants version, as in the receipt method.
    pub probe_version: u32,
    /// The measuring build, from [`crate::build_identity`].
    pub build: String,
    pub measured_at_ms: TimestampMs,
    pub duration_ms: u64,
    pub profile: CapacityProfile,
    /// The facts `profile.host` digests, so a later fingerprint mismatch can
    /// name the fact that changed.
    pub host_facts: Vec<HostFact>,
    #[serde(default, skip_serializing_if = "ProbeConditions::is_empty")]
    pub conditions: ProbeConditions,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<ProbeStep>,
    /// The fitted memory cost on a Mac.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_model: Option<MemoryModel>,
    /// The fitted VRAM line on Linux.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram_model: Option<VramFit>,
    pub decision: ProbeDecision,
    /// Other instance counts, offload modes or tiers and why the decision
    /// did not choose them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alternatives: Vec<ProbeAlternative>,
    /// Each quantization tier's predicted ceiling or why it is ineligible.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quantizations: Vec<QuantizationCandidate>,
    /// Each GPU of a split by layers, in CUDA order; empty on one GPU.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<ProbeDevice>,
    /// The split's `tensor-split` counts; empty on one GPU.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tensor_split: Vec<u32>,
    /// The split's pipeline parallelism, `on` or `off`; absent on one GPU.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<PipelineMode>,
}

/// One GPU of a probe split by layers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeDevice {
    pub cuda_index: u32,
    pub uuid: String,
    /// Such as `GPU 1 (GPU-f3a81c52…)`.
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_total_mib: Option<u64>,
    /// `memory.free` with no Quip worker: the lowest over the start gate.
    pub free_idle_mib: u64,
    /// The first and last block the GPU holds.
    pub layers: [u32; 2],
    /// The GPU holds the vision projector.
    pub projector: bool,
    /// The GPU holds the output layer.
    pub output: bool,
}

/// Observations over a Linux step. Keep one row per card in CUDA order,
/// including cards with missing sensors. These are diagnostic readings,
/// never a substitute for checking the step's placement and reserve.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeLinuxUsage {
    pub samples: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_rss_anon_peak_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap_in_pages: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap_out_pages: Option<u64>,
    pub devices: Vec<ProbeGpuUsage>,
}

/// Extrema of the actual readings. Missing readings do not count as zero.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeGpuUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_free_mib: Option<u64>,
    /// Usage attributed to the probe's process group at the first sample.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_owned_mib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_owned_mib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_temperature_c: Option<u16>,
}

/// One GPU's memory after a load of a split: the router's memory report
/// row in bytes, and the worker's memory and the GPU's free memory from
/// `nvidia-smi`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeDeviceMemory {
    pub cuda_index: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compute: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_mib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_mib: Option<u64>,
}

/// Host conditions when the probe started.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProbeConditions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free_percent_start: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub omlx_final_ceiling_bytes: Option<u64>,
    /// Memory other processes used at the start.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub others_bytes: Option<u64>,
    /// Share of total unified memory withheld from the Mac engine.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os_reserve_percent: Option<u8>,
    /// GPU `memory.free` with no Quip worker.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_free_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swap_bytes: Option<u64>,
}

impl ProbeConditions {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeStepKind {
    Load,
    Calibrate,
    Validate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeStepOutcome {
    Passed,
    /// The backend's memory guard refused the prompt.
    GuardRejected,
    /// The markers did not come back exactly.
    RecallFailed,
    LoadFailed,
    /// Part of the model went to the CPU.
    Spilled,
    /// Free memory or VRAM fell below the reserve.
    ReserveShort,
    SwapThrash,
    DecodeSlow,
    /// Another workload appeared, so the probe yielded.
    ForeignWorkload,
    Cancelled,
    Error,
}

/// Backend accounting on the dedicated full-context trial. The requested
/// limit is the budget for generation. Only the short reply is generated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FullContextUsage {
    pub backend_input: u64,
    pub output_limit: u32,
    pub generated: u64,
}

/// One load, calibration or validation. Fields a step does not measure stay
/// absent. Durations are milliseconds and rates are tokens per second.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeStep {
    pub kind: ProbeStepKind,
    pub outcome: ProbeStepOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    /// The loaded llama.cpp worker's allocation for the 1M trial, from
    /// `memory.effective.n_ctx`. A preset or estimate cannot prove it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_context_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u64>,
    /// Only the separate full-context report carries this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_context: Option<FullContextUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_token_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resident_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_free_percent: Option<u8>,
    /// Lowest sampled GPU and host headroom during a Linux 1M trial step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_gpu_free_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_host_available_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linux_usage: Option<ProbeLinuxUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefill_tokens_per_second: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode_tokens_per_second: Option<u32>,
    /// The guard's estimate and limit for a refused prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<PlacementFacts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load: Option<ProbeLoad>,
    /// Each GPU's memory after a load of a split, in CUDA order; empty on
    /// one GPU.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub device_memory: Vec<ProbeDeviceMemory>,
    /// The router report's host compute bytes after a load of a split,
    /// which holds the pinned copies of its graph inputs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_compute: Option<u64>,
    /// A load of a split fit only after llama.cpp turned pipeline
    /// parallelism off, so it failed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pipeline_fell_back: bool,
    /// A short reason without prompt or response text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl ProbeStep {
    /// The lowest reading on any one card and the lowest available RAM
    /// during a Linux trial step must both cover their reserves.
    fn linux_headroom(&self) -> bool {
        use super::{plan::GPU_RESERVE_BYTES, probe::contract::LINUX_ABORT_AVAILABLE_KIB};

        self.min_gpu_free_bytes
            .is_some_and(|bytes| bytes >= GPU_RESERVE_BYTES)
            && self
                .min_host_available_bytes
                .is_some_and(|bytes| bytes >= LINUX_ABORT_AVAILABLE_KIB * 1024)
    }

    pub fn new(kind: ProbeStepKind, outcome: ProbeStepOutcome) -> Self {
        Self {
            kind,
            outcome,
            context_tokens: None,
            effective_context_tokens: None,
            prompt_tokens: None,
            full_context: None,
            duration_ms: None,
            first_token_ms: None,
            resident_bytes: None,
            peak_bytes: None,
            min_free_percent: None,
            min_gpu_free_bytes: None,
            min_host_available_bytes: None,
            linux_usage: None,
            prefill_tokens_per_second: None,
            decode_tokens_per_second: None,
            estimated_bytes: None,
            limit_bytes: None,
            placement: None,
            load: None,
            device_memory: Vec::new(),
            host_compute: None,
            pipeline_fell_back: false,
            detail: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlacementVerdict {
    Full,
    Spilled,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlacementSignal {
    /// The router's per-device memory report.
    MemoryReport,
    /// The worker's file-backed RSS.
    RssFile,
    /// The worker's VRAM against the expected size.
    WorkerVram,
}

/// Where a Linux load put the model, from numbers only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlacementFacts {
    pub verdict: PlacementVerdict,
    /// The signals that agree with the verdict.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signals: Vec<PlacementSignal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_vram_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_vram_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rss_file_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_free_bytes: Option<u64>,
}

/// What a load cost the host.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProbeLoad {
    /// Whether the weights came from storage rather than the page cache,
    /// from the worker's storage reads after the load.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cold: Option<bool>,
    /// The worker's `read_bytes` after the load.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swap_in_pages: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swap_out_pages: Option<u64>,
    /// What `fincore` predicted before the load.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub predicted: Option<PredictedLoad>,
    /// The files' bytes in the page cache before the load, when `fincore`
    /// knew them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resident_bytes: Option<u64>,
    /// The size of the files the load reads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_bytes: Option<u64>,
}

/// A load's kind as page-cache residency predicts it before the load.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PredictedLoad {
    /// At least 90% of the files is in the page cache.
    Warm,
    Cold,
    /// `fincore` is missing or failed; a probe plans such a load as cold.
    Unknown,
}

/// The fitted memory cost of one instance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryModel {
    pub resident_bytes: u64,
    pub bytes_per_token: u64,
    /// The backend guard's own per-token estimate, when it reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_bytes_per_token: Option<u64>,
}

/// Worker VRAM at full offload: weights, projector and a context overhead
/// that is piecewise linear in the context size.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VramFit {
    pub weights_gpu_bytes: u64,
    pub projector_bytes: u64,
    pub overhead_points: Vec<OverheadPoint>,
    pub bytes_per_token: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverheadPoint {
    pub context_tokens: u64,
    pub bytes: u64,
}

/// The settings the probe chose and the limit that bound them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeDecision {
    pub context_tokens: u64,
    pub output_tokens: u32,
    pub instances: u32,
    /// Concurrent requests within one instance.
    pub parallel: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quantization: Option<String>,
    pub ple_ssd_offload: bool,
    /// For example `guard admission at probe-time memory`.
    pub limited_by: String,
    /// Why the probe chose its instance and slot counts. Ordinary chats
    /// can use a different layout.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
}

/// A configuration the decision did not choose.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeAlternative {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instances: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ple_ssd_offload: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quantization: Option<String>,
    pub available: bool,
    /// Measured rather than predicted.
    pub measured: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// What one instance keeps resident in this memory mode, as measured,
    /// when the report's memory model is for another mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resident_bytes: Option<u64>,
}

/// How the reason of the alternative `quip probe --allow-partial-offload`
/// measures starts: `with CPU spill: 262,144 passed, recall exact, …`.
pub const PARTIAL_OFFLOAD_ALTERNATIVE: &str = "with CPU spill";

impl ProbeAlternative {
    /// Whether this alternative was validated at its own profile, so the
    /// run wrote it a candidate receipt.
    pub fn is_validated(&self) -> bool {
        self.measured && self.available && self.context_tokens.is_some()
    }

    /// The context a load with part of the model on the CPU held, which a
    /// receipt never applies: with `allow_partial_offload` a context pin
    /// may use it.
    pub fn is_partial_offload(&self) -> bool {
        self.instances.is_none()
            && self.ple_ssd_offload.is_none()
            && self
                .reason
                .as_deref()
                .is_some_and(|reason| reason.starts_with(PARTIAL_OFFLOAD_ALTERNATIVE))
    }
}

/// The candidate ID of a run's validated profile in one memory mode:
/// `<run>-ssd-ple` for PLE SSD offload, `<run>-resident` otherwise. A run
/// that validated both modes keeps both, so a settings change in either
/// direction applies the measurement without probing again. A run ID
/// leaves room for either suffix.
pub fn alternative_candidate_id(run_id: &str, ple_ssd_offload: bool) -> String {
    let suffix = if ple_ssd_offload {
        "ssd-ple"
    } else {
        "resident"
    };
    format!("{run_id}-{suffix}")
}

/// One rung of the quantization ladder in the plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuantizationCandidate {
    /// Tier ID, such as `Q3_K_M`.
    pub tier: String,
    /// Higher is better quality.
    pub quality_rank: u32,
    /// The tier has download pins in this release.
    pub downloadable: bool,
    pub eligible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicted_context_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl CapacityProbeReport {
    /// A fit trial lets llama.cpp choose the split. The profile still
    /// identifies the GPUs in CUDA order, even without a fixed layer plan.
    fn linux_load_headroom(&self, load: &ProbeStep) -> bool {
        use super::{
            host::inventory::{split_gpu_token, token_gpu_count},
            plan::GPU_RESERVE_BYTES,
            probe::LinuxContract,
        };

        let (_, token) = split_gpu_token(&self.profile.backend_revision);
        let Some(count) = token_gpu_count(token) else {
            return false;
        };
        if !load.linux_headroom() || count == 0 {
            return false;
        }
        if count == 1 {
            return load.device_memory.is_empty()
                && load
                    .placement
                    .as_ref()
                    .and_then(|placement| placement.gpu_free_bytes)
                    .is_some_and(|bytes| bytes >= GPU_RESERVE_BYTES);
        }
        load.device_memory.len() == count as usize
            && load.device_memory.iter().enumerate().all(|(index, row)| {
                row.cuda_index as usize == index
                    && row
                        .free_mib
                        .is_some_and(|free| free >= LinuxContract::V1.reserve_mib)
            })
    }

    /// The last attempt must have served the exact input and allowed
    /// the full output budget on a single sequence.
    pub fn full_context_passed(&self) -> bool {
        use quip_types::{
            FULL_CONTEXT_MAX_INPUT, FULL_CONTEXT_MIN_INPUT, FULL_CONTEXT_OUTPUT,
            FULL_CONTEXT_TOKENS,
        };
        // A short natural reply can succeed even if llama.cpp fitted a
        // smaller cache. Only the worker used for the final recall counts.
        let mac = self.profile.backend == "omlx";
        let ssd = self.profile.supports_ple_offload();
        let window_confirmed = mac
            || self
                .steps
                .iter()
                .rev()
                .find(|step| step.kind == ProbeStepKind::Load)
                .is_some_and(|load| {
                    load.outcome == ProbeStepOutcome::Passed
                        && load.context_tokens == Some(FULL_CONTEXT_TOKENS)
                        && load.effective_context_tokens == Some(FULL_CONTEXT_TOKENS)
                        && self.linux_load_headroom(load)
                });
        window_confirmed
            && self.profile.ple_ssd_offload == ssd
            && self.decision.ple_ssd_offload == ssd
            && self.facts_match_profile()
            && self.decision.instances == 1
            && self.profile.instances == 1
            && self.decision.parallel == 1
            && self.decision.output_tokens == FULL_CONTEXT_OUTPUT
            && self.decision.context_tokens == FULL_CONTEXT_TOKENS
            && self.steps.last().is_some_and(|step| {
                step.kind == ProbeStepKind::Validate
                    && step.outcome == ProbeStepOutcome::Passed
                    && step.context_tokens == Some(FULL_CONTEXT_TOKENS)
                    && (mac || step.linux_headroom())
                    && step.full_context.is_some_and(|usage| {
                        usage.output_limit == FULL_CONTEXT_OUTPUT
                            && (1..=u64::from(usage.output_limit)).contains(&usage.generated)
                            && (FULL_CONTEXT_MIN_INPUT..=FULL_CONTEXT_MAX_INPUT)
                                .contains(&usage.backend_input)
                            && step.prompt_tokens == Some(usage.backend_input)
                    })
            })
    }

    /// The instance count the probe recommends. The decision holds the
    /// count it measured, which a pin chose; the recommended count is the
    /// largest one its alternatives allow with nothing against it, which an
    /// automatic count measures.
    pub fn recommended_instances(&self) -> u32 {
        self.alternatives
            .iter()
            .filter(|alternative| {
                alternative.available
                    && alternative.reason.is_none()
                    && alternative.ple_ssd_offload.is_none()
            })
            .filter_map(|alternative| alternative.instances)
            .max()
            .unwrap_or(self.decision.instances)
    }

    /// Whether this run validated `profile`: its own, or the profile of an
    /// alternative in the other memory mode it validated and kept as a
    /// candidate, which a receipt has after a memory-mode switch applied
    /// that candidate.
    pub fn validated(&self, profile: &CapacityProfile) -> bool {
        if self.profile == *profile {
            return true;
        }
        let alternative = CapacityProfile {
            instances: profile.instances,
            ple_ssd_offload: profile.ple_ssd_offload,
            ..self.profile.clone()
        };
        alternative == *profile
            && profile.ple_ssd_offload != self.profile.ple_ssd_offload
            && self.alternatives.iter().any(|candidate| {
                candidate.is_validated()
                    && candidate.ple_ssd_offload == Some(profile.ple_ssd_offload)
                    && candidate.instances == Some(profile.instances)
            })
    }

    /// Optional diagnostics may never crowd out the ordinary decision.
    /// Test the exact writer limits and keep all batches together.
    pub(crate) fn attach_rows(&mut self, rows: super::MacRowObservations) {
        if self.schema_version != CAPACITY_RECORD_SCHEMA_VERSION || self.rows.is_some() {
            return;
        }
        self.schema_version = CAPACITY_REPORT_SCHEMA_VERSION;
        self.rows = Some(Box::new(rows));
        if record_bytes(self, MAX_CAPACITY_REPORT_BYTES, Self::validate).is_err() {
            self.rows = None;
            self.schema_version = CAPACITY_RECORD_SCHEMA_VERSION;
        }
    }

    /// Keep the ordinary evidence within the original file budget even
    /// when a long search produced many sets of optional diagnostics.
    pub(crate) fn finish_usage(&mut self) {
        if !self.steps.iter().any(|step| step.linux_usage.is_some()) {
            return;
        }
        // Both copies of a full-window report authorize use of that window.
        // Older clients and a rolled-back daemon must still recognize it.
        if self.steps.iter().any(|step| step.full_context.is_some()) {
            for step in &mut self.steps {
                step.linux_usage = None;
            }
            self.schema_version = CAPACITY_RECORD_SCHEMA_VERSION;
            return;
        }
        self.schema_version = CAPACITY_REPORT_SCHEMA_VERSION;
        let mut start = 0;
        // Drop older diagnostics first. Never shorten or change the steps,
        // decision, placement or full-context evidence.
        while serde_json::to_vec_pretty(self)
            .is_ok_and(|bytes| bytes.len() > MAX_CAPACITY_REPORT_BYTES)
        {
            let end = start + (self.steps.len() - start).div_ceil(2);
            for step in &mut self.steps[start..end] {
                step.linux_usage = None;
            }
            start = end;
            if !self.steps[start..]
                .iter()
                .any(|step| step.linux_usage.is_some())
            {
                self.schema_version = CAPACITY_RECORD_SCHEMA_VERSION;
                break;
            }
        }
    }

    fn validate(&self) -> Result<(), &'static str> {
        if !matches!(
            self.schema_version,
            CAPACITY_RECORD_SCHEMA_VERSION | CAPACITY_REPORT_SCHEMA_VERSION
        ) {
            return Err("unsupported capacity report schema");
        }
        if let Some(rows) = self.rows.as_deref() {
            if self.schema_version != CAPACITY_REPORT_SCHEMA_VERSION
                || self.profile.backend != "omlx"
                || self
                    .steps
                    .iter()
                    .any(|step| step.linux_usage.is_some() || step.full_context.is_some())
            {
                return Err("unexpected Mac row observations");
            }
            rows.validate(self)?;
        }
        if self.steps.iter().any(|step| step.linux_usage.is_some()) {
            self.validate_usage()?;
        }
        if self.probe_version == 0 {
            return Err("capacity report has no probe version");
        }
        check_run_id(&self.run_id)?;
        self.profile.validate()?;
        if !super::fingerprint::valid_facts(&self.host_facts) {
            return Err("capacity report host facts are malformed");
        }
        Ok(())
    }

    fn validate_usage(&self) -> Result<(), &'static str> {
        use super::host::inventory::{split_gpu_token, token_gpu_count};
        // A fitted worker can have several cards but no fixed tensor split.
        // Use all the available counts, skipping unreadable samples.
        let (_, token) = split_gpu_token(&self.profile.backend_revision);
        let mut expected = token
            .and_then(|t| token_gpu_count(Some(t)))
            .map(|n| n as usize);
        let counts =
            std::iter::once(self.devices.len()).chain(self.steps.iter().flat_map(|step| {
                [
                    step.device_memory.len(),
                    step.linux_usage
                        .as_ref()
                        .map_or(0, |usage| usage.devices.len()),
                ]
            }));
        for count in counts.filter(|&n| n != 0) {
            if count > 16 || count != *expected.get_or_insert(count) {
                return Err("inconsistent GPU count in Linux probe observations");
            }
        }
        for step in &self.steps {
            let Some(usage) = &step.linux_usage else {
                continue;
            };
            if self.schema_version != CAPACITY_REPORT_SCHEMA_VERSION
                || !matches!(self.profile.backend.as_str(), "llama.cpp" | "llama")
                || usage.samples == 0
                || usage.devices.iter().any(|gpu| {
                    gpu.initial_owned_mib
                        .is_some_and(|start| gpu.peak_owned_mib.is_none_or(|peak| start > peak))
                })
            {
                return Err("invalid Linux probe observations");
            }
        }
        Ok(())
    }

    /// Whether the report's facts are the ones its profile's fingerprint
    /// digests, so a staleness diff can name individual facts.
    pub fn facts_match_profile(&self) -> bool {
        fingerprint(&self.host_facts) == self.profile.host
    }
}

/// Where a probe run is.
///
/// A run moves `Requested`, `Pending`, `Stopping`, `Measuring`, `Deciding`,
/// `Applying` and `Applied`. Once production has stopped, a run that ends
/// without applying passes through `Restoring`, which relaunches production
/// with the receipt it had, and ends `Cancelled`, `Deferred`, `Failed`, or
/// `Proposed` for a dry run. A run that has not stopped production ends
/// without restoring. Crash recovery marks an unfinished record
/// `Interrupted`, or `Applied` when the applied record shows its receipt
/// launched. [`ProbePhase::allows`] holds the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbePhase {
    /// Accepted, before the run record exists. A run record is first written
    /// as `Pending`, so no file holds this phase.
    Requested,
    /// Waiting for the start policy's drain barrier.
    Pending,
    /// Stopping the production engine.
    Stopping,
    /// Probe engines are measuring.
    Measuring,
    Deciding,
    /// Writing the receipt and launching production with it.
    Applying,
    /// Relaunching production with the previous receipt.
    Restoring,
    /// The new receipt is live.
    Applied,
    /// Production relaunched unchanged with a recommendation, such as
    /// removing a pin.
    Proposed,
    Cancelled,
    /// Another workload or memory pressure stopped the run; nothing changed.
    Deferred,
    Failed,
    /// The daemon stopped during the run. Completed loads and calibrations
    /// can be reused.
    Interrupted,
}

impl ProbePhase {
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

    /// Whether a run in this phase may move to `next`.
    pub fn allows(self, next: Self) -> bool {
        use ProbePhase::*;
        match (self, next) {
            // Crash recovery ends any unfinished run.
            (from, Interrupted) => !from.is_finished(),
            (Requested, Pending | Cancelled | Deferred | Failed) => true,
            // Production is still running: nothing to restore.
            (Pending, Stopping | Cancelled | Deferred | Failed) => true,
            // A failed stop leaves production as it was. Installing a
            // candidate measures nothing.
            (Stopping, Measuring | Applying | Restoring | Deferred | Failed) => true,
            (Measuring, Deciding | Restoring) => true,
            (Deciding, Applying | Restoring) => true,
            (Applying, Applied | Restoring) => true,
            (Restoring, Cancelled | Deferred | Failed | Proposed) => true,
            _ => false,
        }
    }

    /// Whether production may be stopped in this phase, so ending the run
    /// must relaunch it.
    pub fn production_stopped(self) -> bool {
        matches!(
            self,
            Self::Stopping | Self::Measuring | Self::Deciding | Self::Applying | Self::Restoring
        )
    }
}

/// A probe engine process, identified well enough to stop an orphan without
/// signalling a reused PID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeEngine {
    pub pid: u32,
    /// The process start time as the platform reports it.
    pub start_time: u64,
    pub executable: PathBuf,
    /// The probe generation directory to remove.
    pub generation: PathBuf,
}

/// The current or last probe run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeRun {
    pub schema_version: u32,
    pub run_id: String,
    pub phase: ProbePhase,
    pub backend: String,
    pub model: String,
    pub started_at_ms: TimestampMs,
    pub updated_at_ms: TimestampMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<ProbeEngine>,
    /// The live receipt before the run, restored if applying fails.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_receipt: Option<CapacityReceipt>,
    /// The receipt the run measured or is applying.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<CapacityReceipt>,
    /// A short outcome without prompt or response text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Load and calibration measurements a later run of the same profile
    /// may reuse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measurements: Option<ProbeMeasurements>,
}

/// A run's completed load and calibration measurements. A run of the same
/// profile within [`RESUME_LIFETIME_MS`] reuses them and starts at the
/// prediction; a validation is never reused, because what else runs on the
/// host changes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeMeasurements {
    /// Identity of the measured profile, including the loaded instance count
    /// and, for Mac calibrations, the measurement format.
    pub profile_digest: String,
    pub measured_at_ms: TimestampMs,
    /// The Mac's calibration peaks, by prompt size.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub calibrations: Vec<CalibrationPoint>,
    /// Linux worker VRAM at each loaded context, after a request of
    /// production shape.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vram: Vec<VramPoint>,
}

/// Measurements stay reusable for 7 days.
pub const RESUME_LIFETIME_MS: u64 = 7 * 24 * 60 * 60 * 1000;

impl ProbeMeasurements {
    pub(crate) fn digest_for(profile: &CapacityProfile) -> String {
        let identity = profile.digest();
        if profile.backend == "omlx" {
            // Earlier automatic probes could label a multi-instance calibration
            // with the configured count. Only invalidate those calibration keys.
            super::digest(&["quip-omlx-calibration-v2", &identity])
        } else {
            identity
        }
    }

    /// Whether a run of `profile` at `now_ms` may reuse these measurements.
    pub fn reusable_for(&self, profile: &CapacityProfile, now_ms: TimestampMs) -> bool {
        self.profile_digest == Self::digest_for(profile)
            && now_ms >= self.measured_at_ms
            && now_ms - self.measured_at_ms < RESUME_LIFETIME_MS
            && if profile.backend == "omlx" {
                self.calibrations.len() >= 2
            } else {
                !self.vram.is_empty()
            }
    }
}

/// A Mac calibration's peak footprint at a prompt size.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalibrationPoint {
    pub prompt_tokens: u64,
    pub peak_bytes: u64,
}

/// Linux worker VRAM measured at a context size.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VramPoint {
    pub context_tokens: u64,
    pub bytes: u64,
    /// The GPU of a split the worker's memory was on, by its CUDA index;
    /// absent on one GPU, where the point is the whole worker's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cuda_index: Option<u32>,
}

impl ProbeRun {
    /// A run that has not finished: another request must wait for it.
    pub fn is_active(&self) -> bool {
        !self.phase.is_finished()
    }

    fn validate(&self) -> Result<(), &'static str> {
        if self.schema_version != CAPACITY_RECORD_SCHEMA_VERSION {
            return Err("unsupported probe run schema");
        }
        check_run_id(&self.run_id)?;
        if self.backend.is_empty() || self.model.is_empty() {
            return Err("probe run names no backend or model");
        }
        if self.updated_at_ms < self.started_at_ms {
            return Err("probe run timestamps are out of order");
        }
        if let Some(engine) = &self.engine
            && (engine.pid == 0
                || !engine.executable.is_absolute()
                || !engine.generation.is_absolute())
        {
            return Err("probe run engine identity is malformed");
        }
        for receipt in [&self.previous_receipt, &self.candidate]
            .into_iter()
            .flatten()
        {
            receipt.validate()?;
        }
        if self.phase == ProbePhase::Requested {
            return Err("a probe run is first recorded as pending");
        }
        if let Some(measurements) = &self.measurements
            && !super::bounded_text(&measurements.profile_digest)
        {
            return Err("probe run measurements are malformed");
        }
        Ok(())
    }
}

/// A measured receipt that is not live, from a dry run or a proposal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapacityCandidate {
    pub schema_version: u32,
    pub run_id: String,
    pub created_at_ms: TimestampMs,
    pub expires_at_ms: TimestampMs,
    pub receipt: CapacityReceipt,
}

impl CapacityCandidate {
    pub fn new(run_id: impl Into<String>, receipt: CapacityReceipt, created_at_ms: u64) -> Self {
        Self {
            schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
            run_id: run_id.into(),
            created_at_ms,
            expires_at_ms: created_at_ms.saturating_add(CANDIDATE_LIFETIME_MS),
            receipt,
        }
    }

    /// Whether the candidate can still be installed for `target`: it has not
    /// expired and its profile still matches.
    pub fn is_applicable(&self, target: &CapacityTarget, now_ms: TimestampMs) -> bool {
        now_ms < self.expires_at_ms
            && ProfileChanges::between(&self.receipt.profile, &target.profile, target.instances)
                .is_empty()
    }

    fn validate(&self) -> Result<(), &'static str> {
        if self.schema_version != CAPACITY_RECORD_SCHEMA_VERSION {
            return Err("unsupported capacity candidate schema");
        }
        check_run_id(&self.run_id)?;
        if self.expires_at_ms < self.created_at_ms {
            return Err("capacity candidate expires before it was created");
        }
        self.receipt.validate()
    }
}

/// What the daemon applied when it last launched an engine generation.
/// `quip probe` and the doctor compare it with the receipt to confirm that a
/// measurement took effect.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppliedCapacity {
    pub schema_version: u32,
    pub applied_at_ms: TimestampMs,
    pub backend: String,
    pub model: String,
    /// [`CapacityReceipt::digest`] of the receipt whose measurement set the
    /// generation's limits, or `None` when a pin or the fallback did.
    pub receipt_digest: Option<String>,
    /// The staged worker, independent of the ordinary per-chat receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<AppliedWorker>,
    pub context_tokens: u64,
    /// The engine instances the generation launched.
    pub instances: u32,
    pub automatic: bool,
    /// The effective ceiling's reason, as [`ContextCapacity::reason`] says.
    pub reason: String,
    /// The GPUs the generation launched on, by UUID in CUDA order, on a
    /// host whose driver lists more than one GPU; empty otherwise, and then
    /// left out, so a one-GPU host's record is unchanged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpus: Vec<String>,
    /// The other installed models the generation served beside `model`,
    /// each with the limits its own receipt or fallback gave it. Schema 1
    /// records have none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<AppliedModel>,
}

/// What a generation applied to one more model it served.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppliedModel {
    pub model: String,
    /// As [`AppliedCapacity::receipt_digest`], for this model's receipt.
    pub receipt_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<AppliedWorker>,
    pub context_tokens: u64,
    pub instances: u32,
    pub automatic: bool,
    pub reason: String,
}

/// Physical allocation of one verified llama.cpp worker. A shared pool
/// includes its safety margin. It is never a per-chat context limit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppliedWorker {
    pub sequences: u8,
    pub layout: Layout,
    pub kv_cache: KvCache,
    pub pool_tokens: u64,
    /// Identity of the actual staged preset, including devices and limits.
    pub preset_digest: String,
    /// Only a measured plan can name a validation in the GPU history.
    /// A dynamically sized worker has a preset but no such measurement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allocation_digest: Option<String>,
}

impl AppliedWorker {
    fn valid(&self, backend: &str, instances: u32, context: u64) -> bool {
        if backend != "llama.cpp"
            || instances != 1
            || !(1..=16).contains(&self.sequences)
            || !(super::plan::MINIMUM_CONTEXT..=quip_types::FULL_CONTEXT_TOKENS).contains(&context)
            || !self.pool_tokens.is_multiple_of(super::plan::GRANULARITY)
            || !valid_receipt_digest(Some(&self.preset_digest))
            || !valid_receipt_digest(self.allocation_digest.as_deref())
        {
            return false;
        }
        if self.layout == Layout::Shared && self.sequences > 1 {
            u32::try_from(self.pool_tokens)
                .ok()
                .and_then(|size| LinuxLayout::shared(self.sequences, self.kv_cache, size).ok())
                .and_then(LinuxLayout::usable_pool)
                .is_some_and(|usable| context <= usable)
        } else {
            context.is_multiple_of(256) && self.pool_tokens == context * u64::from(self.sequences)
        }
    }
}

/// The digest of the receipt `lookup` matched, when `capacity` used its
/// measurement, so a stale, ignored or unused receipt never reads as
/// applied.
fn applied_receipt(lookup: &ReceiptLookup, capacity: &ContextCapacity) -> Option<String> {
    match lookup {
        ReceiptLookup::Matched(receipt)
            if capacity.measured
                == Some(MeasuredCapacity {
                    tokens: receipt.context_tokens,
                    at_ms: receipt.measured_at_ms,
                }) =>
        {
            Some(receipt.digest())
        }
        _ => None,
    }
}

pub(super) fn valid_receipt_digest(digest: Option<&str>) -> bool {
    digest.is_none_or(|digest| {
        digest
            .strip_prefix("sha256:")
            .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
    })
}

impl AppliedCapacity {
    /// The record of a generation that launched `instances` engine
    /// instances with the limits in `capacity`, which were resolved from
    /// `lookup` for `profile`. The receipt is named only when it matched and
    /// `capacity` used its measurement, so a stale, ignored or unused
    /// receipt never reads as applied.
    pub fn new(
        profile: &CapacityProfile,
        lookup: &ReceiptLookup,
        capacity: &ContextCapacity,
        instances: u32,
        applied_at_ms: TimestampMs,
    ) -> Self {
        Self {
            schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
            applied_at_ms,
            backend: profile.backend.clone(),
            model: profile.model.clone(),
            receipt_digest: applied_receipt(lookup, capacity),
            worker: None,
            context_tokens: capacity.limit,
            instances,
            automatic: capacity.automatic,
            reason: capacity.reason(),
            gpus: Vec::new(),
            models: Vec::new(),
        }
    }

    /// Record the GPUs selected on a host listing several devices.
    pub(crate) fn on_gpus(mut self, gpus: Vec<String>) -> Self {
        self.gpus = gpus;
        self.with_schema()
    }

    /// Call after matching the staged preset to the exact selected worker.
    /// Neither this check nor sizing the pool constitutes a measured probe.
    #[cfg(any(test, all(target_os = "linux", target_arch = "x86_64")))]
    pub(crate) fn on_worker(mut self, worker: LinuxLayout, preset_digest: String) -> Self {
        self.worker = Some(AppliedWorker {
            sequences: worker.sequences(),
            layout: worker.layout,
            kv_cache: worker.kv_cache,
            pool_tokens: worker.shared_pool().map_or_else(
                || {
                    self.context_tokens
                        .saturating_mul(u64::from(worker.sequences()))
                },
                u64::from,
            ),
            preset_digest,
            allocation_digest: None,
        });
        self.with_schema()
    }

    /// Record the other models the generation served.
    pub fn serving(mut self, models: Vec<AppliedModel>) -> Self {
        self.models = models;
        self.with_schema()
    }

    fn with_schema(mut self) -> Self {
        self.schema_version =
            if self.models.is_empty() && self.gpus.is_empty() && self.worker.is_none() {
                CAPACITY_RECORD_SCHEMA_VERSION
            } else {
                APPLIED_CAPACITY_SCHEMA_VERSION
            };
        self
    }

    fn validate(&self) -> Result<(), &'static str> {
        match self.schema_version {
            // Early split builds already wrote GPU lists under schema 1.
            CAPACITY_RECORD_SCHEMA_VERSION if self.models.is_empty() && self.worker.is_none() => {}
            APPLIED_CAPACITY_SCHEMA_VERSION => {}
            _ => return Err("unsupported applied capacity schema"),
        }
        if self.backend.is_empty()
            || self.model.is_empty()
            || self.instances == 0
            || self.context_tokens < 2
            || !valid_receipt_digest(self.receipt_digest.as_deref())
            || self
                .worker
                .as_ref()
                .is_some_and(|w| !w.valid(&self.backend, self.instances, self.context_tokens))
            || self.models.len() > MAX_APPLIED_MODELS
            || self.models.iter().any(|model| {
                model.model.is_empty()
                    || model.model == self.model
                    || model.instances == 0
                    || model.context_tokens < 2
                    || !valid_receipt_digest(model.receipt_digest.as_deref())
                    || model.worker.as_ref().is_some_and(|w| {
                        !w.valid(&self.backend, model.instances, model.context_tokens)
                    })
            })
            || self.gpus.len() > 16
            || !self
                .gpus
                .iter()
                .all(|uuid| super::host::gpu::valid_uuid(uuid))
        {
            return Err("applied capacity record is malformed");
        }
        Ok(())
    }
}

impl AppliedModel {
    /// The record of one more model a generation served with `instances`
    /// instances and the limits in `capacity`, resolved from `lookup` for
    /// `profile`, as [`AppliedCapacity::new`] records the configured one.
    pub fn new(
        profile: &CapacityProfile,
        lookup: &ReceiptLookup,
        capacity: &ContextCapacity,
        instances: u32,
    ) -> Self {
        Self {
            model: profile.model.clone(),
            receipt_digest: applied_receipt(lookup, capacity),
            worker: None,
            context_tokens: capacity.limit,
            instances,
            automatic: capacity.automatic,
            reason: capacity.reason(),
        }
    }
}

/// The limits a generation ran with, as the history records them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapacityLimits {
    pub context_tokens: u64,
    pub instances: u32,
    pub automatic: bool,
    pub reason: String,
}

impl CapacityLimits {
    pub fn of(capacity: &ContextCapacity) -> Self {
        Self {
            context_tokens: capacity.limit,
            instances: capacity.instances,
            automatic: capacity.automatic,
            reason: super::probe::decision::record_text(
                &capacity.reason(),
                MAX_HISTORY_REASON_BYTES,
            ),
        }
    }

    fn validate(&self) -> Result<(), &'static str> {
        if self.context_tokens < 2
            || self.instances == 0
            || self.reason.len() > MAX_HISTORY_REASON_BYTES
        {
            return Err("capacity history limits are malformed");
        }
        Ok(())
    }
}

/// What a history entry records.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapacityEventKind {
    /// A probe wrote a receipt and production launched with it, or, while
    /// `quip engine stop` holds the engine, will at its next start.
    CapacityApplied,
}

/// One audit entry: summaries only, never prompts or backend output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapacityEvent {
    pub kind: CapacityEventKind,
    pub run_id: String,
    pub at_ms: TimestampMs,
    pub backend: String,
    pub model: String,
    /// The limits production had before the run, when it knew them.
    pub before: Option<CapacityLimits>,
    pub after: CapacityLimits,
    /// The engine stays stopped, so `after` applies at its next start.
    #[serde(default)]
    pub applies_at_next_start: bool,
}

impl CapacityEvent {
    fn validate(&self) -> Result<(), &'static str> {
        check_run_id(&self.run_id)?;
        if self.backend.is_empty() || self.model.is_empty() {
            return Err("capacity history entry is malformed");
        }
        if let Some(before) = &self.before {
            before.validate()?;
        }
        self.after.validate()
    }
}

/// `capacity/history.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapacityHistory {
    pub schema_version: u32,
    pub events: Vec<CapacityEvent>,
}

impl CapacityHistory {
    fn validate(&self) -> Result<(), &'static str> {
        if self.schema_version != CAPACITY_RECORD_SCHEMA_VERSION {
            return Err("unsupported capacity history schema");
        }
        if self.events.len() > CAPACITY_HISTORY_ENTRIES {
            return Err("capacity history has too many entries");
        }
        self.events.iter().try_for_each(CapacityEvent::validate)
    }
}

/// Add `event` to `capacity/history.json`, keeping the newest
/// [`CAPACITY_HISTORY_ENTRIES`]. A history this build cannot read is
/// replaced rather than blocking the record of what was applied.
pub fn append_capacity_event(state_dir: &Path, event: CapacityEvent) -> io::Result<()> {
    event.validate().map_err(invalid_input)?;
    let mut history = read_capacity_history(state_dir)
        .ok()
        .flatten()
        .unwrap_or_default();
    history.schema_version = CAPACITY_RECORD_SCHEMA_VERSION;
    history.events.push(event);
    let excess = history
        .events
        .len()
        .saturating_sub(CAPACITY_HISTORY_ENTRIES);
    history.events.drain(..excess);
    loop {
        match write_record(
            &state_dir.join(RECEIPT_DIRECTORY),
            HISTORY_FILE,
            &history,
            MAX_CAPACITY_HISTORY_BYTES,
            CapacityHistory::validate,
        ) {
            Err(error)
                if error.kind() == io::ErrorKind::InvalidInput && history.events.len() > 1 =>
            {
                history.events.remove(0);
            }
            result => return result,
        }
    }
}

pub fn read_capacity_history(state_dir: &Path) -> io::Result<Option<CapacityHistory>> {
    read_record(
        &state_dir.join(RECEIPT_DIRECTORY),
        HISTORY_FILE,
        MAX_CAPACITY_HISTORY_BYTES,
        CapacityHistory::validate,
    )
}

/// `<state>/capacity/report-<backend>-<model>.json`.
pub fn report_path(state_dir: &Path, backend: &str, model: &str) -> PathBuf {
    state_dir
        .join(RECEIPT_DIRECTORY)
        .join(report_name(backend, model))
}

fn report_name(backend: &str, model: &str) -> String {
    format!("report-{}.json", profile_file_stem(backend, model))
}

fn full_profile_name(profile: &CapacityProfile) -> String {
    let key = profile.digest();
    format!("full-profile-{}.json", key.trim_start_matches("sha256:"))
}

/// Each device selection can have its own 1M report. Its filename
/// contains only a digest. Remove a profile only when both the stored
/// identity and the digest identify this backend and model.
pub(crate) fn full_profile_files(
    directory: &Directory,
    backend: &str,
    model: &str,
) -> io::Result<Vec<String>> {
    let mut matching = Vec::new();
    for item in std::fs::read_dir(directory.path())? {
        let Ok(name) = item?.file_name().into_string() else {
            continue;
        };
        if name.starts_with("full-profile-")
            && name.ends_with(".json")
            && let Ok(Some(bytes)) = directory.read(&name, MAX_CAPACITY_REPORT_BYTES)
            && let Ok(report) = decode_record(&bytes, CapacityProbeReport::validate)
            && report.profile.backend == backend
            && report.profile.model == model
            && full_profile_name(&report.profile) == name
        {
            matching.push(name);
        }
    }
    Ok(matching)
}

pub(super) fn read_full_context_profile(
    state_dir: &Path,
    profile: &CapacityProfile,
) -> io::Result<Option<CapacityProbeReport>> {
    let report = read_named_report(
        state_dir,
        &profile.backend,
        &profile.model,
        &full_profile_name(profile),
    )?;
    Ok(report.filter(|report| &report.profile == profile))
}

/// Keep trial reports apart from ordinary measurements. A user can inspect
/// the trial without losing the evidence for the active receipt.
pub(crate) fn write_full_context_report(
    state_dir: &Path,
    report: &CapacityProbeReport,
) -> io::Result<PathBuf> {
    let name = format!(
        "full-{}",
        report_name(&report.profile.backend, &report.profile.model)
    );
    let directory = state_dir.join(RECEIPT_DIRECTORY);
    // The CLI checks the latest report against its run ID. Admission only
    // reads the exact profile, published last. A later trial on one GPU
    // therefore leaves the evidence for a two-GPU launch intact.
    for file in [&name, &full_profile_name(&report.profile)] {
        write_record(
            &directory,
            file,
            report,
            MAX_CAPACITY_REPORT_BYTES,
            CapacityProbeReport::validate,
        )?;
    }
    Ok(directory.join(name))
}

pub fn read_full_context_report(
    state_dir: &Path,
    backend: &str,
    model: &str,
) -> io::Result<Option<CapacityProbeReport>> {
    let name = format!("full-{}", report_name(backend, model));
    read_named_report(state_dir, backend, model, &name)
}

/// Replace the report for its profile's backend and model.
pub fn write_report(state_dir: &Path, report: &CapacityProbeReport) -> io::Result<PathBuf> {
    let name = report_name(&report.profile.backend, &report.profile.model);
    write_record(
        &state_dir.join(RECEIPT_DIRECTORY),
        &name,
        report,
        MAX_CAPACITY_REPORT_BYTES,
        CapacityProbeReport::validate,
    )?;
    Ok(report_path(
        state_dir,
        &report.profile.backend,
        &report.profile.model,
    ))
}

/// Read the report for `backend` and `model`. A report whose profile names
/// another backend or model, such as one copied from another file, is
/// refused.
pub fn read_report(
    state_dir: &Path,
    backend: &str,
    model: &str,
) -> io::Result<Option<CapacityProbeReport>> {
    read_named_report(state_dir, backend, model, &report_name(backend, model))
}

fn read_named_report(
    state_dir: &Path,
    backend: &str,
    model: &str,
    name: &str,
) -> io::Result<Option<CapacityProbeReport>> {
    let report: Option<CapacityProbeReport> = read_record(
        &state_dir.join(RECEIPT_DIRECTORY),
        name,
        MAX_CAPACITY_REPORT_BYTES,
        CapacityProbeReport::validate,
    )?;
    if report
        .as_ref()
        .is_some_and(|report| report.profile.backend != backend || report.profile.model != model)
    {
        return Err(invalid_data(
            "capacity report names another backend or model",
        ));
    }
    Ok(report)
}

pub fn write_probe_run(state_dir: &Path, run: &ProbeRun) -> io::Result<()> {
    write_record(
        &state_dir.join(RECEIPT_DIRECTORY),
        PROBE_RUN_FILE,
        run,
        MAX_PROBE_RUN_BYTES,
        ProbeRun::validate,
    )
}

pub fn read_probe_run(state_dir: &Path) -> io::Result<Option<ProbeRun>> {
    read_record(
        &state_dir.join(RECEIPT_DIRECTORY),
        PROBE_RUN_FILE,
        MAX_PROBE_RUN_BYTES,
        ProbeRun::validate,
    )
}

/// `<state>/capacity/candidates/<run>.json`.
pub fn write_candidate(state_dir: &Path, candidate: &CapacityCandidate) -> io::Result<PathBuf> {
    check_run_id(&candidate.run_id).map_err(invalid_input)?;
    let directory = candidates(state_dir);
    let name = format!("{}.json", candidate.run_id);
    write_record(
        &directory,
        &name,
        candidate,
        MAX_CANDIDATE_BYTES,
        CapacityCandidate::validate,
    )?;
    Ok(directory.join(name))
}

pub fn read_candidate(state_dir: &Path, run_id: &str) -> io::Result<Option<CapacityCandidate>> {
    check_run_id(run_id).map_err(invalid_input)?;
    let candidate: Option<CapacityCandidate> = read_record(
        &candidates(state_dir),
        &format!("{run_id}.json"),
        MAX_CANDIDATE_BYTES,
        CapacityCandidate::validate,
    )?;
    if candidate
        .as_ref()
        .is_some_and(|candidate| candidate.run_id != run_id)
    {
        return Err(invalid_data("capacity candidate names another run"));
    }
    Ok(candidate)
}

fn candidates(state_dir: &Path) -> PathBuf {
    state_dir.join(RECEIPT_DIRECTORY).join(CANDIDATE_DIRECTORY)
}

pub fn write_applied(state_dir: &Path, applied: &AppliedCapacity) -> io::Result<()> {
    write_record(
        &state_dir.join(RECEIPT_DIRECTORY),
        APPLIED_FILE,
        applied,
        MAX_APPLIED_CAPACITY_BYTES,
        AppliedCapacity::validate,
    )
}

pub fn read_applied(state_dir: &Path) -> io::Result<Option<AppliedCapacity>> {
    read_record(
        &state_dir.join(RECEIPT_DIRECTORY),
        APPLIED_FILE,
        MAX_APPLIED_CAPACITY_BYTES,
        AppliedCapacity::validate,
    )
}

/// Run IDs name candidate files, so they are short and filename-safe.
pub(super) fn check_run_id(run_id: &str) -> Result<(), &'static str> {
    if run_id.is_empty()
        || run_id.len() > 64
        || !run_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err("probe run ID is malformed");
    }
    Ok(())
}

pub(crate) fn write_record<T: Serialize>(
    directory: &Path,
    name: &str,
    record: &T,
    max: usize,
    validate: impl FnOnce(&T) -> Result<(), &'static str>,
) -> io::Result<()> {
    let bytes = record_bytes(record, max, validate)?;
    Directory::create(directory)
        .map_err(settings_io)?
        .write(name, &bytes, || Ok(()))
        .map_err(settings_io)
}

pub(super) fn record_bytes<T: Serialize>(
    record: &T,
    max: usize,
    validate: impl FnOnce(&T) -> Result<(), &'static str>,
) -> io::Result<Vec<u8>> {
    validate(record).map_err(invalid_input)?;
    let value = serde_json::to_value(record)?;
    check_bounds(&value, 0).map_err(invalid_input)?;
    let bytes = serde_json::to_vec_pretty(&value)?;
    if bytes.len() > max {
        return Err(invalid_input("capacity record exceeds its size limit"));
    }
    Ok(bytes)
}

pub(crate) fn read_record<T: DeserializeOwned>(
    directory: &Path,
    name: &str,
    max: usize,
    validate: impl FnOnce(&T) -> Result<(), &'static str>,
) -> io::Result<Option<T>> {
    let Some(directory) = Directory::open(directory).map_err(settings_io)? else {
        return Ok(None);
    };
    let Some(bytes) = directory.read(name, max).map_err(settings_io)? else {
        return Ok(None);
    };
    decode_record(&bytes, validate).map(Some)
}

/// A record file's bytes, read without its format's limits, so that a
/// reader can learn which format it is before applying them.
pub(crate) enum RecordBytes {
    Missing,
    /// The file is larger than the reader's cap and was not read.
    Oversize,
    Read(Vec<u8>),
}

/// The bytes of record `name` under `directory` when it holds at most
/// `max` of them. The file must be owner-only, as for [`read_record`].
pub(crate) fn read_record_bytes(
    directory: &Path,
    name: &str,
    max: usize,
) -> io::Result<RecordBytes> {
    let Some(directory) = Directory::open(directory).map_err(settings_io)? else {
        return Ok(RecordBytes::Missing);
    };
    let read = directory
        .read_unless(name, max, |key| key.size > max as u64)
        .map_err(settings_io)?;
    Ok(match read {
        None => RecordBytes::Missing,
        Some((_, None)) => RecordBytes::Oversize,
        Some((_, Some(bytes))) => RecordBytes::Read(bytes),
    })
}

/// Decode and validate a record from `bytes` that a reader has already
/// held to the record's size limit, with the bounds every record keeps.
pub(crate) fn decode_record<T: DeserializeOwned>(
    bytes: &[u8],
    validate: impl FnOnce(&T) -> Result<(), &'static str>,
) -> io::Result<T> {
    let value: Value =
        serde_json::from_slice(bytes).map_err(|_| invalid_data("malformed capacity record"))?;
    check_bounds(&value, 0).map_err(invalid_data)?;
    let record: T = serde_json::from_value(value).map_err(|error| {
        // Name an unknown field, which a newer build may have written, but
        // never quote a value.
        let message = error.to_string();
        if message.starts_with("unknown field") {
            invalid_data(
                message
                    .split(", expected")
                    .next()
                    .unwrap_or("unknown field"),
            )
        } else {
            invalid_data("capacity record has missing or invalid fields")
        }
    })?;
    validate(&record).map_err(invalid_data)?;
    Ok(record)
}

/// Text stays short and free of control characters, field names are short
/// identifiers, and lists and nesting stay bounded, whatever a record type
/// allows. A field name can reach an error message, so it is checked before
/// the record is decoded.
fn check_bounds(value: &Value, depth: usize) -> Result<(), &'static str> {
    if depth > MAX_RECORD_DEPTH {
        return Err("capacity record nests too deeply");
    }
    match value {
        Value::String(text)
            if text.len() > MAX_RECORD_TEXT_BYTES || text.chars().any(char::is_control) =>
        {
            Err("capacity record text is too long or has control characters")
        }
        Value::Array(items) if items.len() > MAX_RECORD_LIST => {
            Err("capacity record list is too long")
        }
        Value::Array(items) => items
            .iter()
            .try_for_each(|item| check_bounds(item, depth + 1)),
        Value::Object(fields) => fields.iter().try_for_each(|(key, item)| {
            if key.is_empty()
                || key.len() > 64
                || !key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            {
                return Err("capacity record field name is malformed");
            }
            check_bounds(item, depth + 1)
        }),
        _ => Ok(()),
    }
}

fn invalid_input(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
pub(super) mod tests {
    use super::{super::tests::profile, *};
    use std::os::unix::fs::MetadataExt;

    const RUN: &str = "01a2b3c4-d5e6-7f80-9a1b-2c3d4e5f6071";
    // 2026-12-09T00:00:00Z
    const AT: TimestampMs = 1_796_774_400_000;

    pub(in crate::capacity) fn report() -> CapacityProbeReport {
        let facts = vec![
            HostFact::new("os", "macos"),
            HostFact::new("arch", "aarch64"),
            HostFact::new("hw.memsize", "137438953472"),
        ];
        let mut validate = ProbeStep::new(ProbeStepKind::Validate, ProbeStepOutcome::Passed);
        validate.context_tokens = Some(589_824);
        validate.prompt_tokens = Some(588_800);
        validate.min_free_percent = Some(14);
        let mut rejected = ProbeStep::new(ProbeStepKind::Validate, ProbeStepOutcome::GuardRejected);
        rejected.context_tokens = Some(622_592);
        rejected.estimated_bytes = Some(85_886_240_067);
        rejected.limit_bytes = Some(84_337_374_973);
        let mut load = ProbeStep::new(ProbeStepKind::Load, ProbeStepOutcome::Passed);
        load.resident_bytes = Some(62_706_434_048);
        load.duration_ms = Some(20_700);
        load.placement = Some(PlacementFacts {
            verdict: PlacementVerdict::Full,
            signals: vec![PlacementSignal::MemoryReport, PlacementSignal::RssFile],
            worker_vram_bytes: Some(24_058_068_992),
            expected_vram_bytes: None,
            rss_file_bytes: Some(590_558_003),
            gpu_free_bytes: Some(1_155_530_752),
        });
        load.load = Some(ProbeLoad {
            cold: Some(false),
            read_bytes: Some(0),
            predicted: Some(PredictedLoad::Unknown),
            file_bytes: Some(30_615_031_392),
            ..ProbeLoad::default()
        });
        CapacityProbeReport {
            rows: None,
            schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
            run_id: RUN.into(),
            probe_version: 1,
            build: crate::build_identity().to_string(),
            measured_at_ms: AT,
            duration_ms: 512_000,
            profile: CapacityProfile {
                host: fingerprint(&facts),
                ..profile()
            },
            host_facts: facts,
            conditions: ProbeConditions {
                free_percent_start: Some(81),
                ..ProbeConditions::default()
            },
            steps: vec![load, rejected, validate],
            memory_model: Some(MemoryModel {
                resident_bytes: 62_706_434_048,
                bytes_per_token: 46_080,
                guard_bytes_per_token: None,
            }),
            vram_model: Some(VramFit {
                weights_gpu_bytes: 17_644_137_984,
                projector_bytes: 899_263_424,
                overhead_points: vec![OverheadPoint {
                    context_tokens: 8_192,
                    bytes: 704_643_072,
                }],
                bytes_per_token: 27_566,
            }),
            decision: ProbeDecision {
                context_tokens: 589_824,
                output_tokens: 32_768,
                instances: 1,
                parallel: 1,
                quantization: None,
                ple_ssd_offload: false,
                limited_by: "guard admission at probe-time memory".into(),
                reasons: Vec::new(),
            },
            alternatives: vec![ProbeAlternative {
                instances: Some(2),
                ple_ssd_offload: None,
                quantization: None,
                available: false,
                measured: false,
                context_tokens: None,
                reason: Some(
                    "a second resident copy needs 58.4 GiB more than this Mac can spare".into(),
                ),
                resident_bytes: None,
            }],
            quantizations: vec![QuantizationCandidate {
                tier: "Q4_K_M".into(),
                quality_rank: 2,
                downloadable: false,
                eligible: false,
                predicted_context_tokens: None,
                reason: Some("23,156 MiB at 8,192 tokens; 23,010 MiB available".into()),
            }],
            devices: Vec::new(),
            tensor_split: Vec::new(),
            pipeline: None,
        }
    }

    fn linux_full_report() -> CapacityProbeReport {
        use quip_types::{FULL_CONTEXT_MIN_INPUT, FULL_CONTEXT_OUTPUT, FULL_CONTEXT_TOKENS};

        let mut trial = report();
        trial.host_facts = vec![HostFact::new("os", "linux")];
        trial.profile.host = fingerprint(&trial.host_facts);
        trial.profile.backend = "llama.cpp".into();
        trial.profile.backend_revision = "b13085".into();
        trial.decision.context_tokens = FULL_CONTEXT_TOKENS;
        trial.decision.output_tokens = FULL_CONTEXT_OUTPUT;
        let mut load = ProbeStep::new(ProbeStepKind::Load, ProbeStepOutcome::Passed);
        load.context_tokens = Some(FULL_CONTEXT_TOKENS);
        load.effective_context_tokens = Some(FULL_CONTEXT_TOKENS);
        load.placement = trial.steps[0].placement.clone();
        load.min_gpu_free_bytes = Some(1 << 30);
        load.min_host_available_bytes = Some(8 << 30);
        let mut recall = ProbeStep::new(ProbeStepKind::Validate, ProbeStepOutcome::Passed);
        recall.min_gpu_free_bytes = load.min_gpu_free_bytes;
        recall.min_host_available_bytes = load.min_host_available_bytes;
        recall.context_tokens = Some(FULL_CONTEXT_TOKENS);
        recall.prompt_tokens = Some(FULL_CONTEXT_MIN_INPUT);
        recall.full_context = Some(FullContextUsage {
            backend_input: FULL_CONTEXT_MIN_INPUT,
            output_limit: FULL_CONTEXT_OUTPUT,
            generated: 17,
        });
        trial.steps = vec![load, recall];
        trial
    }

    #[test]
    fn linux_full_context_needs_both_reserves_during_load_and_recall() {
        let mut trial = linux_full_report();
        assert!(trial.full_context_passed());
        for index in [0, 1] {
            for gpu in [None, Some((1 << 30) - 1)] {
                let mut missing = trial.clone();
                missing.steps[index].min_gpu_free_bytes = gpu;
                assert!(!missing.full_context_passed());
            }
            for host in [None, Some((8 << 30) - 1)] {
                let mut missing = trial.clone();
                missing.steps[index].min_host_available_bytes = host;
                assert!(!missing.full_context_passed());
            }
        }
        trial.steps[0].placement = None;
        assert!(!trial.full_context_passed());
        // Older reports recorded post-load placement outside the watch.
        let mut placement = report().steps[0].placement.clone().unwrap();
        placement.gpu_free_bytes = Some((1 << 30) - 1);
        trial.steps[0].placement = Some(placement);
        assert!(!trial.full_context_passed());
    }

    #[test]
    fn a_full_context_fit_needs_a_post_load_reserve_for_each_gpu_in_the_profile() {
        let mut trial = linux_full_report();
        trial.profile.backend_revision.push_str(" gpus:2-01234567");
        assert!(!trial.full_context_passed());
        let reading = |cuda_index, free_mib| ProbeDeviceMemory {
            cuda_index,
            model: None,
            context: None,
            compute: None,
            worker_mib: None,
            free_mib,
        };
        let first = reading(0, Some(16_384));
        let second = reading(1, Some(1_024));
        trial.steps[0].device_memory = vec![first, second];
        assert!(trial.full_context_passed());
        for rows in [
            vec![first],
            vec![first, first],
            vec![second, first],
            vec![first, reading(1, None)],
            vec![first, reading(1, Some(1_023))],
            vec![first, second, reading(2, Some(1_024))],
        ] {
            trial.steps[0].device_memory = rows;
            assert!(!trial.full_context_passed());
        }
    }

    fn receipt(tokens: u64) -> CapacityReceipt {
        CapacityReceipt::new(profile(), tokens, AT, "quip-probe v1 fixture")
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().mode() & 0o777
    }

    /// A run validated its own profile and the profile of an alternative
    /// in the other memory mode it validated, and nothing else.
    #[test]
    fn a_report_validated_its_profile_and_its_validated_alternative() {
        let mut report = report();
        let own = report.profile.clone();
        let offloaded = CapacityProfile {
            ple_ssd_offload: true,
            ..own.clone()
        };
        assert!(report.validated(&own));
        assert!(!report.validated(&offloaded));
        let offload = |instances: u32, measured: bool| ProbeAlternative {
            instances: Some(instances),
            ple_ssd_offload: Some(true),
            quantization: None,
            available: true,
            measured,
            context_tokens: Some(917_504),
            reason: None,
            resident_bytes: Some(39_664_628_204),
        };
        // Predicted, not validated.
        report.alternatives = vec![offload(1, false)];
        assert!(!report.validated(&offloaded));
        report.alternatives = vec![offload(1, true), offload(2, false)];
        assert!(report.validated(&offloaded));
        assert!(!report.validated(&CapacityProfile {
            instances: 2,
            ..offloaded.clone()
        }));
        // Another host's or model's profile is not this run's.
        assert!(!report.validated(&CapacityProfile {
            host: "sha256:another".into(),
            ..offloaded
        }));
        assert!(!report.validated(&CapacityProfile {
            weights: "other/weights@2".into(),
            ..own
        }));
    }

    /// A pinned count is what the decision measured; the recommendation is
    /// the largest count the alternatives allow with nothing against it.
    #[test]
    fn the_recommended_count_comes_from_the_alternatives_not_the_pin() {
        let mut report = report();
        // Only an unavailable second instance: the measured count stands.
        assert_eq!(report.recommended_instances(), 1);
        let count = |instances: u32, available: bool, reason: Option<&str>| ProbeAlternative {
            instances: Some(instances),
            ple_ssd_offload: None,
            quantization: None,
            available,
            measured: true,
            context_tokens: available.then_some(403_456),
            reason: reason.map(Into::into),
            resident_bytes: None,
        };
        report.alternatives = vec![
            count(1, true, None),
            count(2, true, None),
            count(3, true, Some("below half of 1,048,576")),
            count(4, false, Some("4 resident copies need 234.0 GiB")),
            ProbeAlternative {
                instances: None,
                ple_ssd_offload: Some(true),
                ..count(5, true, None)
            },
        ];
        assert_eq!(report.decision.instances, 1);
        assert_eq!(report.recommended_instances(), 2);
    }

    #[test]
    fn reports_round_trip_privately_and_keep_their_host_facts() {
        let (_root, state) = super::super::tests::state();
        assert!(
            read_report(&state, "omlx", "qwen4-abliterated")
                .unwrap()
                .is_none()
        );
        let report = report();
        assert!(report.facts_match_profile());
        let path = write_report(&state, &report).unwrap();
        assert_eq!(
            path,
            state.join("capacity/report-omlx-qwen4-abliterated.json")
        );
        assert_eq!(mode(&path), 0o600);
        assert_eq!(
            read_report(&state, "omlx", "qwen4-abliterated").unwrap(),
            Some(report.clone())
        );
        // Absent optional parts are omitted from the file.
        let minimal = CapacityProbeReport {
            conditions: ProbeConditions::default(),
            steps: Vec::new(),
            memory_model: None,
            vram_model: None,
            alternatives: Vec::new(),
            quantizations: Vec::new(),
            ..report
        };
        write_report(&state, &minimal).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        for absent in ["conditions", "steps", "memory_model", "alternatives"] {
            assert!(!text.contains(absent), "{text}");
        }
        assert_eq!(
            read_report(&state, "omlx", "qwen4-abliterated").unwrap(),
            Some(minimal)
        );
    }

    #[test]
    fn linux_usage_matches_the_same_cards_throughout_a_probe() {
        let mut report = linux_full_report();
        report.profile.backend_revision.push_str(" gpus:2-01234567");
        report.steps[0].device_memory = (0..2)
            .map(|cuda_index| ProbeDeviceMemory {
                cuda_index,
                model: None,
                context: None,
                compute: None,
                worker_mib: Some(22_000),
                free_mib: Some(1_200),
            })
            .collect();
        let original = report.clone();
        report.schema_version = CAPACITY_REPORT_SCHEMA_VERSION;
        for step in &mut report.steps {
            step.linux_usage = Some(ProbeLinuxUsage {
                samples: 2,
                devices: vec![ProbeGpuUsage::default(); 2],
                ..Default::default()
            });
        }
        assert!(report.validate().is_ok());
        let mut changed = report.clone();
        changed.profile.backend_revision = "revision gpus:1-01234567".into();
        assert!(changed.validate().is_err());
        changed.profile.backend_revision = "revision".into();
        changed.steps[1].linux_usage.as_mut().unwrap().devices.pop();
        assert!(changed.validate().is_err());
        changed.steps[1]
            .linux_usage
            .as_mut()
            .unwrap()
            .devices
            .clear();
        assert!(changed.validate().is_ok());
        report.finish_usage();
        assert_eq!(report, original);
        assert!(report.full_context_passed());
    }

    #[test]
    fn removing_all_optional_readings_preserves_a_nearly_full_report() {
        let (_root, state) = super::super::tests::state();
        let mut report = report();
        report.profile.backend = "llama.cpp".into();
        report.profile.ple_ssd_offload = false;
        report.decision.reasons = vec!["x".repeat(3000); 18];
        while serde_json::to_vec_pretty(&report).unwrap().len() < MAX_CAPACITY_REPORT_BYTES - 2000 {
            report.decision.reasons.push("x".repeat(1500));
        }
        let original = report.clone();
        report.steps.last_mut().unwrap().linux_usage = Some(ProbeLinuxUsage {
            samples: 3,
            devices: vec![
                ProbeGpuUsage {
                    min_free_mib: Some(1_234),
                    initial_owned_mib: Some(0),
                    peak_owned_mib: Some(22_999),
                    peak_temperature_c: Some(73),
                };
                16
            ],
            ..Default::default()
        });
        assert!(serde_json::to_vec_pretty(&report).unwrap().len() > MAX_CAPACITY_REPORT_BYTES);
        report.finish_usage();
        assert_eq!(report, original);
        write_report(&state, &report).unwrap();
    }

    #[test]
    fn linux_signals_stay_with_their_step_and_do_not_crowd_out_decisions() {
        let (_root, state) = super::super::tests::state();
        let mut report = report();
        report.profile.backend = "llama.cpp".into();
        report.profile.ple_ssd_offload = false;
        let mut step = ProbeStep::new(ProbeStepKind::Validate, ProbeStepOutcome::Passed);
        step.linux_usage = Some(ProbeLinuxUsage {
            samples: 12,
            worker_rss_anon_peak_bytes: Some(64_000_000),
            swap_in_pages: Some(0),
            swap_out_pages: None,
            devices: vec![
                ProbeGpuUsage {
                    min_free_mib: Some(1_260),
                    initial_owned_mib: Some(21_800),
                    peak_owned_mib: Some(21_865),
                    peak_temperature_c: Some(72),
                };
                8
            ],
        });
        report.steps = (0..64)
            .map(|i| ProbeStep {
                duration_ms: Some(i),
                ..step.clone()
            })
            .collect();
        let original = report.clone();
        assert!(report.validate().is_err());
        report.finish_usage();
        assert_eq!(report.schema_version, CAPACITY_REPORT_SCHEMA_VERSION);
        assert!(report.steps[0].linux_usage.is_none());
        assert_eq!(report.steps.last(), original.steps.last());
        assert_eq!(report.steps.len(), original.steps.len());
        for (new, old) in report.steps.iter().zip(&original.steps) {
            assert_eq!(new.duration_ms, old.duration_ms);
        }
        let path = write_report(&state, &report).unwrap();
        assert!(std::fs::metadata(path).unwrap().len() <= MAX_CAPACITY_REPORT_BYTES as u64);
        assert_eq!(
            read_report(&state, &report.profile.backend, &report.profile.model)
                .unwrap()
                .as_ref(),
            Some(&report)
        );
        for issue in 0..4 {
            let mut broken = report.clone();
            let usage = broken
                .steps
                .last_mut()
                .unwrap()
                .linux_usage
                .as_mut()
                .unwrap();
            match issue {
                0 => usage.samples = 0,
                1 => usage.devices[0].peak_owned_mib = Some(1),
                2 => usage.devices.resize(17, ProbeGpuUsage::default()),
                _ => broken.schema_version = CAPACITY_REPORT_SCHEMA_VERSION + 1,
            }
            assert!(write_report(&state, &broken).is_err());
        }
    }

    #[test]
    fn records_over_their_size_limit_are_refused_both_ways() {
        let (_root, state) = super::super::tests::state();
        let mut large = report();
        let mut step = ProbeStep::new(ProbeStepKind::Validate, ProbeStepOutcome::Passed);
        step.detail = Some("x".repeat(MAX_RECORD_TEXT_BYTES));
        large.steps = vec![step; 20];
        let error = write_report(&state, &large).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("size limit"), "{error}");
        assert!(!report_path(&state, "omlx", "qwen4-abliterated").exists());

        // A file over the limit from another writer is unusable, not truncated.
        let directory = Directory::create(&state.join("capacity")).unwrap();
        let mut bytes = serde_json::to_vec(&report()).unwrap();
        bytes.resize(MAX_CAPACITY_REPORT_BYTES + 1, b' ');
        directory
            .write("report-omlx-qwen4-abliterated.json", &bytes, || Ok(()))
            .unwrap();
        assert!(read_report(&state, "omlx", "qwen4-abliterated").is_err());

        // Long text, long lists and control characters are refused too.
        let mut text = report();
        text.decision.limited_by = "y".repeat(MAX_RECORD_TEXT_BYTES + 1);
        assert!(write_report(&state, &text).is_err());
        let mut list = report();
        list.alternatives = vec![list.alternatives[0].clone(); MAX_RECORD_LIST + 1];
        assert!(write_report(&state, &list).is_err());
        let mut control = report();
        control.build = "quip\n0.1".into();
        assert!(write_report(&state, &control).is_err());
    }

    #[test]
    fn records_with_unknown_fields_or_versions_are_rejected_by_name() {
        let (_root, state) = super::super::tests::state();
        let directory = Directory::create(&state.join("capacity")).unwrap();
        let mut value = serde_json::to_value(report()).unwrap();
        value["steps"][0]["future_signal"] = 1.into();
        directory
            .write(
                "report-omlx-qwen4-abliterated.json",
                &serde_json::to_vec(&value).unwrap(),
                || Ok(()),
            )
            .unwrap();
        let error = read_report(&state, "omlx", "qwen4-abliterated").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("future_signal"), "{error}");

        let mut applied = serde_json::to_value(applied()).unwrap();
        applied["schema_version"] = (APPLIED_CAPACITY_SCHEMA_VERSION + 1).into();
        directory
            .write(
                "applied.json",
                &serde_json::to_vec(&applied).unwrap(),
                || Ok(()),
            )
            .unwrap();
        assert!(read_applied(&state).is_err());
        let mut applied = serde_json::to_value(self::applied()).unwrap();
        applied["generation"] = "next".into();
        directory
            .write(
                "applied.json",
                &serde_json::to_vec(&applied).unwrap(),
                || Ok(()),
            )
            .unwrap();
        let error = read_applied(&state).unwrap_err();
        assert!(error.to_string().contains("generation"), "{error}");
        // A value is never quoted in the error.
        directory
            .write(
                "applied.json",
                br#"{"schema_version":"secret-value"}"#,
                || Ok(()),
            )
            .unwrap();
        assert!(
            !read_applied(&state)
                .unwrap_err()
                .to_string()
                .contains("secret-value")
        );
        // A field name that is not an identifier is refused before it can
        // be named, so no control character reaches the message.
        for name in ["\u{1b}[2Jx", "future field", "", &"x".repeat(65)] {
            let mut applied = serde_json::to_value(self::applied()).unwrap();
            applied[name] = 1.into();
            directory
                .write(
                    "applied.json",
                    &serde_json::to_vec(&applied).unwrap(),
                    || Ok(()),
                )
                .unwrap();
            let error = read_applied(&state).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                error.to_string(),
                "capacity record field name is malformed",
                "{name:?}"
            );
        }
    }

    #[test]
    fn full_context_reports_survive_another_device_selection() {
        let (_root, state) = super::super::tests::state();
        let first = linux_full_report();
        let mut other = first.clone();
        other.profile.backend_revision.push_str(" gpus:1-01234567");
        write_full_context_report(&state, &first).unwrap();
        write_full_context_report(&state, &other).unwrap();
        for trial in [&first, &other] {
            let saved = read_full_context_profile(&state, &trial.profile)
                .unwrap()
                .unwrap();
            assert_eq!(&saved, trial);
        }
        let latest =
            read_full_context_report(&state, &other.profile.backend, &other.profile.model).unwrap();
        assert_eq!(latest, Some(other));
    }

    #[test]
    fn removal_matches_all_device_profiles_only_for_the_selected_model() {
        let (_root, state) = super::super::tests::state();
        let first = linux_full_report();
        let mut second = first.clone();
        second.profile.backend_revision.push_str(" gpus:1-01234567");
        let mut other = first.clone();
        other.profile.model = "qwen4-standard".into();
        for trial in [&first, &second, &other] {
            write_full_context_report(&state, trial).unwrap();
        }
        let directory = Directory::open(&state.join(RECEIPT_DIRECTORY))
            .unwrap()
            .unwrap();
        let copy = format!("full-profile-{}.json", "0".repeat(64));
        directory
            .write(&copy, &serde_json::to_vec(&first).unwrap(), || Ok(()))
            .unwrap();
        let model = &first.profile.model;
        let mut matches = full_profile_files(&directory, "llama.cpp", model).unwrap();
        matches.sort();
        let mut expected = [
            full_profile_name(&first.profile),
            full_profile_name(&second.profile),
        ];
        expected.sort();
        assert_eq!(matches, expected);
        assert!(
            full_profile_files(&directory, "omlx", model)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_report_is_read_only_under_its_own_backend_and_model() {
        let (_root, state) = super::super::tests::state();
        write_report(&state, &report()).unwrap();
        let copy = report_path(&state, "omlx", "qwen4-standard");
        std::fs::copy(report_path(&state, "omlx", "qwen4-abliterated"), &copy).unwrap();
        let error = read_report(&state, "omlx", "qwen4-standard").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            error.to_string(),
            "capacity report names another backend or model"
        );
        assert!(read_report(&state, "omlx", "qwen4-abliterated").is_ok());
        // Names that share a file name are still told apart.
        let mut slashed = report();
        slashed.profile.model = "fixture/qwen4".into();
        slashed.decision.limited_by = "another model".into();
        write_report(&state, &slashed).unwrap();
        let error = read_report(&state, "omlx", "fixture_qwen4").unwrap_err();
        assert!(error.to_string().contains("another backend"), "{error}");
        assert_eq!(
            read_report(&state, "omlx", "fixture/qwen4").unwrap(),
            Some(slashed)
        );
    }

    fn applied() -> AppliedCapacity {
        let target = super::super::tests::omlx_target(None, None, 1);
        let receipt = CapacityReceipt::new(target.profile.clone(), 589_824, AT, "probe");
        let lookup = ReceiptLookup::Matched(receipt);
        let capacity = target.resolve_lookup(lookup.clone());
        AppliedCapacity::new(&target.profile, &lookup, &capacity, 1, AT + 5)
    }

    #[test]
    fn applied_capacity_names_the_receipt_limit_and_instances_it_used() {
        let (_root, state) = super::super::tests::state();
        assert_eq!(read_applied(&state).unwrap(), None);
        let applied = applied();
        assert_eq!(applied.context_tokens, 589_824);
        assert_eq!(applied.instances, 1);
        assert!(applied.automatic);
        assert_eq!(
            applied.reason,
            "measured on 2026-12-09; configured 1,048,576"
        );
        assert!(
            applied
                .receipt_digest
                .as_deref()
                .unwrap()
                .starts_with("sha256:")
        );
        write_applied(&state, &applied).unwrap();
        assert_eq!(mode(&state.join("capacity/applied.json")), 0o600);
        assert_eq!(read_applied(&state).unwrap(), Some(applied.clone()));

        // A generation without a matching receipt records none.
        let target = super::super::tests::omlx_target(None, None, 1);
        let fallback = target.resolve_lookup(ReceiptLookup::Missing);
        let unmeasured = AppliedCapacity::new(
            &target.profile,
            &ReceiptLookup::Missing,
            &fallback,
            1,
            AT + 6,
        );
        write_applied(&state, &unmeasured).unwrap();
        let read = read_applied(&state).unwrap().unwrap();
        assert_eq!(read.receipt_digest, None);
        // The conservative fallback, below the model limit.
        assert_eq!(read.context_tokens, target.fallback);
        assert!(read.context_tokens < 1_048_576);
        assert_ne!(Some(read), Some(applied));

        let mut malformed = unmeasured;
        malformed.receipt_digest = Some("sha256:short".into());
        assert!(write_applied(&state, &malformed).is_err());
        malformed.receipt_digest = None;
        malformed.instances = 0;
        assert!(write_applied(&state, &malformed).is_err());
    }

    /// A generation on a host that lists several GPUs names the ones it
    /// launched on; a one-GPU host's record has no `gpus` at all, and a
    /// record from before them reads as none.
    #[test]
    fn applied_capacity_names_the_gpus_of_a_host_that_lists_several() {
        use super::super::host::gpu::tests::{FIRST, SECOND};
        let (_root, state) = super::super::tests::state();
        let single = applied();
        let value = serde_json::to_value(&single).unwrap();
        assert!(value.get("gpus").is_none(), "{value}");
        let split = single.clone().on_gpus(vec![FIRST.into(), SECOND.into()]);
        assert_eq!(split.schema_version, APPLIED_CAPACITY_SCHEMA_VERSION);
        assert_eq!(split.clone().serving(Vec::new()), split);
        let legacy = AppliedCapacity {
            schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
            ..split.clone()
        };
        write_applied(&state, &legacy).unwrap();
        assert_eq!(read_applied(&state).unwrap(), Some(legacy));
        write_applied(&state, &split).unwrap();
        let written: Value =
            serde_json::from_slice(&std::fs::read(state.join("capacity/applied.json")).unwrap())
                .unwrap();
        assert_eq!(written["gpus"], serde_json::json!([FIRST, SECOND]));
        assert_eq!(read_applied(&state).unwrap(), Some(split.clone()));
        write_applied(&state, &single).unwrap();
        assert_eq!(read_applied(&state).unwrap(), Some(single));

        for gpus in [vec!["not a uuid".to_owned()], vec![FIRST.to_owned(); 17]] {
            let malformed = AppliedCapacity {
                gpus,
                ..split.clone()
            };
            assert!(write_applied(&state, &malformed).is_err());
        }
    }

    #[test]
    fn verified_worker_preserves_the_chat_window_and_requires_a_valid_pool() {
        let (_root, state) = super::super::tests::state();
        let mut single = applied();
        single.backend = "llama.cpp".into();
        single.context_tokens = 131_072;
        assert!(
            serde_json::to_value(&single)
                .unwrap()
                .get("worker")
                .is_none()
        );
        let digest = super::super::digest(&["staged"]);
        let layout = LinuxLayout::shared(2, KvCache::F16, 327_680).unwrap();
        let launch = single.clone().on_worker(layout, digest.clone());
        let worker = launch.worker.as_ref().unwrap();
        assert_eq!(worker.pool_tokens, 327_680);
        assert_eq!(worker.preset_digest, digest);
        assert!(worker.allocation_digest.is_none());
        assert_eq!(launch.schema_version, APPLIED_CAPACITY_SCHEMA_VERSION);
        assert_eq!(launch.receipt_digest, single.receipt_digest);
        assert_eq!(launch.context_tokens, single.context_tokens);
        write_applied(&state, &launch).unwrap();
        for change in 0..11 {
            let mut bad = launch.clone();
            let w = bad.worker.as_mut().unwrap();
            match change {
                0 => bad.schema_version = CAPACITY_RECORD_SCHEMA_VERSION,
                1 => bad.backend = "omlx".into(),
                2 => bad.instances = 2,
                3 => w.sequences = 0,
                4 => w.sequences = 17,
                5 => w.pool_tokens += 1,
                6 => w.pool_tokens = u64::MAX,
                7 => bad.context_tokens = layout.usable_pool().unwrap() + 1,
                8 => w.layout = Layout::Fixed,
                9 => w.preset_digest.clear(),
                _ => w.allocation_digest = Some("bad".into()),
            }
            assert!(write_applied(&state, &bad).is_err(), "change {change}");
        }
        assert_eq!(read_applied(&state).unwrap(), Some(launch));
        let fixed = single.on_worker(
            LinuxLayout::new(3, Layout::Fixed, KvCache::Q8).unwrap(),
            digest,
        );
        assert_eq!(fixed.worker.as_ref().unwrap().pool_tokens, 393_216);
        write_applied(&state, &fixed).unwrap();
        assert_eq!(read_applied(&state).unwrap(), Some(fixed.clone()));
        for context_tokens in [2, 131_073] {
            let mut small = fixed.clone();
            small.context_tokens = context_tokens;
            small.worker.as_mut().unwrap().pool_tokens = context_tokens * 3;
            assert!(write_applied(&state, &small).is_err());
            let other = AppliedModel {
                model: "qwen4-standard".into(),
                receipt_digest: None,
                worker: small.worker,
                context_tokens,
                instances: 1,
                automatic: false,
                reason: "pinned".into(),
            };
            assert!(write_applied(&state, &fixed.clone().serving(vec![other])).is_err());
        }
    }

    #[test]
    fn applied_capacity_records_each_other_model_and_still_reads_schema_one() {
        let (_root, state) = super::super::tests::state();
        // A single model's record keeps the schema earlier builds read.
        let single = applied();
        assert_eq!(single.schema_version, CAPACITY_RECORD_SCHEMA_VERSION);
        let target = super::super::tests::omlx_target(None, None, 1);
        let mut profile = target.profile.clone();
        profile.model = "qwen4-standard".into();
        let receipt = CapacityReceipt::new(profile.clone(), 262_144, AT, "probe");
        let lookup = ReceiptLookup::Matched(receipt);
        let capacity = target.resolve_lookup(lookup.clone());
        let other = AppliedModel::new(&profile, &lookup, &capacity, 1);
        assert_eq!(other.model, "qwen4-standard");
        assert_eq!(other.context_tokens, 262_144);
        assert!(other.receipt_digest.is_some());
        let unmeasured = AppliedModel::new(
            &profile,
            &ReceiptLookup::Missing,
            &target.resolve_lookup(ReceiptLookup::Missing),
            1,
        );
        assert_eq!(unmeasured.receipt_digest, None);
        let record = applied().serving(vec![other.clone()]);
        let gpus = vec![super::super::host::gpu::tests::FIRST.to_owned()];
        let combined = record.clone().on_gpus(gpus.clone());
        assert_eq!(
            combined,
            applied().on_gpus(gpus).serving(vec![other.clone()])
        );
        assert_eq!(combined.schema_version, APPLIED_CAPACITY_SCHEMA_VERSION);
        write_applied(&state, &combined).unwrap();
        assert_eq!(read_applied(&state).unwrap(), Some(combined));
        assert_eq!(record.schema_version, APPLIED_CAPACITY_SCHEMA_VERSION);
        write_applied(&state, &record).unwrap();
        let path = state.join("capacity/applied.json");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"schema_version\": 2"), "{text}");
        assert_eq!(read_applied(&state).unwrap(), Some(record.clone()));

        // A single model's record names no other models, and its bytes are
        // those an earlier build wrote and reads.
        assert_eq!(single.clone().serving(Vec::new()), single);
        write_applied(&state, &single).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("\"models\""), "{text}");
        assert!(text.contains("\"schema_version\": 1"), "{text}");
        assert_eq!(read_applied(&state).unwrap(), Some(single.clone()));
        // A build from before schema 2 rejects unknown fields and any schema
        // but 1.
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct BeforeModels {
            schema_version: u32,
            applied_at_ms: TimestampMs,
            backend: String,
            model: String,
            receipt_digest: Option<String>,
            context_tokens: u64,
            instances: u32,
            automatic: bool,
            reason: String,
        }
        let earlier: BeforeModels = serde_json::from_str(&text).unwrap();
        assert_eq!(earlier.schema_version, CAPACITY_RECORD_SCHEMA_VERSION);
        assert_eq!(
            (
                earlier.applied_at_ms,
                earlier.backend,
                earlier.model,
                earlier.receipt_digest,
                earlier.context_tokens,
                earlier.instances,
                earlier.automatic,
                earlier.reason,
            ),
            (
                single.applied_at_ms,
                single.backend.clone(),
                single.model.clone(),
                single.receipt_digest.clone(),
                single.context_tokens,
                single.instances,
                single.automatic,
                single.reason.clone(),
            )
        );
        // A schema 2 record without other models, as an earlier build of
        // this branch wrote, still reads.
        let mut unnamed = single.clone();
        unnamed.schema_version = APPLIED_CAPACITY_SCHEMA_VERSION;
        write_applied(&state, &unnamed).unwrap();
        assert_eq!(read_applied(&state).unwrap(), Some(unnamed));
        let earlier = single;

        // Other models need schema 2, and each is a distinct, valid record.
        let mut refused = earlier;
        refused.models = vec![other.clone()];
        assert!(write_applied(&state, &refused).is_err());
        let mut refused = record.clone();
        refused.schema_version = 3;
        assert!(write_applied(&state, &refused).is_err());
        let mut refused = record.clone();
        refused.models[0].model = refused.model.clone();
        assert!(write_applied(&state, &refused).is_err());
        let mut refused = record.clone();
        refused.models[0].instances = 0;
        assert!(write_applied(&state, &refused).is_err());
        let mut refused = record;
        refused.models[0].receipt_digest = Some("sha256:short".into());
        assert!(write_applied(&state, &refused).is_err());
    }

    #[test]
    fn applied_capacity_names_only_a_receipt_the_limits_used_and_the_launched_count() {
        // An automatic count adopts a receipt measured with two instances,
        // while the engine launched one.
        let target = super::super::tests::omlx_target(None, None, 2);
        let receipt = CapacityReceipt::new(
            CapacityProfile {
                instances: 2,
                ..target.profile.clone()
            },
            524_288,
            AT,
            "probe",
        );
        let matched = ReceiptLookup::Matched(receipt.clone());
        let capacity = target.resolve_lookup(matched.clone());
        assert_eq!(capacity.instances, 2);
        let applied = AppliedCapacity::new(&target.profile, &matched, &capacity, 1, AT);
        assert_eq!(applied.instances, 1);
        assert_eq!(applied.receipt_digest, Some(receipt.digest()));

        // A receipt the limits did not use is not named: a stale one, one
        // below the minimum, one the request policy set aside, and one that
        // differs from the measurement in the limits.
        let stale = ReceiptLookup::Stale {
            receipt: receipt.clone(),
            changed: ProfileChanges::default(),
        };
        let below = ReceiptLookup::BelowMinimum(receipt.clone());
        for (lookup, capacity) in [
            (stale.clone(), target.resolve_lookup(stale)),
            (below.clone(), target.resolve_lookup(below)),
            (matched.clone(), capacity.clone().without_measurement()),
            (
                ReceiptLookup::Matched(CapacityReceipt {
                    measured_at_ms: AT + 1,
                    ..receipt.clone()
                }),
                capacity.clone(),
            ),
        ] {
            let applied = AppliedCapacity::new(&target.profile, &lookup, &capacity, 1, AT);
            assert_eq!(applied.receipt_digest, None, "{lookup:?}");
        }
    }

    #[test]
    fn probe_runs_keep_the_engine_identity_and_receipts_for_recovery() {
        let (_root, state) = super::super::tests::state();
        assert_eq!(read_probe_run(&state).unwrap(), None);
        let run = ProbeRun {
            schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
            run_id: RUN.into(),
            phase: ProbePhase::Measuring,
            backend: "omlx".into(),
            model: "qwen4-abliterated".into(),
            started_at_ms: AT,
            updated_at_ms: AT + 1,
            engine: Some(ProbeEngine {
                pid: 48_213,
                start_time: 1_796_774_400,
                executable: "/state with spaces/env/bin/python".into(),
                generation: "/state with spaces/managed-omlx/probe-1".into(),
            }),
            previous_receipt: Some(receipt(262_144)),
            candidate: Some(receipt(589_824)),
            detail: None,
            measurements: Some(ProbeMeasurements {
                profile_digest: profile().digest(),
                measured_at_ms: AT,
                calibrations: vec![CalibrationPoint {
                    prompt_tokens: 32_768,
                    peak_bytes: 64_400_000_000,
                }],
                vram: Vec::new(),
            }),
        };
        write_probe_run(&state, &run).unwrap();
        assert_eq!(read_probe_run(&state).unwrap(), Some(run.clone()));
        assert!(!run.phase.is_finished());
        assert!(ProbePhase::Interrupted.is_finished());

        for invalid in [
            ProbeRun {
                run_id: "../escape".into(),
                ..run.clone()
            },
            ProbeRun {
                updated_at_ms: AT - 1,
                ..run.clone()
            },
            ProbeRun {
                engine: Some(ProbeEngine {
                    executable: "relative/python".into(),
                    ..run.engine.clone().unwrap()
                }),
                ..run.clone()
            },
            ProbeRun {
                candidate: Some(CapacityReceipt {
                    schema_version: 9,
                    ..receipt(589_824)
                }),
                ..run.clone()
            },
        ] {
            assert_eq!(
                write_probe_run(&state, &invalid).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert_eq!(read_probe_run(&state).unwrap(), Some(run));
    }

    #[test]
    fn a_run_moves_only_along_the_documented_phases() {
        use ProbePhase::*;
        let all = [
            Requested,
            Pending,
            Stopping,
            Measuring,
            Deciding,
            Applying,
            Restoring,
            Applied,
            Proposed,
            Cancelled,
            Deferred,
            Failed,
            Interrupted,
        ];
        let allowed: Vec<(ProbePhase, ProbePhase)> = all
            .iter()
            .flat_map(|from| all.iter().map(move |to| (*from, *to)))
            .filter(|(from, to)| from.allows(*to))
            .collect();
        let mut expected = vec![
            (Requested, Pending),
            (Requested, Cancelled),
            (Requested, Deferred),
            (Requested, Failed),
            (Pending, Stopping),
            (Pending, Cancelled),
            (Pending, Deferred),
            (Pending, Failed),
            (Stopping, Measuring),
            // Installing a dry run's candidate.
            (Stopping, Applying),
            (Stopping, Restoring),
            (Stopping, Deferred),
            (Stopping, Failed),
            (Measuring, Deciding),
            (Measuring, Restoring),
            (Deciding, Applying),
            (Deciding, Restoring),
            (Applying, Restoring),
            (Applying, Applied),
            (Restoring, Proposed),
            (Restoring, Cancelled),
            (Restoring, Deferred),
            (Restoring, Failed),
        ];
        expected.extend(
            [
                Requested, Pending, Stopping, Measuring, Deciding, Applying, Restoring,
            ]
            .map(|from| (from, Interrupted)),
        );
        let sort = |pairs: &mut Vec<(ProbePhase, ProbePhase)>| {
            pairs.sort_by_key(|(from, to)| (format!("{from:?}"), format!("{to:?}")));
        };
        let mut allowed = allowed;
        sort(&mut allowed);
        sort(&mut expected);
        assert_eq!(allowed, expected);
        // Only the phases between stopping production and ending the run
        // need it relaunched.
        let stopped: Vec<ProbePhase> = all
            .into_iter()
            .filter(|phase| phase.production_stopped())
            .collect();
        assert_eq!(
            stopped,
            [Stopping, Measuring, Deciding, Applying, Restoring]
        );
        // A finished phase never moves again.
        for finished in all.into_iter().filter(|phase| phase.is_finished()) {
            assert!(
                all.iter().all(|next| !finished.allows(*next)),
                "{finished:?}"
            );
        }
    }

    #[test]
    fn only_mac_calibrations_need_the_measured_instance_count_after_an_upgrade() {
        // Older automatic runs recorded one instance even when they loaded two.
        let mac = profile();
        let old = ProbeMeasurements {
            profile_digest: mac.digest(),
            measured_at_ms: AT,
            calibrations: vec![
                CalibrationPoint {
                    prompt_tokens: 32_768,
                    peak_bytes: 64_400_000_000,
                },
                CalibrationPoint {
                    prompt_tokens: 131_072,
                    peak_bytes: 69_000_000_000,
                },
            ],
            vram: Vec::new(),
        };
        assert!(!old.reusable_for(&mac, AT));
        let mut current = ProbeMeasurements {
            profile_digest: ProbeMeasurements::digest_for(&mac),
            ..old
        };
        assert!(current.reusable_for(&mac, AT));
        current.calibrations.truncate(1);
        assert!(!current.reusable_for(&mac, AT));
        let linux = CapacityProfile {
            backend: "llama.cpp".into(),
            ..mac
        };
        let unchanged = ProbeMeasurements {
            profile_digest: linux.digest(),
            measured_at_ms: AT,
            calibrations: Vec::new(),
            vram: vec![VramPoint {
                context_tokens: 32_768,
                bytes: 16_000_000_000,
                cuda_index: None,
            }],
        };
        assert!(unchanged.reusable_for(&linux, AT));
    }

    #[test]
    fn a_run_record_starts_pending_and_its_measurements_are_reused_for_a_week() {
        let (_root, state) = super::super::tests::state();
        let measurements = ProbeMeasurements {
            profile_digest: ProbeMeasurements::digest_for(&profile()),
            measured_at_ms: AT,
            calibrations: vec![
                CalibrationPoint {
                    prompt_tokens: 32_768,
                    peak_bytes: 64_400_000_000,
                },
                CalibrationPoint {
                    prompt_tokens: 131_072,
                    peak_bytes: 69_000_000_000,
                },
            ],
            vram: Vec::new(),
        };
        let run = ProbeRun {
            schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
            run_id: RUN.into(),
            phase: ProbePhase::Requested,
            backend: "omlx".into(),
            model: "qwen4-abliterated".into(),
            started_at_ms: AT,
            updated_at_ms: AT,
            engine: None,
            previous_receipt: None,
            candidate: None,
            detail: None,
            measurements: Some(measurements.clone()),
        };
        assert_eq!(
            write_probe_run(&state, &run).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        let run = ProbeRun {
            phase: ProbePhase::Interrupted,
            ..run
        };
        write_probe_run(&state, &run).unwrap();
        assert!(!run.is_active());
        assert!(
            ProbeRun {
                phase: ProbePhase::Pending,
                ..run.clone()
            }
            .is_active()
        );

        assert!(measurements.reusable_for(&profile(), AT));
        assert!(measurements.reusable_for(&profile(), AT + RESUME_LIFETIME_MS - 1));
        assert!(!measurements.reusable_for(&profile(), AT + RESUME_LIFETIME_MS));
        assert!(!measurements.reusable_for(&profile(), AT - 1));
        let changed = CapacityProfile {
            backend_revision: "0.8.6 0123456789abcdef preset:01234567".into(),
            ..profile()
        };
        assert!(!measurements.reusable_for(&changed, AT));
        let empty = ProbeMeasurements {
            calibrations: Vec::new(),
            ..measurements
        };
        assert!(!empty.reusable_for(&profile(), AT));
    }

    #[test]
    fn candidates_expire_after_a_week_or_when_the_profile_changes() {
        let (_root, state) = super::super::tests::state();
        let target = super::super::tests::omlx_target(None, None, 2);
        let measured = CapacityReceipt::new(
            CapacityProfile {
                instances: 2,
                ..target.profile.clone()
            },
            524_288,
            AT,
            "dry run",
        );
        let candidate = CapacityCandidate::new(RUN, measured, AT);
        let path = write_candidate(&state, &candidate).unwrap();
        assert_eq!(path, state.join(format!("capacity/candidates/{RUN}.json")));
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        assert_eq!(
            read_candidate(&state, RUN).unwrap(),
            Some(candidate.clone())
        );
        assert_eq!(read_candidate(&state, "01other").unwrap(), None);
        assert!(read_candidate(&state, "../applied").is_err());

        // An automatic count accepts the candidate's measured count.
        assert!(candidate.is_applicable(&target, AT + CANDIDATE_LIFETIME_MS - 1));
        assert!(!candidate.is_applicable(&target, AT + CANDIDATE_LIFETIME_MS));
        let pinned = super::super::tests::omlx_target(None, Some(1), 2);
        assert!(!candidate.is_applicable(&pinned, AT));
        let other_host = CapacityTarget {
            profile: CapacityProfile {
                host: "sha256:another-host".into(),
                ..target.profile.clone()
            },
            ..target
        };
        assert!(!candidate.is_applicable(&other_host, AT));

        // A file renamed to another run's name is refused.
        std::fs::rename(&path, state.join("capacity/candidates/01other.json")).unwrap();
        assert!(read_candidate(&state, "01other").is_err());
    }

    fn event(run: usize, context_tokens: u64) -> CapacityEvent {
        let limits = |context_tokens, reason: &str| CapacityLimits {
            context_tokens,
            instances: 1,
            automatic: true,
            reason: reason.into(),
        };
        CapacityEvent {
            kind: CapacityEventKind::CapacityApplied,
            run_id: format!("run-{run}"),
            at_ms: AT + run as u64,
            backend: "omlx".into(),
            model: "qwen4-abliterated".into(),
            before: Some(limits(262_144, "the planned fallback")),
            after: limits(context_tokens, "quip-probe v1 fixture"),
            applies_at_next_start: false,
        }
    }

    #[test]
    fn the_capacity_history_keeps_its_newest_entries_within_its_bounds() {
        let (_root, state) = super::super::tests::state();
        assert_eq!(read_capacity_history(&state).unwrap(), None);
        for run in 0..CAPACITY_HISTORY_ENTRIES + 5 {
            append_capacity_event(&state, event(run, 524_288)).unwrap();
        }
        let history = read_capacity_history(&state).unwrap().unwrap();
        assert_eq!(history.events.len(), CAPACITY_HISTORY_ENTRIES);
        assert_eq!(history.events[0].run_id, "run-5");
        assert_eq!(history.events[31].run_id, "run-36");
        assert_eq!(mode(&state.join("capacity/history.json")), 0o600);

        // Entries too large together drop the oldest until the file fits.
        for run in 100..100 + CAPACITY_HISTORY_ENTRIES {
            let mut large = event(run, 393_216);
            large.model = "m".repeat(4096);
            append_capacity_event(&state, large).unwrap();
        }
        let history = read_capacity_history(&state).unwrap().unwrap();
        assert!(history.events.len() < CAPACITY_HISTORY_ENTRIES);
        assert_eq!(history.events.last().unwrap().run_id, "run-131");
        assert!(
            std::fs::metadata(state.join("capacity/history.json"))
                .unwrap()
                .len()
                <= MAX_CAPACITY_HISTORY_BYTES as u64
        );

        // A malformed entry is refused and leaves the history as it was.
        let mut long = event(200, 524_288);
        long.after.reason = "z".repeat(MAX_HISTORY_REASON_BYTES + 1);
        let error = append_capacity_event(&state, long).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        let mut empty = event(201, 524_288);
        empty.after.instances = 0;
        assert!(append_capacity_event(&state, empty).is_err());
        assert_eq!(read_capacity_history(&state).unwrap().unwrap(), history);
    }

    #[test]
    fn a_capacity_history_this_build_cannot_read_is_replaced() {
        let (_root, state) = super::super::tests::state();
        let directory = Directory::create(&state.join("capacity")).unwrap();
        directory
            .write(
                "history.json",
                br#"{"schema_version":2,"events":[]}"#,
                || Ok(()),
            )
            .unwrap();
        assert!(read_capacity_history(&state).is_err());
        append_capacity_event(&state, event(1, 131_072)).unwrap();
        let history = read_capacity_history(&state).unwrap().unwrap();
        assert_eq!(history.events, [event(1, 131_072)]);
    }
}
