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
use crate::{capacity::plan::split::PipelineMode, settings::filesystem::Directory};
use quip_types::TimestampMs;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    io,
    path::{Path, PathBuf},
};

pub const CAPACITY_RECORD_SCHEMA_VERSION: u32 = 1;
/// Schema 2 names the GPUs or additional models of a generation. Without
/// either field, a record keeps schema 1 for earlier readers.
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
    /// Why the instance count and slots are what they are, such as Linux's
    /// bound of one instance with one slot.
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
        let fit = super::digest(&[crate::engine::llama::Q8_FULL_KEYS, "full-split-20-22-q8-v1"]);
        if self
            .profile
            .backend_revision
            .split_whitespace()
            .any(|word| word.strip_prefix("fit:") == Some(super::short_digest(&fit)))
        {
            use crate::engine::llama::{Q8_PAIR_HOST_COMPUTE, Q8_PAIR_ROWS};
            if count != 2
                || load.pipeline_fell_back
                || load
                    .placement
                    .as_ref()
                    .is_none_or(|p| p.verdict != PlacementVerdict::Full)
                || load.host_compute != Some(Q8_PAIR_HOST_COMPUTE)
                || !load.device_memory.iter().zip(Q8_PAIR_ROWS).all(
                    |(row, (model, context, compute))| {
                        row.model == Some(model)
                            && row.context == Some(context)
                            && row.compute == Some(compute)
                            && row.worker_mib.is_some_and(|v| v > 0)
                            && row.free_mib.is_some_and(|v| {
                                v >= (GPU_RESERVE_BYTES + super::plan::GPU_CREEP_BYTES)
                                    .div_ceil(super::plan::MIB)
                            })
                    },
                )
            {
                return false;
            }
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
        let ssd = self.profile.backend == "omlx";
        let window_confirmed = ssd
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
                    && (ssd || step.linux_headroom())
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

    fn validate(&self) -> Result<(), &'static str> {
        if self.schema_version != CAPACITY_RECORD_SCHEMA_VERSION {
            return Err("unsupported capacity report schema");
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
    /// [`CapacityProfile::digest`] of the profile measured, which covers
    /// the host facts, backend identity, weights and instance count.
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
    /// Whether a run of `profile` at `now_ms` may reuse these measurements.
    pub fn reusable_for(&self, profile: &CapacityProfile, now_ms: TimestampMs) -> bool {
        self.profile_digest == profile.digest()
            && now_ms >= self.measured_at_ms
            && now_ms - self.measured_at_ms < RESUME_LIFETIME_MS
            && (!self.calibrations.is_empty() || !self.vram.is_empty())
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
    pub context_tokens: u64,
    pub instances: u32,
    pub automatic: bool,
    pub reason: String,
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

fn valid_receipt_digest(digest: Option<&str>) -> bool {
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

    /// Record the other models the generation served.
    pub fn serving(mut self, models: Vec<AppliedModel>) -> Self {
        self.models = models;
        self.with_schema()
    }

    fn with_schema(mut self) -> Self {
        self.schema_version = if self.models.is_empty() && self.gpus.is_empty() {
            CAPACITY_RECORD_SCHEMA_VERSION
        } else {
            APPLIED_CAPACITY_SCHEMA_VERSION
        };
        self
    }

    fn validate(&self) -> Result<(), &'static str> {
        match self.schema_version {
            // Early split builds already wrote GPU lists under schema 1.
            CAPACITY_RECORD_SCHEMA_VERSION if self.models.is_empty() => {}
            APPLIED_CAPACITY_SCHEMA_VERSION => {}
            _ => return Err("unsupported applied capacity schema"),
        }
        if self.backend.is_empty()
            || self.model.is_empty()
            || self.instances == 0
            || self.context_tokens < 2
            || !valid_receipt_digest(self.receipt_digest.as_deref())
            || self.models.len() > MAX_APPLIED_MODELS
            || self.models.iter().any(|model| {
                model.model.is_empty()
                    || model.model == self.model
                    || model.instances == 0
                    || model.context_tokens < 2
                    || !valid_receipt_digest(model.receipt_digest.as_deref())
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
fn check_run_id(run_id: &str) -> Result<(), &'static str> {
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
    validate(record).map_err(invalid_input)?;
    let value = serde_json::to_value(record)?;
    check_bounds(&value, 0).map_err(invalid_input)?;
    let bytes = serde_json::to_vec_pretty(&value)?;
    if bytes.len() > max {
        return Err(invalid_input("capacity record exceeds its size limit"));
    }
    Directory::create(directory)
        .map_err(settings_io)?
        .write(name, &bytes, || Ok(()))
        .map_err(settings_io)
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
mod tests {
    use super::{super::tests::profile, *};
    use std::os::unix::fs::MetadataExt;

    const RUN: &str = "01a2b3c4-d5e6-7f80-9a1b-2c3d4e5f6071";
    // 2026-12-09T00:00:00Z
    const AT: TimestampMs = 1_796_774_400_000;

    fn report() -> CapacityProbeReport {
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
        // A separate post-load reading can be lower than the watch saw.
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

    #[test]
    fn paired_q8_uses_only_its_verified_rows_and_preserves_fitted_validation() {
        use crate::capacity::{
            CapacityTarget, GgufTier, GpuFacts, GpuSetFacts, ManagedLlamaSettings,
            elastic::KvCache,
            host::gpu::tests::{FIRST, SECOND},
            tests::state,
            validations::tests::host_on,
        };
        let (_root, dir) = state();
        let host = host_on(&[FIRST, SECOND], "595.91.07");
        let managed = ManagedLlamaSettings::default();
        let entry = quip_models::catalog::catalog_entry(&managed.model).unwrap();
        let target = |a: &str, b: &str| {
            CapacityTarget::llama(
                &managed,
                GgufTier::setup(entry),
                &host,
                false,
                &GpuFacts::Known(GpuSetFacts {
                    listed: 2,
                    legacy: Some(FIRST.into()),
                    used: vec![a.into(), b.into()],
                    memory_total_mib: vec![Some(24_564); 2],
                }),
            )
            .unwrap()
        };
        let pair = target(FIRST, SECOND);
        let mut report = linux_full_report();
        report.probe_version = crate::capacity::probe::search::PROBE_VERSION;
        report.host_facts = host.fingerprint_facts();
        report.profile = pair.window_profile_for(KvCache::F16);
        let load = &mut report.steps[0];
        load.host_compute = Some(305_270_080);
        load.device_memory = vec![
            ProbeDeviceMemory {
                cuda_index: 0,
                model: Some(8_516_134_144),
                context: Some(7_166_248_832),
                compute: Some(4_259_880_448),
                worker_mib: Some(20_000),
                free_mib: Some(1056),
            },
            ProbeDeviceMemory {
                cuda_index: 1,
                model: Some(8_641_242_368),
                context: Some(7_165_953_920),
                compute: Some(4_247_825_920),
                worker_mib: Some(19_000),
                free_mib: Some(1500),
            },
        ];
        let selected = || pair.validated_window(&dir).map(|(_, cache)| cache);
        assert_eq!(selected(), None);
        assert!(report.full_context_passed());
        assert!(report.profile.backend_revision.contains(" fit:83097ed8 "));
        write_full_context_report(&dir, &report).unwrap();
        assert_eq!(selected(), Some(KvCache::F16));
        report.profile = pair.full_context_profile();
        assert!(report.full_context_passed());
        for index in 0..8 {
            let mut invalid = report.clone();
            let load = &mut invalid.steps[0];
            match index {
                0 => load.host_compute = None,
                1 => load.pipeline_fell_back = true,
                2 => load.placement.as_mut().unwrap().verdict = PlacementVerdict::Spilled,
                3 => load.device_memory[0].model = None,
                4 => load.device_memory[1].compute = None,
                5 => load.device_memory[0].worker_mib = None,
                6 => load.device_memory[0].free_mib = Some(1055),
                _ => load.device_memory[1].context = Some(7_166_248_832),
            }
            assert!(!invalid.full_context_passed(), "{index}");
        }
        assert_eq!(selected(), Some(KvCache::F16));
        write_full_context_report(&dir, &report).unwrap();
        assert_eq!(selected(), Some(KvCache::Q8));
        assert!(target(SECOND, FIRST).validated_window(&dir).is_none());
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
    fn a_run_record_starts_pending_and_its_measurements_are_reused_for_a_week() {
        let (_root, state) = super::super::tests::state();
        let measurements = ProbeMeasurements {
            profile_digest: profile().digest(),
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
