//! `quip probe --plan`: what a probe would decide on this host, computed
//! without a daemon or an engine.

use super::{
    DeviceFree, FallbackHost, GpuHolding, InstanceCost, MacInstanceInputs, PIPELINE_MODE,
    PipelineMode, ProjectorPlacement, QuantizationInputs, conservative_fallback, instance_context,
    instances::plan_mac_with_reserve,
    mib_floor, plan_linux_instances,
    quantization::plan_for_tier,
    vram::{OverheadEstimate, available_vram, free_for_limit},
};
use crate::{
    capacity::{
        CapacityProbeReport, CapacityTarget, ContextCapacity, HostFact, ProbeAlternative,
        QuantizationCandidate, ReceiptLookup, VramFit, fingerprint, grouped,
        host::{
            DetectedGpus, Eligibility, EligibilityOptions, Exclusion, GpuChoice, GpuFacts,
            GpuInventory, HostFacts, SelectedGpu, gpu::GpuComputeApp,
        },
        join_labels,
        probe::{
            controller::mac_search_hint,
            cost::{MAC_EXTENDED_HARD_BUDGET, MAC_HARD_BUDGET, MAC_SOFT_BUDGET},
        },
        read_report,
        stale::{short, staleness_with_facts},
        utc_date,
        validations::{self, Earlier},
    },
    engine::omlx::maximum_instances_for_reserve,
    settings::{
        ExecutionSettings, ExternalQwenSettings, ManagedLlamaSettings, ManagedOmlxSettings,
        Settings,
    },
};
use quip_models::catalog::{catalog_entry, linux_ladder};
use serde::Serialize;
use std::{fmt::Write as _, path::Path};

/// The `schema` of the JSON plan. A change to the meaning or type of a field
/// gets a new schema; new fields may appear within one.
pub const PROBE_PLAN_SCHEMA: &str = "quip-probe-plan-v1";

/// The ordinary Mac measurement. Retries share the same time limit.
const MAC_EXPECTED_SECONDS: u64 = MAC_SOFT_BUDGET.as_secs();
const MAC_WORST_SECONDS: u64 = MAC_HARD_BUDGET.as_secs();
/// Linux probe time per quantization with the weights in the page cache;
/// a cold first load adds 70 to 80 seconds.
const LINUX_EXPECTED_SECONDS: u64 = 2 * 60;
const LINUX_COLD_LOAD_SECONDS: u64 = 80;
const LINUX_WORST_SECONDS: u64 = 20 * 60;
/// On two RTX 4090s the managed probes on 2026-12-13 took 278 and 247
/// seconds with one deep validation each. Round up to five minutes.
/// The first load was partly cached. Keep the disk allowance above.
const LINUX_SPLIT_EXPECTED_SECONDS: u64 = 5 * 60;
const LINUX_SPLIT_WORST_SECONDS: u64 = 40 * 60;

/// Estimate for ordinary measurements in the plan and settings. Waiting
/// for work to finish and switching engines take additional time.
pub fn probe_duration(backend: &str) -> String {
    probe_duration_on(backend, 1)
}

/// [`probe_duration`] of a probe on `gpus` GPUs: llama.cpp split across
/// several takes `about 5 minutes, 80 seconds more if the weights are read
/// from disk, at most 40 minutes`.
pub fn probe_duration_on(backend: &str, gpus: usize) -> String {
    let (expected, worst) = if gpus > 1 {
        (LINUX_SPLIT_EXPECTED_SECONDS, LINUX_SPLIT_WORST_SECONDS)
    } else {
        (LINUX_EXPECTED_SECONDS, LINUX_WORST_SECONDS)
    };
    match backend {
        "llama.cpp" => format!(
            "about {} minutes, {LINUX_COLD_LOAD_SECONDS} seconds more if the weights are read \
             from disk, at most {} minutes",
            expected / 60,
            worst / 60
        ),
        _ => format!(
            "about {} minutes, limit {} minutes or {} on a slow retry",
            MAC_EXPECTED_SECONDS / 60,
            MAC_WORST_SECONDS / 60,
            MAC_EXTENDED_HARD_BUDGET.as_secs() / 60
        ),
    }
}

/// What the plan reads.
pub struct PlanContext<'a> {
    pub settings: &'a Settings,
    pub state_dir: &'a Path,
    pub config_dir: &'a Path,
    pub facts: &'a HostFacts,
    pub gpus: &'a dyn GpuInventory,
    pub options: EligibilityOptions,
    /// Whether a compute process on the GPU is Quip's own managed llama.cpp
    /// router or worker. A probe stops it before it measures, so the plan
    /// counts its GPU memory as free.
    pub quip_process: &'a dyn Fn(u32) -> bool,
}

/// Everything `quip probe --plan` reports. The JSON field names are stable
/// within [`PROBE_PLAN_SCHEMA`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProbePlan {
    pub schema: &'static str,
    /// `saved` for the saved managed or external profile, `setup` for the
    /// profile `quip setup` would install, or `none`.
    pub profile: &'static str,
    /// `omlx`, `llama.cpp` or `external`.
    pub backend: Option<String>,
    pub model: Option<String>,
    pub host: PlanHost,
    pub eligibility: PlanEligibility,
    pub receipt: PlanReceipt,
    pub pins: PlanPins,
    pub prediction: PlanPrediction,
    pub fallback: PlanFallback,
    pub duration: PlanDuration,
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PlanHost {
    pub os: String,
    pub arch: String,
    /// The first 8 hexadecimal digits of the host fingerprint a receipt's
    /// profile must match, such as `sha256:0123abcd…`. Only the receipt files
    /// keep the whole digest, so a pasted plan carries no stable host
    /// identifier.
    pub fingerprint: String,
    pub facts: Vec<PlanFact>,
}

/// One host fact as people read it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PlanFact {
    /// The fact's name in the fingerprint, such as `gpu.0.uuid`.
    pub name: String,
    /// Its name for people, such as `GPU UUID`.
    pub label: String,
    /// Its value for people: byte counts in GiB, and GPU UUIDs cut to their
    /// first 8 hexadecimal digits, such as `GPU-0b3c56a1…`, so the plan never
    /// carries a whole hardware ID.
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PlanEligibility {
    pub eligible: bool,
    /// Each unmet requirement with the required and found values.
    pub unmet: Vec<String>,
    pub notices: Vec<String>,
    pub gpu: Option<PlanGpu>,
    /// Every GPU the driver lists, in the order it lists them, on a host
    /// that lists more than one; empty otherwise.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gpus: Vec<PlanListedGpu>,
}

/// One GPU of a host that lists several.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PlanListedGpu {
    /// The `nvidia-smi` index, when the detail query gave it.
    pub index: Option<u32>,
    /// Such as `GPU 0 (GPU-e97ced9a…)`.
    pub label: String,
    pub name: String,
    pub memory_total_mib: Option<u64>,
    /// `memory.free` now.
    pub free_mib: Option<u64>,
    /// It can run the model, whether or not `capacity.gpus` chooses it.
    pub eligible: bool,
    /// Why the model does not use it, such as `compute 6.1, needs 8.9`;
    /// absent for a used GPU.
    pub reason: Option<String>,
    pub used: bool,
    /// Its CUDA index when used: its place in the launch's order.
    pub cuda_index: Option<u32>,
    /// The first and last layer it holds of a split; absent on one GPU,
    /// which holds every layer, and when no tier is chosen.
    pub layers: Option<[u32; 2]>,
    /// It holds the vision projector.
    pub projector: bool,
    /// It holds the output layer.
    pub output: bool,
    /// What it holds, for the text; `None` when unused or unknown.
    #[serde(skip)]
    pub holding: Option<GpuHolding>,
    /// It is used but is not a qualified model.
    #[serde(skip)]
    pub unqualified: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PlanGpu {
    pub name: String,
    pub memory_total_mib: Option<u64>,
    /// `memory.free` now.
    pub free_mib: Option<u64>,
    /// It meets every requirement but is not a qualified model.
    pub unqualified: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PlanReceipt {
    /// `missing`, `matched`, `stale`, `below_minimum`, `invalid` or
    /// `not_applicable`.
    pub state: &'static str,
    pub context_tokens: Option<u64>,
    pub instances: Option<u32>,
    /// The UTC date of the measurement.
    pub measured_on: Option<String>,
    /// What changed since a stale receipt was measured, such as `driver
    /// 595.91.07 → 600.12.01`.
    pub changes: Vec<String>,
    pub explanation: String,
    /// The ceiling the saved settings and receipts give, and why. A managed
    /// engine uses it at its next start once the daemon runs these settings;
    /// the daemon reads settings when it starts. An external endpoint's
    /// applies at the next daemon start.
    pub effective_context_tokens: Option<u64>,
    pub effective_cause: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PlanPins {
    pub context_tokens: Option<u64>,
    pub instances: Option<u32>,
    pub output_tokens: Option<u32>,
    /// No quantization setting exists in this release.
    pub quantization: Option<String>,
    pub ple_ssd_offload: bool,
    /// `capacity.gpus` for managed llama.cpp on Linux, and absent
    /// elsewhere.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpus: Option<PlanGpus>,
}

/// `capacity.gpus` in a plan: `"all"`, or the chosen GPUs' labels, such as
/// `["GPU 0 (GPU-e97ced9a…)"]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanGpus {
    All,
    Chosen(Vec<String>),
}

impl PlanGpus {
    /// `choice` with each chosen GPU named by its `nvidia-smi` index where
    /// `detected` lists it.
    fn of(choice: &GpuChoice, detected: Option<&DetectedGpus>) -> Self {
        let Some(uuids) = choice.chosen() else {
            return Self::All;
        };
        Self::Chosen(
            uuids
                .iter()
                .map(|uuid| {
                    let index = detected
                        .and_then(|detected| detected.details.as_ref())
                        .into_iter()
                        .flatten()
                        .find(|row| row.uuid.eq_ignore_ascii_case(uuid))
                        .and_then(|row| row.index);
                    let label = HostFact::gpu_label(index, uuid);
                    match choice.percent(uuid) {
                        100 => label,
                        percent => format!("{label} up to {percent}%"),
                    }
                })
                .collect(),
        )
    }

    /// `all`, or `GPU 0 (GPU-e97ced9a…) and GPU 1 (GPU-f3a81c52…)`.
    fn text(&self) -> String {
        match self {
            Self::All => "all".into(),
            Self::Chosen(labels) => {
                let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
                join_labels(&labels)
            }
        }
    }
}

impl Serialize for PlanGpus {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::All => serializer.serialize_str("all"),
            Self::Chosen(labels) => labels.serialize(serializer),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PlanPrediction {
    pub quantization: Option<String>,
    pub context_tokens: Option<u64>,
    pub output_tokens: Option<u32>,
    pub instances: u32,
    /// Concurrent requests within one instance.
    pub parallel: u32,
    pub limited_by: Option<String>,
    /// The probe measures at most this context. A Mac plan's budget leaves
    /// out the 12% of memory the probe keeps free beside what other
    /// applications use when it starts, so at the model limit or a measured
    /// cost per token its context is an upper bound. At an estimated cost
    /// below the model limit it is an estimate, which the measured cost can
    /// raise or lower.
    pub upper_bound: bool,
    /// Why nothing can run, such as the exact GPU memory requirement setup
    /// prints before any download.
    pub error: Option<String>,
    /// The quantization ladder, best quality first.
    pub quantizations: Vec<QuantizationCandidate>,
    /// Each instance count with its predicted context or why it is
    /// unavailable.
    pub instance_options: Vec<ProbeAlternative>,
    pub reasons: Vec<String>,
    pub vram: Option<PlanVram>,
    /// Where the planning estimates come from.
    pub estimate: Option<String>,
    /// Each GPU of a split across several, in CUDA order, at
    /// `context_tokens`; empty on one GPU.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<PlanDevice>,
    /// The split's `tensor-split` counts; empty on one GPU.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tensor_split: Vec<u32>,
    /// The split's pipeline parallelism, `on` or `off`; absent on one GPU.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<PipelineMode>,
}

/// One GPU's memory in a split's prediction.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PlanDevice {
    pub cuda_index: u32,
    pub label: String,
    /// `memory.free` with Quip's own worker unloaded.
    pub free_bytes: u64,
    /// The memory Quip's own worker holds on the GPU, which `free_bytes`
    /// counts as free.
    #[serde(skip_serializing_if = "is_zero")]
    pub quip_worker_bytes: u64,
    /// Free memory less the 1,024 MiB reserve and 32 MiB creep allowance.
    pub available_bytes: u64,
    /// The GPU's predicted share at the plan's context.
    pub predicted_bytes: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PlanVram {
    /// The free memory the plan uses: `memory.free` with Quip's own worker
    /// unloaded.
    pub free_bytes: u64,
    /// The GPU memory of Quip's own loaded worker, which `free_bytes`
    /// counts as free because a probe stops it first.
    pub quip_worker_bytes: u64,
    /// Free memory less the 1,024 MiB reserve and 32 MiB creep allowance.
    pub available_bytes: u64,
    pub predicted_bytes: Option<u64>,
    pub fit: Option<VramFit>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PlanFallback {
    /// The ceiling with the saved settings and no matching receipt.
    pub current: u64,
    /// The conservative fallback of this host class for an automatic
    /// context, which `current` equals unless the context is pinned.
    pub planned: u64,
    /// The profile is automatic and nothing measured sets its ceiling, so
    /// the fallback does now.
    pub applies: bool,
    /// What sets the ceiling instead of the fallback, for the text.
    #[serde(skip)]
    pub set_by: CeilingSource,
}

/// What sets a profile's ceiling in place of the fallback, apart from a
/// context pin or an external endpoint's configured context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CeilingSource {
    /// Nothing measured: an automatic context runs at the fallback.
    Unmeasured,
    /// The matching receipt.
    Receipt,
    /// An earlier measurement of the profile, which the next engine start
    /// restores as its receipt.
    Restored,
    /// A measurement on the same GPUs while the host listed fewer, which
    /// the next engine start carries over as the profile's receipt.
    CarriedOver,
    /// A measurement on `gpus` of the GPUs the profile uses: a provisional
    /// ceiling until a probe measures them all.
    Floor { gpus: u32 },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PlanDuration {
    pub expected_seconds: u64,
    /// Measurement limit including retries, excluding the drain and production restart.
    pub worst_seconds: u64,
    pub disruption: String,
}

enum Profile {
    Omlx(ManagedOmlxSettings),
    Llama(ManagedLlamaSettings),
    External(ExternalQwenSettings),
    None,
}

impl ProbePlan {
    pub fn build(context: &PlanContext<'_>) -> Self {
        let facts = context.facts;
        let fingerprint_facts = facts.fingerprint_facts();
        let host = PlanHost {
            os: facts.os.clone(),
            arch: facts.arch.clone(),
            fingerprint: short(&fingerprint(&fingerprint_facts)),
            facts: fingerprint_facts
                .iter()
                .map(|fact| PlanFact {
                    name: fact.name.clone(),
                    label: HostFact::label(&fact.name),
                    value: HostFact::display_value(&fact.name, &fact.value),
                })
                .collect(),
        };
        let (profile, source) = match &context.settings.execution {
            ExecutionSettings::ManagedOmlx(managed) => (Profile::Omlx(managed.clone()), "saved"),
            ExecutionSettings::ManagedLlamaCpp(managed) => {
                (Profile::Llama(managed.clone()), "saved")
            }
            ExecutionSettings::ExternalQwen(external) => {
                (Profile::External(external.clone()), "saved")
            }
            ExecutionSettings::JournalOnly => match facts.os.as_str() {
                "macos" => (
                    Profile::Omlx(ManagedOmlxSettings::new(Default::default())),
                    "setup",
                ),
                "linux" => (Profile::Llama(ManagedLlamaSettings::default()), "setup"),
                _ => (Profile::None, "none"),
            },
        };
        let mut plan = match profile {
            Profile::Omlx(managed) => omlx_plan(context, &managed),
            Profile::Llama(managed) => llama_plan(context, &managed),
            Profile::External(external) => external_plan(context, &external),
            Profile::None => None,
        }
        .unwrap_or_else(|| unsupported(facts));
        plan.host = host;
        plan.profile = if plan.backend.is_some() {
            source
        } else {
            "none"
        };
        if source == "setup" && plan.backend.is_some() {
            plan.notes.insert(
                0,
                "No managed backend is saved; this plans the profile quip setup would install."
                    .into(),
            );
        }
        plan
    }

    /// The plan for people.
    pub fn render(&self) -> String {
        let mut out = String::new();
        let mut line = |text: String| {
            out.push_str(&text);
            out.push('\n');
        };
        line("Capacity plan (no daemon or engine was started)".into());
        line(String::new());
        line("Host".into());
        for fact in &self.host.facts {
            line(format!("  {}: {}", fact.label, fact.value));
        }
        line(String::new());
        match (&self.backend, &self.model) {
            (Some(backend), Some(model)) => {
                let source = if self.profile == "setup" {
                    "the profile quip setup would install"
                } else {
                    "saved settings"
                };
                line(format!("Profile: {backend}, {model} ({source})"));
            }
            _ => line("Profile: none".into()),
        }
        line(String::new());
        line("Eligibility".into());
        if self.eligibility.eligible {
            line("  Eligible.".into());
        } else {
            line("  Not eligible:".into());
            for unmet in &self.eligibility.unmet {
                line(format!("  - {unmet}"));
            }
        }
        for gpu in &self.eligibility.gpus {
            line(format!(
                "  {}: {}, {} total, {} free; {}",
                gpu.label,
                gpu.name,
                optional_mib(gpu.memory_total_mib),
                optional_mib(gpu.free_mib),
                gpu.role()
            ));
        }
        if let Some(gpu) = self
            .eligibility
            .gpu
            .as_ref()
            .filter(|_| self.eligibility.gpus.is_empty())
        {
            line(format!(
                "  GPU: {}, {} total, {} free{}",
                gpu.name,
                optional_mib(gpu.memory_total_mib),
                optional_mib(gpu.free_mib),
                if gpu.unqualified {
                    ", not a qualified model"
                } else {
                    ""
                }
            ));
        }
        for notice in &self.eligibility.notices {
            line(format!("  Notice: {notice}"));
        }
        line(String::new());
        line("Capacity receipt".into());
        line(format!("  {}", self.receipt.explanation));
        if let (Some(tokens), Some(cause)) = (
            self.receipt.effective_context_tokens,
            &self.receipt.effective_cause,
        ) {
            // The plan does not ask the daemon which settings it runs.
            line(if self.backend.as_deref() == Some("external") {
                format!(
                    "  The next daemon start uses {} tokens ({cause}).",
                    grouped(tokens)
                )
            } else {
                format!(
                    "  An engine start with these settings uses {} tokens ({cause}); the \
                     daemon applies changed settings when it starts.",
                    grouped(tokens)
                )
            });
        }
        line(String::new());
        line("Pins".into());
        let pin = |value: Option<u64>| value.map_or("automatic".into(), grouped);
        line(format!("  Context: {}", pin(self.pins.context_tokens)));
        if self.backend.as_deref() == Some("omlx") {
            line(format!(
                "  Instances: {}",
                pin(self.pins.instances.map(u64::from))
            ));
            if self
                .model
                .as_deref()
                .and_then(catalog_entry)
                .is_some_and(|entry| entry.family == quip_models::catalog::QWEN4_FAMILY)
            {
                line(format!(
                    "  PLE SSD offload: {}",
                    if self.pins.ple_ssd_offload {
                        "on"
                    } else {
                        "off"
                    }
                ));
            }
        }
        if self.backend.as_deref() == Some("llama.cpp") {
            line(format!(
                "  Output tokens: {}",
                self.pins
                    .output_tokens
                    .map_or("default".into(), |tokens| grouped(u64::from(tokens)))
            ));
            line("  Quantization: no setting in this release".into());
            if let Some(gpus) = &self.pins.gpus {
                line(format!("  GPUs: {}", gpus.text()));
            }
        }
        line(String::new());
        let prediction = &self.prediction;
        line("Predicted decision".into());
        if let Some(error) = &prediction.error {
            line(format!("  Cannot run: {error}"));
        }
        if let Some(tier) = &prediction.quantization {
            line(format!("  Quantization: {tier}"));
        }
        if let Some(tokens) = prediction.context_tokens {
            line(format!(
                "  Context: {}{} tokens{}",
                if prediction.upper_bound {
                    "at most "
                } else {
                    ""
                },
                grouped(tokens),
                prediction
                    .limited_by
                    .as_ref()
                    .map_or(String::new(), |limit| format!(", limited by {limit}"))
            ));
        }
        if self.backend.as_deref() == Some("llama.cpp")
            && prediction.instances == 1
            && prediction.parallel == 1
        {
            line("  Probe setup: 1 model copy, 1 request at a time".into());
        } else {
            line(format!(
                "  Instances: {} with {} inference slot{} each",
                prediction.instances,
                prediction.parallel,
                if prediction.parallel == 1 { "" } else { "s" }
            ));
        }
        if let Some(tokens) = prediction.output_tokens {
            line(format!("  Output: {} tokens", grouped(u64::from(tokens))));
        }
        if !prediction.devices.is_empty() {
            line(format!(
                "  GPU memory per GPU, at {} tokens:",
                grouped(prediction.context_tokens.unwrap_or(0))
            ));
            for device in &prediction.devices {
                line(format!(
                    "  - {}: {}, {} MiB available to the worker, {} MiB predicted",
                    short_label(&device.label),
                    free_text(device.free_bytes, device.quip_worker_bytes),
                    grouped(mib_floor(device.available_bytes)),
                    grouped(device.predicted_bytes.div_ceil(1 << 20))
                ));
            }
            if !prediction.tensor_split.is_empty() {
                let counts: Vec<String> = prediction
                    .tensor_split
                    .iter()
                    .map(ToString::to_string)
                    .collect();
                line(format!(
                    "  Tensor split: {} of {} llama.cpp layer slots; pipeline parallelism {}",
                    counts.join(", "),
                    prediction.tensor_split.iter().sum::<u32>(),
                    prediction.pipeline.unwrap_or(PIPELINE_MODE).as_str()
                ));
            }
        } else if let Some(vram) = &prediction.vram {
            let free = free_text(vram.free_bytes, vram.quip_worker_bytes);
            let mut text = format!(
                "  GPU memory: {free}, {} MiB available to the worker",
                grouped(mib_floor(vram.available_bytes))
            );
            if let Some(predicted) = vram.predicted_bytes {
                let _ = write!(
                    text,
                    ", {} MiB predicted",
                    grouped(predicted.div_ceil(1 << 20))
                );
            }
            line(text);
        }
        if !prediction.quantizations.is_empty() {
            line("  Quantization ladder, best quality first:".into());
            for candidate in &prediction.quantizations {
                let verdict = if prediction.quantization.as_deref() == Some(&candidate.tier) {
                    format!(
                        "chosen, {} tokens",
                        grouped(candidate.predicted_context_tokens.unwrap_or(0))
                    )
                } else {
                    candidate.reason.clone().unwrap_or_default()
                };
                line(format!(
                    "  - {} (rank {}{}): {verdict}",
                    candidate.tier,
                    candidate.quality_rank,
                    if candidate.downloadable {
                        ""
                    } else {
                        ", planning data only"
                    }
                ));
            }
        }
        if !prediction.instance_options.is_empty() {
            line("  Instance counts:".into());
            for option in &prediction.instance_options {
                let count = option.instances.unwrap_or(1);
                let verdict = match (option.context_tokens, &option.reason) {
                    (_, Some(reason)) if !option.available => format!("unavailable: {reason}"),
                    (Some(tokens), Some(reason)) => {
                        format!("{} tokens each; {reason}", grouped(tokens))
                    }
                    (Some(tokens), None) => format!("{} tokens each", grouped(tokens)),
                    (None, _) => "no prediction".into(),
                };
                line(format!("  - {count}: {verdict}"));
            }
        }
        for reason in &prediction.reasons {
            line(format!("  {reason}"));
        }
        if let Some(estimate) = &prediction.estimate {
            line(format!(
                "  Coefficients: {estimate}{}; a probe measures them.",
                if prediction.devices.is_empty() {
                    ""
                } else {
                    ", with per-GPU shares from the GGUF layer sizes and the two-GPU \
                     qualification of 2026-12-12"
                }
            ));
        }
        line(String::new());
        let planned = grouped(self.fallback.planned);
        let fallback = if self.fallback.applies {
            format!(
                "{} tokens, which sets this profile's ceiling until a probe measures it",
                grouped(self.fallback.current)
            )
        } else if self.backend.as_deref() == Some("external") {
            format!("{planned} tokens, the endpoint's configured context")
        } else if self
            .pins
            .context_tokens
            .is_some_and(|pin| pin > self.fallback.current)
        {
            format!(
                "{planned} tokens for an automatic context. The memory estimate limits the \
                 saved context to {} tokens",
                grouped(self.fallback.current)
            )
        } else if self.pins.context_tokens.is_some() {
            format!(
                "{planned} tokens for an automatic context; the saved context pin sets this \
                 profile's ceiling"
            )
        } else {
            match self.fallback.set_by {
                CeilingSource::Restored => {
                    format!(
                        "{planned} tokens; the restored measurement sets this profile's ceiling"
                    )
                }
                CeilingSource::CarriedOver => format!(
                    "{planned} tokens; the carried-over measurement sets this profile's ceiling"
                ),
                CeilingSource::Floor { gpus } => format!(
                    "{planned} tokens; a measurement on {} sets a provisional ceiling until a \
                     probe measures these GPUs",
                    crate::capacity::gpu_count(gpus)
                ),
                // An automatic profile left unmeasured is the fallback's
                // own line above; a plan without a backend comes here.
                CeilingSource::Receipt | CeilingSource::Unmeasured => {
                    format!("{planned} tokens; the matching receipt sets this profile's ceiling")
                }
            }
        };
        line(format!("Fallback without a matching receipt: {fallback}."));
        line(format!("Duration: {}", self.duration.disruption));
        for note in &self.notes {
            line(format!("Note: {note}"));
        }
        out
    }
}

fn optional_mib(mib: Option<u64>) -> String {
    mib.map_or("unknown".into(), |mib| format!("{} MiB", grouped(mib)))
}

/// `24,066 MiB free`, or with Quip's worker on the GPU, `24,066 MiB free
/// with Quip's worker unloaded (5,041 MiB free now)`.
fn free_text(free_bytes: u64, quip_worker_bytes: u64) -> String {
    if quip_worker_bytes > 0 {
        format!(
            "{} MiB free with Quip's worker unloaded ({} MiB free now)",
            grouped(mib_floor(free_bytes)),
            grouped(mib_floor(free_bytes.saturating_sub(quip_worker_bytes)))
        )
    } else {
        format!("{} MiB free", grouped(mib_floor(free_bytes)))
    }
}

/// `GPU 0` of `GPU 0 (GPU-e97ced9a…)`; a label without an index stays
/// whole.
fn short_label(label: &str) -> &str {
    label
        .split_once(" (")
        .filter(|(short, _)| short.starts_with("GPU "))
        .map_or(label, |(short, _)| short)
}

impl PlanListedGpu {
    /// What the GPU does for the model: `CUDA0, layers 0–19 and the vision
    /// projector`, or why the model does not use it.
    fn role(&self) -> String {
        match (self.cuda_index, &self.reason) {
            (Some(cuda), _) => {
                let mut role = format!("CUDA{cuda}");
                if let Some(holding) = &self.holding {
                    role.push_str(", ");
                    role.push_str(&holding.text());
                }
                if self.unqualified {
                    role.push_str("; not a qualified model");
                }
                role
            }
            (None, Some(reason)) => format!("not used, {reason}"),
            (None, None) => "not used".into(),
        }
    }
}

fn eligibility_section(eligibility: &Eligibility, free_mib: Option<u64>) -> PlanEligibility {
    PlanEligibility {
        eligible: eligibility.unmet.is_empty(),
        unmet: eligibility.unmet.iter().map(|unmet| unmet.line()).collect(),
        notices: eligibility.notices.clone(),
        gpus: Vec::new(),
        gpu: eligibility.gpu.as_ref().map(|gpu| PlanGpu {
            name: gpu.device.name.clone(),
            memory_total_mib: gpu.device.memory_total_mib,
            free_mib,
            unqualified: gpu.unqualified,
        }),
    }
}

/// The receipt section and what sets the profile's ceiling: a matching
/// receipt or, with `earlier`, what the earlier measurements give a launch
/// for a missing or stale one (a restored or carried-over receipt, or a
/// provisional floor). `facts` are the plan's host facts, which a stale
/// receipt's report is compared with.
fn receipt_section(
    target: &CapacityTarget,
    lookup: ReceiptLookup,
    report: Option<&CapacityProbeReport>,
    facts: &[HostFact],
    earlier: Option<Earlier>,
) -> (PlanReceipt, CeilingSource, ContextCapacity) {
    // What an earlier measurement gives in place of a missing or stale
    // receipt, and the sentence that says so.
    let substitute = earlier.as_ref().and_then(|earlier| {
        if let Some(restored) = earlier.restored() {
            let (tokens, date) = (
                grouped(restored.context_tokens),
                utc_date(restored.measured_at_ms),
            );
            return Some(if earlier.carried_over() {
                (
                    CeilingSource::CarriedOver,
                    format!(
                        "A measurement of {tokens} tokens from {date} on the GPUs this profile \
                         uses is carried over; the host now lists more GPUs. The next engine \
                         start saves it for this profile."
                    ),
                )
            } else {
                (
                    CeilingSource::Restored,
                    format!(
                        "An earlier measurement of {tokens} tokens from {date} matches this \
                         host and profile; the next engine start restores it."
                    ),
                )
            });
        }
        // `floor.tokens` is the measurement at most the split's static
        // ceiling, so the sentence names it as the ceiling.
        earlier.floor.map(|floor| {
            (
                CeilingSource::Floor { gpus: floor.gpus },
                format!(
                    "A measurement on {} from {} sets a provisional ceiling of {} tokens until \
                     a probe measures the GPUs this profile uses.",
                    crate::capacity::gpu_count(floor.gpus),
                    utc_date(floor.measured_at_ms),
                    grouped(floor.tokens)
                ),
            )
        })
    });
    let mut section = PlanReceipt {
        state: "missing",
        context_tokens: None,
        instances: None,
        measured_on: None,
        changes: Vec::new(),
        explanation: if substitute.is_some() {
            "No saved receipt for this host and profile.".into()
        } else {
            "No capacity measurement for this host and profile.".into()
        },
        effective_context_tokens: None,
        effective_cause: None,
    };
    let mut source = CeilingSource::Unmeasured;
    match &lookup {
        ReceiptLookup::Missing => {}
        ReceiptLookup::Matched(receipt) => {
            source = CeilingSource::Receipt;
            section.state = "matched";
            section.explanation = format!(
                "Measured {} tokens with {} instance{} on {}.",
                grouped(receipt.context_tokens),
                receipt.profile.instances,
                if receipt.profile.instances == 1 {
                    ""
                } else {
                    "s"
                },
                utc_date(receipt.measured_at_ms)
            );
        }
        ReceiptLookup::Stale { receipt, .. } => {
            section.state = "stale";
            section.changes = staleness_with_facts(receipt, report, target, facts)
                .iter()
                .map(ToString::to_string)
                .collect();
            section.explanation = format!(
                "The saved measurement of {} tokens from {} is for another host or profile: {}.{}",
                grouped(receipt.context_tokens),
                utc_date(receipt.measured_at_ms),
                if section.changes.is_empty() {
                    "the profile changed".into()
                } else {
                    section.changes.join("; ")
                },
                // An earlier measurement used in its place says itself
                // whether a probe is still needed.
                if substitute.is_some() {
                    ""
                } else {
                    " Run quip probe to measure this one."
                }
            );
        }
        ReceiptLookup::BelowMinimum(receipt) => {
            section.state = "below_minimum";
            section.explanation = format!(
                "The saved measurement of {} tokens is below the {}-token minimum and is ignored.",
                grouped(receipt.context_tokens),
                grouped(crate::capacity::MINIMUM_RECEIPT_TOKENS)
            );
        }
        ReceiptLookup::Invalid(reason) => {
            section.state = "invalid";
            section.explanation = format!("The saved measurement cannot be used: {reason}.");
        }
    }
    if let ReceiptLookup::Matched(receipt)
    | ReceiptLookup::Stale { receipt, .. }
    | ReceiptLookup::BelowMinimum(receipt) = &lookup
    {
        section.context_tokens = Some(receipt.context_tokens);
        section.instances = Some(receipt.profile.instances);
        section.measured_on = Some(utc_date(receipt.measured_at_ms));
    }
    if let Some((by, sentence)) = substitute {
        source = by;
        section.explanation.push(' ');
        section.explanation.push_str(&sentence);
    }
    let capacity = match earlier {
        Some(earlier) => target.resolve_with_floor(earlier.lookup, earlier.floor),
        None => target.resolve_lookup(lookup),
    };
    section.effective_context_tokens = Some(capacity.limit);
    section.effective_cause = Some(capacity.cause());
    (section, source, capacity)
}

fn empty_prediction() -> PlanPrediction {
    PlanPrediction {
        quantization: None,
        context_tokens: None,
        output_tokens: None,
        instances: 1,
        parallel: 1,
        limited_by: None,
        upper_bound: false,
        error: None,
        quantizations: Vec::new(),
        instance_options: Vec::new(),
        reasons: Vec::new(),
        vram: None,
        estimate: None,
        devices: Vec::new(),
        tensor_split: Vec::new(),
        pipeline: None,
    }
}

/// The smaller of a prediction and a pin, and what limits it.
fn limit(predicted: u64, pin: Option<u64>, model_limit: u64, predicted_by: &str) -> (u64, String) {
    match pin {
        Some(pin) if pin < predicted => (pin, "the context pin".into()),
        _ if predicted >= model_limit => (model_limit, "the model limit".into()),
        _ => (predicted, predicted_by.into()),
    }
}

/// Before sampling live memory, a matching report can indicate a possible
/// resume. Estimate the recheck and the next trial from the latest pass.
fn mac_resume_duration(
    state: &Path,
    target: &CapacityTarget,
    report: &CapacityProbeReport,
) -> Option<PlanDuration> {
    let (Some(pass), _) = mac_search_hint(
        state,
        target,
        report.profile.instances,
        None,
        report,
        crate::capacity::current_receipt(state, &target.profile).as_ref(),
    )?
    else {
        return None;
    };
    let worst_seconds = MAC_EXTENDED_HARD_BUDGET.as_secs();
    let expected_seconds = report
        .steps
        .iter()
        .rev()
        .find(|s| {
            s.kind == crate::capacity::ProbeStepKind::Validate
                && s.outcome == crate::capacity::ProbeStepOutcome::Passed
                && s.context_tokens == Some(pass)
        })
        .and_then(|s| s.duration_ms)
        .map_or(MAC_EXPECTED_SECONDS, |ms| 2 * ms.div_ceil(1_000))
        .clamp(MAC_EXPECTED_SECONDS, worst_seconds);
    Some(PlanDuration {
        expected_seconds,
        worst_seconds,
        disruption: format!(
            "about {} minutes. If the previous search resumes and the recheck plus a new trial need more than 15 minutes, allow up to 45 minutes total. Allow extra time for running work to finish and for model shutdown and restart. --plan stops nothing.",
            expected_seconds.div_ceil(60)
        ),
    })
}

fn omlx_plan(context: &PlanContext<'_>, managed: &ManagedOmlxSettings) -> Option<ProbePlan> {
    let entry = catalog_entry(&managed.model)?;
    let memory = context.facts.mac().and_then(|mac| mac.memory_bytes);
    let maximum =
        maximum_instances_for_reserve(memory.unwrap_or(0), managed.os_reserve_percent).max(1);
    // The plan shows `context.facts`, so the receipt lookup and the
    // staleness diff use them instead of a second detection.
    let target = CapacityTarget::omlx_with_maximum(managed, maximum, context.facts)?;
    let report = read_report(context.state_dir, &target.profile.backend, entry.id)
        .ok()
        .flatten();
    let (receipt, set_by, _) = receipt_section(
        &target,
        target.lookup(context.state_dir),
        report.as_ref(),
        &context.facts.fingerprint_facts(),
        None,
    );
    let model_limit = u64::from(entry.mac_profile.context_tokens);
    let cost = InstanceCost::for_mac(
        &target,
        target.instances,
        memory.unwrap_or(0),
        report.as_ref(),
    );
    let pin = managed.context_tokens.map(u64::from);
    let instances = plan_mac_with_reserve(
        &MacInstanceInputs {
            memory_bytes: memory.unwrap_or(0),
            cost,
            model_limit,
            pinned: managed.instances.map(|count| count.get()),
        },
        managed.os_reserve_percent,
        pin,
    );
    let mut prediction = empty_prediction();
    prediction.instances = instances.instances;
    prediction.parallel = instances.parallel;
    prediction.instance_options = instances.alternatives;
    prediction.reasons = instances.reasons;
    let budget = instances.budget_bytes.unwrap_or(0);
    match instance_context(instances.instances, budget, cost, model_limit) {
        Some(predicted) => {
            let predicted_by = if cost.measured {
                "the memory budget at the measured cost per token"
            } else {
                "the memory budget at the estimated cost per token"
            };
            let (tokens, mut limited_by) = limit(predicted, pin, model_limit, predicted_by);
            if pin.is_none_or(|pin| pin >= predicted) {
                // The probe's own budget is at most the plan's. Only the
                // cost per token can still raise its ceiling, and only while
                // it is an estimate below the model limit.
                limited_by.push_str("; the probe's 12% host reserve can lower it");
                prediction.upper_bound = tokens == model_limit || cost.measured;
            }
            prediction.context_tokens = Some(tokens);
            prediction.limited_by = Some(limited_by);
            prediction.reasons.push(format!(
                "The plan reserves {}% of unified memory for macOS. The probe also keeps 12% of memory free beside what other applications use when it starts.",
                managed.os_reserve_percent,
            ));
        }
        None if instances.instances == 0 => {
            prediction.error = Some("no instance of the model fits this Mac's memory".into());
        }
        None => {
            prediction.error = Some(format!(
                "{} resident instance{} do not fit this Mac's memory budget",
                instances.instances,
                if instances.instances == 1 { "" } else { "s" }
            ));
        }
    }
    if !cost.measured {
        prediction.estimate = Some(format!(
            "planning estimates of the {} profile's resident memory and cost per token",
            quip_models::catalog::mac_ladder(entry).first()?.id
        ));
    }
    // The output limit follows the context a launch would stage: the
    // predicted ceiling, or the fallback without a prediction.
    let staged = prediction.context_tokens.unwrap_or(target.fallback);
    prediction.output_tokens = Some(crate::engine::omlx::output_tokens(
        entry.mac_profile.max_output_tokens,
        u32::try_from(staged).unwrap_or(u32::MAX),
    ));
    let eligibility = Eligibility::omlx(context.facts);
    Some(ProbePlan {
        schema: PROBE_PLAN_SCHEMA,
        profile: "saved",
        backend: Some(target.profile.backend.clone()),
        model: Some(entry.id.into()),
        host: placeholder_host(),
        eligibility: eligibility_section(&eligibility, None),
        receipt,
        pins: PlanPins {
            context_tokens: pin,
            instances: managed.instances.map(|count| count.get()),
            output_tokens: None,
            quantization: None,
            ple_ssd_offload: target.profile.ple_ssd_offload,
            gpus: None,
        },
        prediction,
        fallback: PlanFallback {
            current: target.fallback,
            planned: super::mac_default(
                entry.id,
                memory,
                managed.os_reserve_percent,
                managed.instance_count().get().min(maximum),
                target.profile.ple_ssd_offload,
                u64::from(entry.mac_profile.context_tokens),
            ),
            applies: target.automatic && set_by == CeilingSource::Unmeasured,
            set_by,
        },
        duration: if context.settings.capacity.plan.is_some() {
            // An explicit rows plan has a separate clock for each pass.
            PlanDuration {
                expected_seconds: 2 * 20 * 60,
                worst_seconds: 2 * 45 * 60,
                disruption: "With capacity.plan, allow up to 45 minutes each for capacity and concurrent requests. Allow extra time to finish running work and restart the model. --plan stops nothing.".into(),
            }
        } else if let Some(duration) = report
            .as_ref()
            .and_then(|report| mac_resume_duration(context.state_dir, &target, report))
        {
            duration
        } else {
            PlanDuration {
                expected_seconds: MAC_EXPECTED_SECONDS,
                worst_seconds: MAC_WORST_SECONDS,
                disruption: format!(
                    "about {} minutes, {}-minute measurement limit including retries. \
                     Allow extra time for running work to finish and for model shutdown \
                     and restart. --plan stops nothing.",
                    MAC_EXPECTED_SECONDS / 60,
                    MAC_WORST_SECONDS / 60
                ),
            }
        },
        notes: vec![
            "The probe may test a smaller context than predicted to stay within its time budget."
                .into(),
        ],
    })
}

fn llama_plan(context: &PlanContext<'_>, managed: &ManagedLlamaSettings) -> Option<ProbePlan> {
    // Setup reuses verified files even when no backend has been saved.
    // Resolve once so both the current and automatic plans use those files.
    let (entry, tier) =
        super::super::installed_tier(context.settings, context.config_dir, managed)?;
    // The GPUs a launch would use, read now, which refreshes the inventory
    // cache the terminal reads.
    let (eligibility, detected) = Eligibility::llama_with_inventory(
        context.facts,
        context.gpus,
        context.options,
        &context.settings.effective_gpus(),
    );
    if let Some(reading) = &detected {
        reading.cache(context.state_dir, context.facts);
    }
    let gpus = detected
        .as_ref()
        .map_or(GpuFacts::Unknown, DetectedGpus::receipt_facts);
    let pinned_gpus = (context.facts.os == "linux")
        .then(|| PlanGpus::of(&context.settings.effective_gpus(), detected.as_ref()));
    let for_profile = |profile: &ManagedLlamaSettings| {
        CapacityTarget::llama_preview(
            profile,
            tier,
            crate::engine::linux_provision::Build::for_state(context.state_dir, entry),
            context.facts,
            context.settings.capacity.allow_partial_offload,
            &gpus,
        )
    };
    let preview = for_profile(managed)?;
    let target = &preview.target;
    let report = read_report(context.state_dir, &target.profile.backend, entry.id)
        .ok()
        .flatten();
    let host_facts = context.facts.fingerprint_facts();
    let lookup = target.lookup(context.state_dir);
    // A launch restores, carries over or floors from earlier measurements,
    // so the plan's effective ceiling does too, without writing.
    let earlier = validations::resolve(context.state_dir, target, &host_facts, lookup.clone());
    let (receipt, set_by, capacity) =
        receipt_section(target, lookup, report.as_ref(), &host_facts, Some(earlier));
    let used: Vec<&SelectedGpu> = eligibility
        .gpus
        .as_ref()
        .map(|selection| selection.launched().iter().collect())
        .unwrap_or_default();
    let split = used.len() > 1;
    // `the GPU` or `the GPUs` in notes.
    let the_gpus = if split { "the GPUs" } else { "the GPU" };
    let mut notes = Vec::new();
    let free_rows = if used.is_empty() {
        Vec::new()
    } else {
        match context.gpus.free_memory() {
            Ok(rows) => rows,
            Err(error) => {
                notes.push(format!(
                    "Could not read {} free memory: {error}.",
                    if split { "the GPUs'" } else { "the GPU's" }
                ));
                Vec::new()
            }
        }
    };
    let free_of = |uuid: &str| {
        free_rows
            .iter()
            .find(|row| row.uuid == uuid)
            .and_then(|row| row.free_mib)
    };
    let free_mib = eligibility
        .gpu
        .as_ref()
        .and_then(|gpu| free_of(&gpu.device.uuid));
    // A probe stops Quip's own worker before it measures, so the plan
    // counts the worker's memory as free on each GPU. Other compute
    // processes stay.
    let mut quip_worker_mib = vec![0; used.len()];
    if !used.is_empty() {
        match context.gpus.compute_apps() {
            Ok(apps) => {
                let (quip, others): (Vec<_>, Vec<_>) = apps
                    .iter()
                    .filter(|app| used.iter().any(|gpu| gpu.device.uuid == app.gpu_uuid))
                    .partition(|app| (context.quip_process)(app.pid));
                let used_mib = |apps: &[&GpuComputeApp]| -> u64 {
                    apps.iter().filter_map(|app| app.used_mib).sum()
                };
                if quip.iter().any(|app| app.used_mib.is_none()) {
                    notes.push(format!(
                        "Quip's own llama.cpp worker is on {the_gpus}, but the driver does not \
                         report its memory, so the prediction uses the memory free now; more \
                         is free once the worker unloads."
                    ));
                } else if !quip.is_empty() {
                    for (slot, gpu) in used.iter().enumerate() {
                        let on: Vec<&GpuComputeApp> = quip
                            .iter()
                            .copied()
                            .filter(|app| app.gpu_uuid == gpu.device.uuid)
                            .collect();
                        quip_worker_mib[slot] = used_mib(&on);
                    }
                    notes.push(format!(
                        "Quip's own llama.cpp worker uses {} MiB of GPU memory. A probe stops it \
                         before measuring, so the prediction counts that memory as free.",
                        grouped(quip_worker_mib.iter().sum())
                    ));
                }
                if !others.is_empty() {
                    let mut pids: Vec<u32> = others.iter().map(|app| app.pid).collect();
                    pids.sort_unstable();
                    pids.dedup();
                    let one = pids.len() == 1;
                    notes.push(format!(
                        "{} compute process{} outside Quip use{} {} MiB of GPU memory; the \
                         prediction uses the memory free beside {}.",
                        pids.len(),
                        if one { "" } else { "es" },
                        if one { "s" } else { "" },
                        grouped(used_mib(&others)),
                        if one { "it" } else { "them" },
                    ));
                }
            }
            Err(error) => notes.push(format!(
                "Could not list {} processes: {error}.",
                if split { "the GPUs'" } else { "the GPU's" }
            )),
        }
    }
    // Each used GPU's free memory with Quip's worker unloaded, in CUDA
    // order; `None` when any is unknown.
    let devices: Option<Vec<DeviceFree>> = used
        .iter()
        .zip(&quip_worker_mib)
        .map(|(gpu, worker)| {
            Some(DeviceFree {
                uuid: gpu.device.uuid.clone(),
                label: gpu.label(),
                memory_total_mib: gpu.device.memory_total_mib,
                free_bytes: free_of(&gpu.device.uuid)?
                    .saturating_add(*worker)
                    .saturating_mul(super::MIB),
            })
        })
        .collect::<Option<Vec<_>>>()
        .filter(|devices| !devices.is_empty());
    let limits_mib: Vec<_> = used
        .iter()
        .map(|gpu| {
            context
                .settings
                .capacity
                .gpus
                .limit_mib(&gpu.device.uuid, gpu.device.memory_total_mib)
        })
        .collect();
    let plan_free_bytes = devices.as_ref().map(|devices| {
        devices
            .iter()
            .zip(&limits_mib)
            .map(|(device, &limit)| free_for_limit(device.free_bytes, limit))
            .sum::<u64>()
    });
    for (gpu, &limit) in used.iter().zip(&limits_mib) {
        if let Some(limit) = limit {
            notes.push(format!(
                "The Quip allocation on {} is limited to {} MiB.",
                gpu.label(),
                grouped(limit)
            ));
        }
    }

    // The model's own limit, never the pin, which a split's counts would
    // follow.
    let model_limit = u64::from(entry.mac_profile.context_tokens);
    let pin = managed.context_tokens.map(u64::from);
    let mut prediction = empty_prediction();
    let candidate = entry.linux_candidate;
    let overhead = OverheadEstimate::find(
        candidate.gguf_architecture,
        candidate.backend_source_revision,
    );
    let mut chosen_model = None;
    // What each used GPU holds of the chosen tier, in CUDA order.
    let mut holdings: Vec<GpuHolding> = if split {
        Vec::new()
    } else {
        vec![GpuHolding {
            projector: entry.mac_profile.capabilities.supports_images,
            ..GpuHolding::whole()
        }]
    };
    match (devices, overhead) {
        (Some(devices), Some(overhead)) => {
            let plan = plan_for_tier(
                linux_ladder(entry),
                &QuantizationInputs {
                    devices: devices.clone(),
                    model_limit,
                    projector: ProjectorPlacement::Pinned,
                    overhead,
                    pipeline: PIPELINE_MODE,
                },
                &limits_mib,
                tier.id,
            );
            prediction.quantizations = plan.candidates;
            prediction.estimate = Some(overhead.source.into());
            let mut vram = PlanVram {
                free_bytes: plan.free_bytes,
                quip_worker_bytes: quip_worker_mib
                    .iter()
                    .sum::<u64>()
                    .saturating_mul(super::MIB),
                available_bytes: plan.available_bytes,
                predicted_bytes: None,
                fit: None,
            };
            match plan.chosen {
                Ok(choice) => {
                    // The GPU whose memory binds a split.
                    let predicted_by = choice
                        .split
                        .as_ref()
                        .and_then(|split| split.limited_by)
                        .and_then(|cuda| used.get(cuda))
                        .map_or_else(
                            || "predicted GPU memory at full offload".to_owned(),
                            |gpu| format!("{}'s memory", short_label(&gpu.label())),
                        );
                    let (tokens, limited_by) =
                        limit(choice.context_tokens, pin, model_limit, &predicted_by);
                    match &choice.split {
                        Some(tier_split) => {
                            let shares = tier_split.predict_at(&choice.model, tokens);
                            vram.predicted_bytes = Some(shares.iter().sum());
                            prediction.devices = tier_split
                                .devices
                                .iter()
                                .zip(&shares)
                                .zip(&quip_worker_mib)
                                .enumerate()
                                .map(|(cuda, ((device, &share), &worker))| PlanDevice {
                                    cuda_index: u32::try_from(cuda).unwrap_or(u32::MAX),
                                    label: device.label.clone(),
                                    free_bytes: device.free_bytes,
                                    quip_worker_bytes: worker.saturating_mul(super::MIB),
                                    available_bytes: device.available_bytes,
                                    predicted_bytes: share,
                                })
                                .collect();
                            prediction.tensor_split = tier_split.plan.counts.clone();
                            prediction.pipeline = Some(PIPELINE_MODE);
                            holdings = tier_split.plan.devices.iter().map(GpuHolding::of).collect();
                        }
                        None => {
                            vram.predicted_bytes = Some(choice.model.predict(tokens));
                            vram.fit = Some(choice.model.fit());
                        }
                    }
                    chosen_model = Some(choice.model);
                    prediction.quantization = Some(choice.tier);
                    prediction.context_tokens = Some(tokens);
                    prediction.limited_by = Some(limited_by);
                    if pin.is_some_and(|pin| pin > choice.context_tokens) {
                        notes.push(format!(
                            "The context pin of {} tokens is above the predicted ceiling; a \
                             load at the pin may fail for lack of GPU memory.",
                            grouped(pin.unwrap_or(0))
                        ));
                    }
                }
                Err(no_tier) => prediction.error = Some(no_tier.to_string()),
            }
            prediction.vram = Some(vram);
            for device in &devices {
                if available_vram(device.free_bytes) == 0 {
                    notes.push(if split {
                        format!(
                            "{} has less free memory than the 1,056 MiB reserve.",
                            device.label
                        )
                    } else {
                        "The GPU has less free memory than the 1,056 MiB reserve.".into()
                    });
                }
            }
        }
        (None, _) => {
            let unknown = used.iter().find(|gpu| free_of(&gpu.device.uuid).is_none());
            prediction.error = Some(match unknown {
                None => "no NVIDIA GPU meets the requirements".into(),
                Some(gpu) if split => format!("the free memory of {} is unknown", gpu.label()),
                Some(_) => "the GPU's free memory is unknown".into(),
            });
        }
        (_, None) => {
            prediction.error =
                Some("Quip has no GPU memory estimate for this model and backend".into());
        }
    }
    // The output limit follows the context a launch would stage: the
    // predicted ceiling, or the fallback without a prediction.
    let staged = prediction.context_tokens.map_or_else(
        || u32::try_from(target.fallback).unwrap_or(u32::MAX),
        |tokens| u32::try_from(tokens).unwrap_or(u32::MAX),
    );
    prediction.output_tokens = Some(managed.output_tokens_for(staged));
    // A second copy's shortfall is a one-GPU figure; a split names none.
    let instances = plan_linux_instances(
        chosen_model.as_ref(),
        plan_free_bytes.filter(|_| !split),
        prediction.context_tokens,
        used.len().max(1),
    );
    prediction.instances = instances.instances;
    prediction.parallel = instances.parallel;
    prediction.instance_options = instances.alternatives;
    prediction.reasons = instances.reasons;
    // A partial-offload preset carries no split, so the per-GPU layers are
    // the full-offload split a probe measures, not what a start loads.
    if !prediction.tensor_split.is_empty() && context.settings.capacity.allow_partial_offload {
        notes.push(
            "With allow_partial_offload, an engine start leaves each GPU's layers to \
             llama.cpp's fit, which can put part of the model on the CPU; the layers and \
             tensor split above are the full-offload split a probe measures."
                .into(),
        );
    }

    // Estimate ordinary chats at the effective launch window. The probe
    // tests a single request, often at a much larger context.
    if eligibility.is_eligible()
        && eligibility
            .gpus
            .as_ref()
            .and_then(|set| set.shared_driver())
            .is_some()
        && prediction.error.is_none()
        && prediction.quantization.as_deref() == Some(tier.id)
        && let Some(fit) = preview.packing(&capacity)
    {
        notes.push(format!(
            "{} Other GPU use, limited system RAM or a lower run limit can reduce the number of concurrent chats.",
            fit.estimate_note()
        ));
    }

    let mut eligibility_view = eligibility_section(&eligibility, free_mib);
    if let Some(selection) = eligibility
        .gpus
        .as_ref()
        .filter(|selection| selection.listed > 1)
    {
        eligibility_view.gpus = listed_gpus(
            selection,
            &context.settings.effective_gpus(),
            &holdings,
            &free_of,
        );
    }
    let (expected_seconds, worst_seconds) = if split {
        (LINUX_SPLIT_EXPECTED_SECONDS, LINUX_SPLIT_WORST_SECONDS)
    } else {
        (LINUX_EXPECTED_SECONDS, LINUX_WORST_SECONDS)
    };

    Some(ProbePlan {
        schema: PROBE_PLAN_SCHEMA,
        profile: "saved",
        backend: Some(target.profile.backend.clone()),
        model: Some(entry.id.into()),
        host: placeholder_host(),
        eligibility: eligibility_view,
        receipt,
        pins: PlanPins {
            context_tokens: pin,
            instances: None,
            output_tokens: managed.output_tokens,
            quantization: None,
            ple_ssd_offload: false,
            gpus: pinned_gpus,
        },
        prediction,
        fallback: PlanFallback {
            current: target.fallback,
            planned: if target.automatic {
                target.fallback
            } else {
                let mut automatic = managed.clone();
                automatic.context_tokens = None;
                for_profile(&automatic)?.target.fallback
            },
            applies: target.automatic && set_by == CeilingSource::Unmeasured,
            set_by,
        },
        duration: PlanDuration {
            expected_seconds,
            worst_seconds,
            disruption: format!(
                "a probe stops the model for {}; --plan stops nothing",
                probe_duration_on("llama.cpp", used.len())
            ),
        },
        notes,
    })
}

/// Every GPU `selection` lists, in the driver's index order, with what
/// each used one holds (`holdings`, in CUDA order, empty when no tier is
/// chosen) and its free memory now from `free_of`.
fn listed_gpus(
    selection: &crate::capacity::host::GpuSelection,
    choice: &GpuChoice,
    holdings: &[GpuHolding],
    free_of: &dyn Fn(&str) -> Option<u64>,
) -> Vec<PlanListedGpu> {
    let mut rows: Vec<PlanListedGpu> = selection
        .used
        .iter()
        .enumerate()
        .map(|(cuda, gpu)| {
            let holding = holdings.get(cuda).cloned();
            PlanListedGpu {
                index: gpu.details.as_ref().and_then(|details| details.index),
                label: gpu.label(),
                name: gpu.device.name.clone(),
                memory_total_mib: gpu.device.memory_total_mib,
                free_mib: free_of(&gpu.device.uuid),
                eligible: true,
                reason: None,
                used: true,
                cuda_index: u32::try_from(cuda).ok(),
                layers: holding.as_ref().and_then(GpuHolding::layers),
                projector: holding.as_ref().is_some_and(|holding| holding.projector),
                output: holding.as_ref().is_some_and(|holding| holding.output),
                holding,
                unqualified: gpu.unqualified,
            }
        })
        .chain(selection.excluded.iter().map(|gpu| PlanListedGpu {
            index: gpu.details.as_ref().and_then(|details| details.index),
            label: gpu.label(),
            name: gpu.device.name.clone(),
            memory_total_mib: gpu.device.memory_total_mib,
            free_mib: free_of(&gpu.device.uuid),
            eligible: !matches!(gpu.reason, Exclusion::Ineligible(_)),
            reason: Some(gpu.reason_for(choice)),
            used: false,
            cuda_index: None,
            layers: None,
            projector: false,
            output: false,
            holding: None,
            unqualified: false,
        }))
        .collect();
    // The driver's order; a GPU without an index keeps its place after
    // those with one.
    rows.sort_by_key(|row| row.index.unwrap_or(u32::MAX));
    rows
}

fn external_plan(context: &PlanContext<'_>, external: &ExternalQwenSettings) -> Option<ProbePlan> {
    let target = CapacityTarget::external(external, context.facts);
    let (receipt, set_by, _) = receipt_section(
        &target,
        target.lookup(context.state_dir),
        None,
        &context.facts.fingerprint_facts(),
        None,
    );
    let mut prediction = empty_prediction();
    prediction.context_tokens = Some(target.configured);
    prediction.limited_by = Some("the configured endpoint limit".into());
    prediction.instances = target.profile.instances;
    Some(ProbePlan {
        schema: PROBE_PLAN_SCHEMA,
        profile: "saved",
        backend: Some("external".into()),
        model: Some(external.model.clone()),
        host: placeholder_host(),
        eligibility: PlanEligibility {
            eligible: true,
            unmet: Vec::new(),
            notices: Vec::new(),
            gpu: None,
            gpus: Vec::new(),
        },
        receipt,
        pins: PlanPins {
            context_tokens: Some(target.configured),
            instances: Some(target.profile.instances),
            output_tokens: None,
            quantization: None,
            ple_ssd_offload: false,
            gpus: None,
        },
        prediction,
        fallback: PlanFallback {
            current: target.fallback,
            planned: conservative_fallback(FallbackHost::External, target.configured),
            applies: false,
            set_by,
        },
        duration: PlanDuration {
            expected_seconds: 0,
            worst_seconds: 0,
            disruption: "Quip does not probe an external endpoint; its configured context \
                         applies"
                .into(),
        },
        notes: Vec::new(),
    })
}

fn unsupported(facts: &HostFacts) -> ProbePlan {
    ProbePlan {
        schema: PROBE_PLAN_SCHEMA,
        profile: "none",
        backend: None,
        model: None,
        host: placeholder_host(),
        eligibility: PlanEligibility {
            eligible: false,
            unmet: vec![format!(
                "Platform: need native Apple Silicon macOS or x86_64 Linux; found {} {}",
                facts.os, facts.arch
            )],
            notices: Vec::new(),
            gpu: None,
            gpus: Vec::new(),
        },
        receipt: PlanReceipt {
            state: "not_applicable",
            context_tokens: None,
            instances: None,
            measured_on: None,
            changes: Vec::new(),
            explanation: "No managed backend runs on this platform.".into(),
            effective_context_tokens: None,
            effective_cause: None,
        },
        pins: PlanPins {
            context_tokens: None,
            instances: None,
            output_tokens: None,
            quantization: None,
            ple_ssd_offload: false,
            gpus: None,
        },
        prediction: empty_prediction(),
        fallback: PlanFallback {
            current: 0,
            planned: 0,
            applies: false,
            set_by: CeilingSource::Unmeasured,
        },
        duration: PlanDuration {
            expected_seconds: 0,
            worst_seconds: 0,
            disruption: "nothing to probe".into(),
        },
        notes: Vec::new(),
    }
}

fn placeholder_host() -> PlanHost {
    PlanHost {
        os: String::new(),
        arch: String::new(),
        fingerprint: String::new(),
        facts: Vec::new(),
    }
}
