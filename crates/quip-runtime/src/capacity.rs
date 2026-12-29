//! Context capacity receipts and the effective context ceiling.
//!
//! The effective ceiling is the smallest of the model limit, the backend's
//! launch limit, a context pin from the settings, and a measured capacity
//! receipt for this host and profile. A profile without a context pin is
//! automatic: a matching receipt sets its ceiling, and without one the
//! automatic window depends on the model and hardware, up to 262,144
//! tokens. With no inventory Linux starts at 32,768 tokens and a Mac
//! with unknown memory starts at 131,072. A probe writes receipts with
//! [`write_receipt`]. The daemon resolves a managed engine's receipt each
//! time it launches an engine generation, against the host facts read at
//! that launch, and stages the resolved ceiling and instance count. It
//! resolves an external endpoint's receipt when it starts.
//!
//! The probe's private records, its report, run, candidate and applied
//! records, live beside the receipts under `<state>/capacity/`, and so do
//! the earlier measurements of [`validations`], which restore, carry over
//! or floor a managed llama.cpp launch's context after a change of GPUs.
//! The host's facts and the managed backends' requirements are in
//! [`host`], and the probe's recall request and engine oracles in
//! [`probe`].

pub mod auto_probe;
pub mod elastic;
mod fingerprint;
pub mod gguf;
pub mod health;
pub(crate) mod mac_plans;
pub use mac_plans::{MacPlans, mac_plans};
pub mod host;
pub mod plan;
pub mod probe;
pub(crate) mod recheck;
mod records;
pub(crate) use records::full_profile_files;
#[cfg(all(test, target_os = "linux"))]
pub(crate) use records::write_full_context_report;
mod stale;
pub mod validations;

pub use elastic::rows_check::MacRowObservations;
pub use fingerprint::{
    HOST_FINGERPRINT_SCHEMA, HostFact, fingerprint, host_facts, host_fingerprint,
};
pub use records::{
    APPLIED_CAPACITY_SCHEMA_VERSION, AppliedCapacity, AppliedModel, AppliedWorker,
    CANDIDATE_LIFETIME_MS, CAPACITY_HISTORY_ENTRIES, CAPACITY_RECORD_SCHEMA_VERSION,
    CAPACITY_REPORT_SCHEMA_VERSION, CalibrationPoint, CapacityCandidate, CapacityEvent,
    CapacityEventKind, CapacityHistory, CapacityLimits, CapacityProbeReport, FullContextUsage,
    MAX_APPLIED_CAPACITY_BYTES, MAX_CANDIDATE_BYTES, MAX_CAPACITY_HISTORY_BYTES,
    MAX_CAPACITY_REPORT_BYTES, MAX_PROBE_RUN_BYTES, MemoryModel, OverheadPoint,
    PARTIAL_OFFLOAD_ALTERNATIVE, PlacementFacts, PlacementSignal, PlacementVerdict, PredictedLoad,
    ProbeAlternative, ProbeConditions, ProbeDecision, ProbeDevice, ProbeDeviceMemory, ProbeEngine,
    ProbeGpuUsage, ProbeLinuxUsage, ProbeLoad, ProbeMeasurements, ProbePhase, ProbeRun, ProbeStep,
    ProbeStepKind, ProbeStepOutcome, QuantizationCandidate, RESUME_LIFETIME_MS, VramFit, VramPoint,
    alternative_candidate_id, append_capacity_event, read_applied, read_candidate,
    read_capacity_history, read_full_context_report, read_probe_run, read_report, report_path,
    write_applied, write_candidate, write_probe_run, write_report,
};
pub use stale::{StaleChange, StaleField, staleness, staleness_with_facts};

use crate::{
    capacity::host::{GpuFacts, GpuSetFacts, HostFacts},
    engine::{linux_provision::Build as LinuxBuild, llama_weights::GgufTier},
    settings::{
        ExecutionSettings, ExternalQwenSettings, ManagedLlamaSettings, ManagedOmlxSettings,
        Settings,
        filesystem::{Directory, Lock},
    },
};
use quip_types::TimestampMs;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fmt::{self, Write as _},
    io,
    path::{Path, PathBuf},
};

pub const CAPACITY_RECEIPT_SCHEMA_VERSION: u32 = 1;
/// Receipts below Quip's smallest usable context are ignored: no chat could
/// hold its system prompt, tool schemas and output reserve in them.
pub const MINIMUM_RECEIPT_TOKENS: u64 = quip_agent::compaction::MINIMUM_CONTEXT_CEILING;
pub const MAX_CAPACITY_RECEIPT_BYTES: usize = 16 * 1024;
const RECEIPT_DIRECTORY: &str = "capacity";
const MAX_FIELD_BYTES: usize = 1024;

/// The host and inference profile a measurement applies to. A receipt is used
/// only when every field matches the running configuration, except that an
/// automatic instance policy accepts any count it could choose.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapacityProfile {
    /// Digest from [`host_fingerprint`].
    pub host: String,
    /// `omlx`, `llama.cpp` or `external`.
    pub backend: String,
    /// Backend release, environment identity and a digest of the launch
    /// settings that change what the backend allocates.
    pub backend_revision: String,
    pub model: String,
    /// Quantized weights identity: repository, revision and, for GGUF
    /// weights, the installed quantization tier after the last `:`. Empty
    /// when a user-managed endpoint does not report it.
    pub weights: String,
    pub instances: u32,
    pub ple_ssd_offload: bool,
}

impl CapacityProfile {
    /// PLE offload is a Qwen4 option. A resident model can still
    /// qualify for a full window without claiming an SSD embedding table.
    fn supports_ple_offload(&self) -> bool {
        self.backend == "omlx"
            && quip_models::catalog::catalog_entry(&self.model)
                .is_some_and(|entry| entry.family == quip_models::catalog::QWEN4_FAMILY)
    }

    fn validate(&self) -> Result<(), &'static str> {
        if self.backend.is_empty()
            || self.model.is_empty()
            || self.host.is_empty()
            || self.instances == 0
            || [
                &self.host,
                &self.backend,
                &self.backend_revision,
                &self.model,
                &self.weights,
            ]
            .iter()
            .any(|field| !bounded_text(field))
        {
            return Err("capacity profile identity is malformed");
        }
        Ok(())
    }

    /// A short digest of every profile field, for records that name a profile.
    pub fn digest(&self) -> String {
        let instances = self.instances.to_string();
        let offload = self.ple_ssd_offload.to_string();
        digest(&[
            "quip-capacity-profile-v1",
            &self.host,
            &self.backend,
            &self.backend_revision,
            &self.model,
            &self.weights,
            &instances,
            &offload,
        ])
    }
}

/// A measured stable context size. Writers must record the largest context
/// that passed their stability probe, not the largest one attempted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapacityReceipt {
    pub schema_version: u32,
    pub profile: CapacityProfile,
    pub context_tokens: u64,
    pub measured_at_ms: TimestampMs,
    /// The probe that produced the measurement.
    pub method: String,
}

impl CapacityReceipt {
    pub fn new(
        profile: CapacityProfile,
        context_tokens: u64,
        measured_at_ms: TimestampMs,
        method: impl Into<String>,
    ) -> Self {
        Self {
            schema_version: CAPACITY_RECEIPT_SCHEMA_VERSION,
            profile,
            context_tokens,
            measured_at_ms,
            method: method.into(),
        }
    }

    /// The digest of the receipt's compact JSON, which the applied-capacity
    /// record names to show which measurement a generation used.
    pub fn digest(&self) -> String {
        let bytes = serde_json::to_vec(self).unwrap_or_default();
        format!("sha256:{}", hex(&Sha256::digest(bytes)))
    }

    fn validate(&self) -> Result<(), &'static str> {
        if self.schema_version != CAPACITY_RECEIPT_SCHEMA_VERSION {
            return Err("unsupported capacity receipt schema");
        }
        if !(2..=i64::MAX as u64).contains(&self.context_tokens) {
            return Err("capacity receipt context is out of range");
        }
        self.profile
            .validate()
            .map_err(|_| "capacity receipt identity is malformed")?;
        if !bounded_text(&self.method) {
            return Err("capacity receipt identity is malformed");
        }
        Ok(())
    }
}

/// How many model instances a profile runs and which receipts can supply it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstancePolicy {
    /// The settings pin this count. Only a receipt measured with exactly
    /// this count matches.
    Pinned(u32),
    /// The probe chooses the count, at most `max` on this host. A receipt
    /// measured with any count from 1 through `max` matches, and its count
    /// becomes the effective one.
    Automatic { max: u32 },
}

impl InstancePolicy {
    fn accepts(self, measured: u32) -> bool {
        match self {
            Self::Pinned(count) => measured == count,
            Self::Automatic { max } => (1..=max).contains(&measured),
        }
    }

    fn describe(self) -> String {
        match self {
            Self::Pinned(count) => count.to_string(),
            Self::Automatic { max } => format!("automatic, at most {max}"),
        }
    }
}

/// The configured limits of one inference profile, without the measurement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapacityTarget {
    pub profile: CapacityProfile,
    /// The context pin, or the model limit when the context is automatic.
    /// A receipt never raises the ceiling above it.
    pub configured: u64,
    /// The model's own context limit, when known.
    pub model_limit: Option<u64>,
    /// No context pin: a matching receipt sets the ceiling, and without one
    /// `fallback` applies.
    pub automatic: bool,
    /// The estimated automatic window without a matching measurement.
    /// On a Mac a pin without a measurement is limited by known memory.
    pub fallback: u64,
    pub instances: InstancePolicy,
    /// `[capacity] allow_partial_offload` on managed llama.cpp: a context
    /// pin may exceed the full-offload measurement, because llama.cpp then
    /// puts what does not fit on the CPU.
    pub allow_partial_offload: bool,
    /// The GPUs a managed llama.cpp launch uses, whose set token, if any,
    /// ends `profile.backend_revision`. Other backends know no set. The
    /// daemon reads them with `nvidia-smi` at each launch, probe and
    /// capacity resolution; other callers read the inventory cache.
    pub gpus: GpuFacts,
}

/// A settings preview keeps a failed fit estimate distinct from the minimum
/// window used to construct a target. A matching measurement takes precedence.
pub struct GpuPreview {
    pub target: CapacityTarget,
    pub insufficient_budget: bool,
    tier: GgufTier,
    estimated: Option<u64>,
}

/// Estimated concurrent chat windows at the selected VRAM limits. The
/// 128K-only alternative can differ from a 256K slot on a serial worker.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GpuPacking {
    pub large: u8,
    pub small: u8,
    pub small_only: u8,
}

impl GpuPacking {
    /// The same estimate in the GPU editor and in an offline capacity plan.
    pub fn estimate_note(self) -> String {
        let mix = match (self.large, self.small) {
            (0, n) => format!("{n} × 128K"),
            (n, 0) => format!("{n} × 256K"),
            (a, b) => format!("{a} × 256K + {b} × 128K"),
        };
        if self.large > 0 && self.small_only > 1 {
            format!("Estimated fit: {mix} or {} × 128K.", self.small_only)
        } else {
            format!("Estimated fit: {mix}.")
        }
    }
}

/// Mandatory tensors in a full-offload split. Each GPU receives a
/// contiguous run with at least one allocated block. Prediction blocks
/// come after the allocated prefix and contribute nothing.
fn split_member_bytes(
    files: quip_models::catalog::LinuxModelFiles,
    count: usize,
    index: usize,
) -> Option<u64> {
    let layout = files.weights_bytes.layer_layout?;
    let blocks = layout.block_bytes.get(..layout.allocated_blocks as usize)?;
    let spare = blocks.len().checked_sub(count)?;
    let projector = files.projector_bytes.gpu_resident;
    if count < 2
        || index >= count
        || files.projector.is_some() != (projector > 0)
        || layout.output_bytes == 0
        || blocks.contains(&0)
    {
        return None;
    }
    if index == 0 {
        blocks.first()?.checked_add(projector)
    } else if index + 1 == count {
        blocks.last()?.checked_add(layout.output_bytes)
    } else {
        // Leave at least one block for every other card.
        blocks[index..=index + spare].iter().min().copied()
    }
}

impl GpuPreview {
    /// The first GPU in CUDA order whose configured budget cannot hold
    /// even its mandatory tensors in this full-offload split. Returns its
    /// full UUID and percentage. A missing result does not establish a fit.
    /// Recompute the preview when inputs change. A matching measurement
    /// takes precedence over this estimate.
    pub fn undersized_share(&self) -> Option<(&str, u8)> {
        if !self.insufficient_budget || self.target.allow_partial_offload {
            return None;
        }
        let set = self.target.gpus.known()?;
        let choice = set.limits.as_ref()?;
        if set.used.len() < 2 || set.used.len() != set.memory_total_mib.len() {
            return None;
        }
        for (index, (uuid, &total)) in set.used.iter().zip(&set.memory_total_mib).enumerate() {
            let percent = choice.percent(uuid);
            if !(1..100).contains(&percent) || total.is_none() {
                continue;
            }
            let bytes = split_member_bytes(self.tier.files, set.used.len(), index)?;
            if choice.limit_mib(uuid, total)? < bytes.div_ceil(1 << 20) {
                return Some((uuid, percent));
            }
        }
        None
    }

    /// Apply the same per-chat limit and split as launch. Do not read the
    /// driver here. Free memory can reduce concurrency at load time.
    pub fn packing(&self, capacity: &ContextCapacity) -> Option<GpuPacking> {
        use crate::engine::llama::GpuLayout;
        let window = capacity.limit;
        let small = elastic::ROOT_WINDOW;
        let large = small * 2;
        let set = self.target.gpus.known()?;
        if set.used.is_empty()
            || set.used.len() != set.memory_total_mib.len()
            || set.memory_total_mib.iter().any(Option::is_none)
            || window < small
            || self.target.allow_partial_offload
        {
            return None;
        }
        if capacity.measured.is_none()
            && (self.insufficient_budget || self.estimated.is_none_or(|limit| limit < window))
        {
            return None;
        }
        let entry = quip_models::catalog::catalog_entry(&self.target.profile.model)?;
        let linux = entry.linux_candidate;
        let files = self.tier.files;
        if self
            .target
            .profile
            .backend_revision
            .starts_with(LinuxBuild::B13085.revision())
            && plan::OverheadEstimate::find(linux.gguf_architecture, linux.backend_source_revision)
                == Some(plan::QWEN4_B13085_OVERHEAD)
            && let Some(shape) =
                GpuLayout::packing(entry, files, set, capacity, self.target.model_limit?)
        {
            let usable = shape.usable_pool()?;
            let slots = u64::from(shape.sequences());
            let pairs = if window >= large
                || (capacity.can_grow_shared() && capacity.configured >= large)
            {
                (usable / large).min(slots)
            } else {
                0
            };
            return Some(GpuPacking {
                large: pairs as u8,
                small: ((usable - pairs * large) / small).min(slots - pairs) as u8,
                small_only: (usable / small).min(slots) as u8,
            });
        }
        Some(GpuPacking {
            large: u8::from(window >= large),
            small: u8::from(window < large),
            small_only: 1,
        })
    }
}

impl CapacityTarget {
    /// The target for saved settings on this host as it is now. Managed
    /// llama.cpp names the quantization tier setup installs, and the GPUs
    /// the inventory cache under `state_dir` gives for the saved choice;
    /// [`Self::for_installation`] reads the tier of the verified weights
    /// instead, as the daemon does.
    pub fn for_settings(settings: &Settings, state_dir: &Path) -> Option<Self> {
        let host = HostFacts::detect();
        let gpus = GpuFacts::cached_for(settings, state_dir, &host);
        if let ExecutionSettings::ManagedLlamaCpp(managed) = &settings.execution {
            let entry = quip_models::catalog::catalog_entry(&managed.model)?;
            return Self::llama_on_build(
                managed,
                GgufTier::setup(entry),
                LinuxBuild::for_state(state_dir, entry),
                &host,
                settings.capacity.allow_partial_offload,
                &gpus,
            );
        }
        Self::for_settings_on(settings, &host, &gpus)
    }

    pub(crate) fn for_settings_on(
        settings: &Settings,
        host: &HostFacts,
        gpus: &GpuFacts,
    ) -> Option<Self> {
        match &settings.execution {
            ExecutionSettings::JournalOnly => None,
            ExecutionSettings::ExternalQwen(external) => Some(Self::external(external, host)),
            ExecutionSettings::ManagedOmlx(managed) => Self::omlx(managed, host),
            ExecutionSettings::ManagedLlamaCpp(managed) => {
                let entry = quip_models::catalog::catalog_entry(&managed.model)?;
                Self::llama(
                    managed,
                    GgufTier::setup(entry),
                    host,
                    settings.capacity.allow_partial_offload,
                    gpus,
                )
            }
        }
    }

    /// The target the daemon resolves for these settings and installation
    /// on this host as it is now: managed llama.cpp names the quantization
    /// tier of the verified weights under the config directory, and the
    /// GPUs the inventory cache under the state directory gives for the
    /// saved choice, without running `nvidia-smi`. Without verified weights
    /// it names the tier setup installs, because the engine cannot start
    /// until setup verifies them.
    pub fn for_installation(settings: &Settings, paths: &crate::RuntimePaths) -> Option<Self> {
        let host = HostFacts::detect();
        let gpus = GpuFacts::cached_for(settings, &paths.state, &host);
        Self::for_runtime_on(settings, paths, &host, &gpus)
    }

    /// Resolve the installed quantization and the active server from the
    /// same runtime paths, using the supplied host and GPU snapshot.
    pub fn for_runtime_on(
        settings: &Settings,
        paths: &crate::RuntimePaths,
        host: &HostFacts,
        gpus: &GpuFacts,
    ) -> Option<Self> {
        let ExecutionSettings::ManagedLlamaCpp(_) = &settings.execution else {
            return Self::for_settings_on(settings, host, gpus);
        };
        Some(Self::gpu_preview_for_runtime(settings, paths, host, gpus)?.target)
    }

    /// Use the installed tier and the model's catalog server when only the
    /// config directory is available. [`Self::for_runtime_on`] also accounts
    /// for a newer server installed to serve other models.
    pub fn for_installation_on(
        settings: &Settings,
        config_dir: &Path,
        host: &HostFacts,
        gpus: &GpuFacts,
    ) -> Option<Self> {
        let ExecutionSettings::ManagedLlamaCpp(_) = &settings.execution else {
            return Self::for_settings_on(settings, host, gpus);
        };
        Some(Self::gpu_preview(settings, config_dir, host, gpus)?.target)
    }

    /// Estimate the proposed device budgets with the installed weights
    /// and the model's catalog server.
    pub fn gpu_preview(
        settings: &Settings,
        config_dir: &Path,
        host: &HostFacts,
        gpus: &GpuFacts,
    ) -> Option<GpuPreview> {
        Self::gpu_preview_on(settings, config_dir, None, host, gpus)
    }

    /// Like [`Self::gpu_preview`] with the active installation's server.
    pub fn gpu_preview_for_runtime(
        settings: &Settings,
        paths: &crate::RuntimePaths,
        host: &HostFacts,
        gpus: &GpuFacts,
    ) -> Option<GpuPreview> {
        Self::gpu_preview_on(settings, &paths.config, Some(&paths.state), host, gpus)
    }

    fn gpu_preview_on(
        settings: &Settings,
        config_dir: &Path,
        state_dir: Option<&Path>,
        host: &HostFacts,
        gpus: &GpuFacts,
    ) -> Option<GpuPreview> {
        let ExecutionSettings::ManagedLlamaCpp(managed) = &settings.execution else {
            return None;
        };
        let (entry, tier) = installed_tier(settings, config_dir, managed)?;
        let build = state_dir.map_or_else(
            || LinuxBuild::for_model(entry),
            |state| LinuxBuild::for_state(state, entry),
        );
        Self::llama_preview(
            managed,
            tier,
            build,
            host,
            settings.capacity.allow_partial_offload,
            gpus,
        )
    }

    /// The external endpoint's target on a host with the facts `host`.
    pub(crate) fn external(external: &ExternalQwenSettings, host: &HostFacts) -> Self {
        let slots = external.inference_slots.try_into().unwrap_or(u32::MAX);
        Self {
            profile: CapacityProfile {
                host: fingerprint(&host.fingerprint_facts()),
                backend: "external".into(),
                // The endpoint can carry private query parameters.
                backend_revision: format!("endpoint {}", &digest(&[&external.endpoint])[..23]),
                model: external.model.clone(),
                weights: String::new(),
                instances: slots,
                ple_ssd_offload: false,
            },
            configured: external.context_tokens,
            model_limit: None,
            automatic: false,
            fallback: external.context_tokens,
            instances: InstancePolicy::Pinned(slots),
            allow_partial_offload: false,
            gpus: GpuFacts::default(),
        }
    }

    pub(crate) fn omlx(managed: &ManagedOmlxSettings, host: &HostFacts) -> Option<Self> {
        // Hosts whose memory Quip cannot read run at most one instance.
        let maximum = host
            .mac()
            .and_then(|mac| mac.memory_bytes)
            .map_or(1, |bytes| {
                crate::engine::omlx::maximum_instances_for_reserve(
                    bytes,
                    managed.os_reserve_percent,
                )
                .max(1)
            });
        Self::omlx_with_maximum(managed, maximum, host)
    }

    /// The managed oMLX target on a host with the facts `host` that runs at
    /// most `maximum` instances.
    pub(crate) fn omlx_with_maximum(
        managed: &ManagedOmlxSettings,
        maximum: u32,
        host: &HostFacts,
    ) -> Option<Self> {
        let entry = quip_models::catalog::catalog_entry(&managed.model)?;
        let artifact = entry.mac_artifact;
        let (version, environment) =
            crate::engine::omlx::provision::configured_identity(&managed.python);
        let model_limit = u64::from(entry.mac_profile.context_tokens);
        let configured = managed.context_tokens.map_or(model_limit, u64::from);
        let automatic = managed.context_tokens.is_none();
        let offload = managed.ple_ssd_offload();
        // Keep the saved pin in settings. Launch, probe and receipt identity
        // all use the same attainable count after an upgrade or migration.
        let pinned = managed.instances.map(|count| count.get().min(maximum));
        // Leave headroom until the probe measures this model on this Mac.
        let memory = host.mac().and_then(|mac| mac.memory_bytes);
        let fallback = if automatic {
            plan::mac_default(
                entry.id,
                memory,
                managed.os_reserve_percent,
                pinned.unwrap_or(1),
                offload,
                configured,
            )
        } else if let Some(memory) = memory {
            // Round the physical estimate, never an in-budget user pin.
            let fit = plan::mac_fit(
                entry.id,
                memory,
                managed.os_reserve_percent,
                pinned.unwrap_or(1),
                offload,
                model_limit,
            );
            configured.min(fit.unwrap_or_default().max(plan::MINIMUM_CONTEXT))
        } else {
            configured
        };
        // Aliases are lazy. Offer every copy that fits the chosen window
        // without shortening it, and load each only on concurrent demand.
        let instances = match (pinned, memory) {
            (Some(count), _) => count,
            (None, Some(bytes)) => (2..=maximum.min(16))
                .rev()
                .find(|&count| {
                    plan::mac_fit(
                        entry.id,
                        bytes,
                        managed.os_reserve_percent,
                        count,
                        offload,
                        model_limit,
                    )
                    .is_some_and(|tokens| tokens >= fallback)
                })
                .unwrap_or(1),
            (None, None) => 1,
        };
        // The host fingerprint includes total RAM. Changing the percentage
        // changes the guard ceiling, so prior receipts cannot raise it.
        let preset = digest(&[
            &crate::engine::omlx::capacity_preset_digest(entry),
            &managed.os_reserve_percent.to_string(),
        ]);
        Some(Self {
            profile: CapacityProfile {
                host: fingerprint(&host.fingerprint_facts()),
                backend: "omlx".into(),
                backend_revision: format!(
                    "{} {} preset:{}",
                    version,
                    &environment[..environment.len().min(16)],
                    short_digest(&preset),
                ),
                model: entry.id.into(),
                weights: format!("{}@{}", artifact.repository, artifact.revision),
                instances,
                ple_ssd_offload: offload,
            },
            configured,
            model_limit: Some(model_limit),
            automatic,
            fallback,
            instances: match pinned {
                Some(count) => InstancePolicy::Pinned(count),
                None => InstancePolicy::Automatic { max: maximum },
            },
            allow_partial_offload: false,
            gpus: GpuFacts::default(),
        })
    }

    /// The target of `model`, another installed catalog model a managed
    /// oMLX generation with `managed` serves beside the configured one: one
    /// instance, the settings' context pin, and PLE offload when the
    /// settings read it from the SSD and the model is a Qwen4. Its receipt
    /// is `<state>/capacity/omlx-<model>.json`, as a measurement of the
    /// model as the configured one with one instance writes it.
    pub(crate) fn omlx_other(
        managed: &ManagedOmlxSettings,
        model: &str,
        host: &HostFacts,
    ) -> Option<Self> {
        let entry = quip_models::catalog::catalog_entry(model)?;
        let other = ManagedOmlxSettings {
            model: entry.id.into(),
            instances: Some(std::num::NonZeroU32::MIN),
            ..managed.clone()
        };
        Self::omlx_with_maximum(&other, 1, host)
    }

    /// The managed llama.cpp target on a host with the facts `host`. `tier`
    /// is the installed quantization tier of `managed.model`. Its id names
    /// the weights, and its files feed the preset digest.
    /// `allow_partial_offload` lets a context pin exceed the measurement but
    /// leaves the profile alone: every probe measures the ceiling entirely
    /// on the GPU, so a receipt applies under either setting. `gpus` adds
    /// its set token unless the driver and host facts identify the same
    /// sole GPU. The preset digest of a launch on several GPUs covers
    /// their split. `None` for a model outside the catalog, or for a set whose
    /// split cannot be planned, which cannot launch either: a GPU's total
    /// memory is unknown, or the tier pins no layer layout.
    pub(crate) fn llama(
        managed: &ManagedLlamaSettings,
        tier: GgufTier,
        host: &HostFacts,
        allow_partial_offload: bool,
        gpus: &GpuFacts,
    ) -> Option<Self> {
        let entry = quip_models::catalog::catalog_entry(&managed.model)?;
        Self::llama_on_build(
            managed,
            tier,
            LinuxBuild::for_model(entry),
            host,
            allow_partial_offload,
            gpus,
        )
    }

    pub(crate) fn llama_on_build(
        managed: &ManagedLlamaSettings,
        tier: GgufTier,
        build: LinuxBuild,
        host: &HostFacts,
        allow_partial_offload: bool,
        gpus: &GpuFacts,
    ) -> Option<Self> {
        Some(Self::llama_preview(managed, tier, build, host, allow_partial_offload, gpus)?.target)
    }

    fn llama_preview(
        managed: &ManagedLlamaSettings,
        tier: GgufTier,
        build: LinuxBuild,
        host: &HostFacts,
        allow_partial_offload: bool,
        gpus: &GpuFacts,
    ) -> Option<GpuPreview> {
        let entry = quip_models::catalog::catalog_entry(&managed.model)?;
        let candidate = entry.linux_candidate;
        let model_limit = u64::from(entry.mac_profile.context_tokens);
        let configured = managed.context_tokens.map_or(model_limit, u64::from);
        let facts = host.fingerprint_facts();
        let gpus = gpus.for_receipt(host);
        let LlamaSet {
            backend_revision,
            static_ceiling,
        } = LlamaSet::for_worker(entry, tier, build, &gpus, plan::LinuxLayout::default())?;
        // Use the same reserved memory, installed tensor sizes and split
        // as the launcher. Live memory admission still runs before loading.
        let mut estimated = static_ceiling;
        let mut insufficient_budget = false;
        // With a pin, a smaller fallback cannot stand in for the window the
        // loader will actually request. A matching measurement still wins.
        let required = managed
            .context_tokens
            .map_or(plan::MINIMUM_CONTEXT, u64::from)
            .min(model_limit);
        if let Some(set) = gpus.known() {
            if set.used.len() > 1 {
                insufficient_budget =
                    !allow_partial_offload && estimated.is_none_or(|limit| limit < required);
            } else if let Some(devices) = set.split_devices()
                && let [device] = devices.as_slice()
                && let Some(overhead) = plan::OverheadEstimate::find(
                    candidate.gguf_architecture,
                    candidate.backend_source_revision,
                )
            {
                let model = plan::VramModel {
                    weights_bytes: tier.files.weights_bytes.gpu_resident_without_mtp(),
                    projector_bytes: tier.files.projector_bytes.gpu_resident,
                    overhead,
                };
                let available = device.usable_bytes();
                estimated = model.ceiling_with_margin(available, model_limit);
                insufficient_budget = !allow_partial_offload && model.predict(required) > available;
            }
        }
        let fallback = if managed.context_tokens.is_some() {
            configured
        } else {
            plan::automatic_window(estimated, model_limit)
        };
        let target = Self {
            profile: CapacityProfile {
                host: fingerprint(&facts),
                backend: candidate.backend.into(),
                backend_revision,
                model: entry.id.into(),
                weights: format!(
                    "{}@{}:{}",
                    candidate.model_artifact.repository, candidate.model_artifact.revision, tier.id,
                ),
                instances: 1,
                ple_ssd_offload: false,
            },
            configured,
            model_limit: Some(model_limit),
            automatic: managed.context_tokens.is_none(),
            fallback,
            // Profile instances count model copies, independent of the chat slots.
            instances: InstancePolicy::Automatic { max: 1 },
            allow_partial_offload,
            gpus,
        };
        Some(GpuPreview {
            target,
            insufficient_budget,
            tier,
            estimated,
        })
    }

    /// Use the smaller cache for a fitted Q3 trial on one GPU only.
    /// A lower admission threshold requires new, separately keyed evidence.
    pub(crate) fn full_context_cache(&self) -> elastic::KvCache {
        use elastic::KvCache;
        let Some(gpus) = self.gpus.known() else {
            return KvCache::F16;
        };
        let Some(entry) = quip_models::catalog::catalog_entry(&self.profile.model) else {
            return KvCache::F16;
        };
        let candidate = entry.linux_candidate;
        let artifact = candidate.model_artifact;
        if self.profile.backend != "llama.cpp"
            || !self
                .profile
                .backend_revision
                .starts_with(LinuxBuild::B13085.revision())
            || candidate.backend_source_revision != "aa16847d7c49c1094d076dc8e1cdd2413b485a98"
            || candidate.gguf_architecture != "qwen4exp"
            || self.profile.weights
                != format!("{}@{}:Q3_K_M", artifact.repository, artifact.revision)
            || gpus.used.len() != 1
            || self
                .llama_set(gpus)
                .is_none_or(|set| set.backend_revision != self.profile.backend_revision)
        {
            return KvCache::F16;
        }
        KvCache::Q8
    }

    /// The trial always uses one slot. Fitted Linux loads include their
    /// placement options and even a legacy single GPU in the identity.
    pub(crate) fn full_context_profile(&self) -> CapacityProfile {
        let mut profile = self.profile.clone();
        profile.instances = 1;
        profile.ple_ssd_offload = profile.supports_ple_offload();
        if profile.backend != "omlx" {
            let (base, previous) = host::inventory::split_gpu_token(&profile.backend_revision);
            let devices = self
                .gpus
                .known()
                .filter(|set| !set.used.is_empty())
                .map(|set| host::inventory::set_token(&set.used));
            use crate::engine::llama::{
                CPU_PROJECTOR_KEYS, FULL_FIT, Q8_FULL_KEYS, cpu_projector_trial,
            };
            let cache = self.full_context_cache();
            let fit = match cache {
                elastic::KvCache::F16 => digest(&[FULL_FIT]),
                elastic::KvCache::Q8 if cpu_projector_trial(&profile.model, cache) => {
                    digest(&[FULL_FIT, Q8_FULL_KEYS, "q8-rotation-v1", CPU_PROJECTOR_KEYS])
                }
                elastic::KvCache::Q8 => digest(&[FULL_FIT, Q8_FULL_KEYS, "q8-rotation-v1"]),
            };
            let mut revision = format!("{base} fit:{}", short_digest(&fit));
            if let Some(token) = devices.as_deref().or(previous) {
                revision.push(' ');
                revision.push_str(token);
            }
            profile.backend_revision = revision;
        }
        profile
    }

    /// A separate 1M validation applies only to the exact backend, weights
    /// and host that passed it. The ordinary instance count and memory
    /// mode can differ. No ordinary receipt is changed by this lookup.
    pub(crate) fn full_window(&self, state: &Path) -> Option<ContextCapacity> {
        use quip_types::FULL_CONTEXT_TOKENS;

        if self.model_limit? < FULL_CONTEXT_TOKENS || self.gpus == GpuFacts::Unknown {
            return None;
        }
        let profile = self.full_context_profile();
        let report = records::read_full_context_profile(state, &profile).ok()??;
        if report.profile != profile
            || !report.facts_match_profile()
            || report.probe_version != probe::search::PROBE_VERSION
            || report.decision.ple_ssd_offload != profile.ple_ssd_offload
            || !report.full_context_passed()
        {
            return None;
        }
        let measured = CapacityReceipt::new(
            profile,
            FULL_CONTEXT_TOKENS,
            report.measured_at_ms,
            "full-window validation",
        );
        Some(ContextCapacity::resolve(
            FULL_CONTEXT_TOKENS,
            self.model_limit,
            ReceiptLookup::Matched(measured),
        ))
    }

    /// What this build writes for a launch of this managed llama.cpp
    /// target's model and weights on `gpus`: the backend revision, set
    /// token included, and the static ceiling of their split. `None` for
    /// another backend, for weights of a tier whose files this build does
    /// not pin, or for a set whose split cannot be planned.
    pub(crate) fn llama_set(&self, gpus: &GpuSetFacts) -> Option<LlamaSet> {
        self.llama_worker(gpus, plan::LinuxLayout::default())
    }

    /// Reconstruct the preset with the worker that the probe actually ran.
    fn llama_worker(&self, gpus: &GpuSetFacts, worker: plan::LinuxLayout) -> Option<LlamaSet> {
        let entry = quip_models::catalog::catalog_entry(&self.profile.model)?;
        if entry.linux_candidate.backend != self.profile.backend {
            return None;
        }
        // Reconstruct only a profile that exactly names one of the
        // current pins. A different revision can have a different layout.
        let pin = entry.linux_candidate.model_artifact;
        let matched = quip_models::catalog::linux_ladder(entry)
            .iter()
            .find(|tier| {
                tier.downloadable()
                    && self.profile.weights
                        == format!("{}@{}:{}", pin.repository, pin.revision, tier.id)
            })?;
        let tier = GgufTier {
            id: matched.id,
            files: matched.linux_files()?,
        };
        let build = match self.profile.backend_revision.split_once(' ')?.0 {
            quip_models::catalog::LLAMA_CPP_CANDIDATE_REVISION => LinuxBuild::B13085,
            quip_models::catalog::LLAMA_CPP_B13805_REVISION => LinuxBuild::B13805,
            _ => return None,
        };
        LlamaSet::for_worker(entry, tier, build, &GpuFacts::Known(gpus.clone()), worker)
    }

    /// Read and classify this profile's receipt under its instance policy.
    /// While the GPUs a managed llama.cpp launch uses are unknown, no
    /// receipt is found: the profile then names no GPU set, so the receipt
    /// it would find is the legacy GPU's, which may not be the GPU the
    /// launch uses.
    pub fn lookup(&self, state_dir: &Path) -> ReceiptLookup {
        if self.gpus == GpuFacts::Unknown {
            return ReceiptLookup::Missing;
        }
        lookup_receipt(state_dir, &self.profile, self.instances)
    }

    pub fn resolve(&self, state_dir: &Path) -> ContextCapacity {
        self.resolve_lookup(self.lookup(state_dir))
    }

    /// The effective limits for an already classified receipt.
    pub fn resolve_lookup(&self, lookup: ReceiptLookup) -> ContextCapacity {
        self.resolve_with_floor(lookup, None)
    }

    /// The effective limits for an already classified receipt, with the
    /// provisional `floor` a measurement on fewer of the launch's GPUs
    /// gives an automatic context that has no matching receipt.
    pub fn resolve_with_floor(
        &self,
        lookup: ReceiptLookup,
        floor: Option<SubsetFloor>,
    ) -> ContextCapacity {
        let (_, token) = host::inventory::split_gpu_token(&self.profile.backend_revision);
        let mut capacity = ContextCapacity::build(
            Limits {
                configured: self.configured,
                model_limit: self.model_limit,
                automatic: self.automatic,
                fallback: self.fallback,
                instances: self.instances,
                measurement_bounds_pin: !self.allow_partial_offload,
                gpus: host::inventory::token_gpu_count(token).unwrap_or(1),
                floor,
            },
            lookup,
        );
        if self.profile.backend == "omlx"
            && capacity.measured.is_none()
            && let InstancePolicy::Automatic { max } = self.instances
        {
            capacity.instances = self.profile.instances.clamp(1, max.max(1));
        }
        capacity
    }

    /// The receipt lookup and the limits a launch of this target resolves
    /// from the receipts under `state_dir` on a host with `host_facts`:
    /// for a missing or stale receipt, an earlier measurement of
    /// [`validations`] restores or carries over a receipt, or sets a
    /// provisional floor. Nothing is written; the daemon writes the
    /// restored receipt when it launches.
    pub fn resolve_earlier(
        &self,
        state_dir: &Path,
        host_facts: &[HostFact],
    ) -> (ReceiptLookup, ContextCapacity) {
        let earlier = validations::resolve(state_dir, self, host_facts, self.lookup(state_dir));
        let capacity = self.resolve_with_floor(earlier.lookup.clone(), earlier.floor);
        (earlier.lookup, capacity)
    }
}

/// The catalog model of `managed` and the quantization tier of its
/// verified weights under `config_dir`, or the tier setup installs without
/// them.
fn installed_tier(
    settings: &Settings,
    config_dir: &Path,
    managed: &ManagedLlamaSettings,
) -> Option<(&'static quip_models::catalog::CatalogEntry, GgufTier)> {
    let entry = quip_models::catalog::catalog_entry(&managed.model)?;
    let tier = settings
        .model_storage
        .destination(config_dir, &managed.model)
        .ok()
        .and_then(|weights| {
            crate::engine::llama_weights::verified_weights(config_dir, &managed.model, &weights)
                .ok()
        })
        .map_or_else(|| GgufTier::setup(entry), |verified| verified.tier);
    Some((entry, tier))
}

/// What each GPU of `set`'s used GPUs, in CUDA order, holds of the model
/// managed llama.cpp runs with these settings and the weights installed
/// under `config_dir` (or the tier setup installs): the whole model on one
/// GPU, and on several each GPU's layers for a single-slot launch.
/// A shared worker may use a different split.
/// `None` for other backends, when a GPU's total memory is unknown or the
/// weights pin no layer layout, which a split is planned from, and on
/// several GPUs with `allow_partial_offload`, whose preset carries no split:
/// llama.cpp's fit divides the layers among them at load.
pub fn installed_holdings(
    settings: &Settings,
    config_dir: &Path,
    set: &GpuSetFacts,
) -> Option<Vec<plan::GpuHolding>> {
    let ExecutionSettings::ManagedLlamaCpp(managed) = &settings.execution else {
        return None;
    };
    match set.used.len() {
        0 => None,
        1 => Some(vec![plan::GpuHolding {
            projector: quip_models::catalog::catalog_entry(&managed.model)?
                .mac_profile
                .capabilities
                .supports_images,
            ..plan::GpuHolding::whole()
        }]),
        _ if settings.capacity.allow_partial_offload => None,
        _ => {
            let (entry, tier) = installed_tier(settings, config_dir, managed)?;
            crate::engine::llama::GpuLayout::for_tier(entry, tier.files, &set.split_devices()?)
                .ok()
                .map(|layout| layout.holdings())
        }
    }
}

/// What this build writes for a launch of a managed llama.cpp model on a
/// set of GPUs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LlamaSet {
    /// The receipt profile's backend revision, with the set token when the
    /// set needs one.
    pub(crate) backend_revision: String,
    /// The largest context the split across several GPUs fits on their
    /// total memory; `None` for one GPU.
    pub(crate) static_ceiling: Option<u64>,
}

impl LlamaSet {
    /// The revision of a launch of `entry` with the weights of `tier` on
    /// `gpus`, whose preset carries the split across several of them.
    #[cfg(test)]
    fn plan(
        entry: &quip_models::catalog::CatalogEntry,
        tier: GgufTier,
        gpus: &GpuFacts,
    ) -> Option<Self> {
        Self::for_worker(
            entry,
            tier,
            LinuxBuild::for_model(entry),
            gpus,
            plan::LinuxLayout::default(),
        )
    }

    fn for_worker(
        entry: &quip_models::catalog::CatalogEntry,
        tier: GgufTier,
        build: LinuxBuild,
        gpus: &GpuFacts,
        worker: plan::LinuxLayout,
    ) -> Option<Self> {
        if !build.supports(entry) {
            return None;
        }
        let layout = match gpus.known().filter(|set| set.used.len() > 1) {
            Some(set) => {
                crate::engine::llama::GpuLayout::for_worker(entry, tier.files, set, worker)?
            }
            None => crate::engine::llama::GpuLayout::one(),
        };
        Some(Self::for_build(entry, tier, build, gpus, &layout, worker))
    }

    /// Both the worker and the GPU mapping must belong to this load.
    /// Ordinary launch still uses the single-sequence mapping above.
    #[cfg(test)]
    fn for_layout(
        entry: &quip_models::catalog::CatalogEntry,
        tier: GgufTier,
        gpus: &GpuFacts,
        layout: &crate::engine::llama::GpuLayout,
        worker: plan::LinuxLayout,
    ) -> Self {
        Self::for_build(
            entry,
            tier,
            LinuxBuild::for_model(entry),
            gpus,
            layout,
            worker,
        )
    }

    fn for_build(
        entry: &quip_models::catalog::CatalogEntry,
        tier: GgufTier,
        build: LinuxBuild,
        gpus: &GpuFacts,
        layout: &crate::engine::llama::GpuLayout,
        worker: plan::LinuxLayout,
    ) -> Self {
        let mut backend_revision = format!(
            "{} bin:{} cuda:{} preset:{}",
            build.revision(),
            short_digest(&build.binary_identity()),
            short_digest(&build.runtime_identity()),
            short_digest(&crate::engine::llama::capacity_preset_digest(
                entry.id, tier.files, layout, worker,
            )),
        );
        if worker != plan::LinuxLayout::default() {
            backend_revision.push_str(" plan:");
            backend_revision.push_str(short_digest(&worker.load_digest()));
        }
        if let Some(key) = gpus.known().and_then(|set| set.budget_digest()) {
            backend_revision.push_str(" budget:");
            backend_revision.push_str(&key);
        }
        if let Some(token) = gpus.token() {
            backend_revision.push(' ');
            backend_revision.push_str(&token);
        }
        Self {
            backend_revision,
            static_ceiling: layout.static_ceiling(),
        }
    }
}

/// Read only a single well-formed plan word. Malformed or duplicate
/// words remain part of the literal backend revision.
fn plan_token(revision: &str) -> Option<&str> {
    let mut words = revision.split(' ').filter(|word| word.starts_with("plan:"));
    let word = words.next()?;
    let id = word.strip_prefix("plan:")?;
    (words.next().is_none() && id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .then_some(word)
}

/// A profile field that differs between a receipt and the current target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileField {
    Host,
    Backend,
    /// The backend revision without the GPU set's word, and without the
    /// preset when the set changed too.
    BackendRevision,
    /// The sequence count, KV layout and cache type of the worker.
    Plan,
    /// The GPUs a managed llama.cpp launch uses: the ` gpus:` word of the
    /// backend revision, whose absence means the receipt host's legacy GPU.
    Gpus,
    Model,
    /// The weights repository or revision.
    Weights,
    /// Only the quantization tier of otherwise identical weights.
    WeightsTier,
    Instances,
    PleSsdOffload,
}

impl ProfileField {
    const ALL: [Self; 10] = [
        Self::Host,
        Self::Backend,
        Self::BackendRevision,
        Self::Plan,
        Self::Gpus,
        Self::Model,
        Self::Weights,
        Self::WeightsTier,
        Self::Instances,
        Self::PleSsdOffload,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Backend => "backend",
            Self::BackendRevision => "backend revision",
            Self::Plan => "worker plan",
            Self::Gpus => "GPUs used",
            Self::Model => "model",
            Self::Weights => "weights",
            Self::WeightsTier => "weights tier",
            Self::Instances => "instances",
            Self::PleSsdOffload => "PLE SSD offload",
        }
    }

    fn bit(self) -> u16 {
        1 << Self::ALL
            .iter()
            .position(|field| *field == self)
            .unwrap_or(0)
    }
}

/// The set of profile fields that make a receipt stale.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProfileChanges(u16);

impl ProfileChanges {
    /// Compare a receipt's profile with the current one. `instances` decides
    /// which measured instance counts still match.
    pub fn between(
        stored: &CapacityProfile,
        current: &CapacityProfile,
        instances: InstancePolicy,
    ) -> Self {
        let mut changes = Self::default();
        let mut mark = |changed: bool, field: ProfileField| {
            if changed {
                changes.0 |= field.bit();
            }
        };
        mark(stored.host != current.host, ProfileField::Host);
        mark(stored.backend != current.backend, ProfileField::Backend);
        // A change of GPU set or worker layout also changes the
        // preset. Report that difference once, under its own field.
        let (stored_revision, stored_gpus) =
            host::inventory::split_gpu_token(&stored.backend_revision);
        let (current_revision, current_gpus) =
            host::inventory::split_gpu_token(&current.backend_revision);
        let gpus_changed = stored_gpus != current_gpus;
        let plan_changed = plan_token(&stored_revision) != plan_token(&current_revision);
        let compared = |revision: String| {
            if gpus_changed || plan_changed {
                let plan = plan_token(&revision);
                revision
                    .split(' ')
                    .filter(|word| !word.starts_with("preset:") && Some(*word) != plan)
                    .collect::<Vec<_>>()
                    .join(" ")
            } else {
                revision
            }
        };
        mark(
            compared(stored_revision) != compared(current_revision),
            ProfileField::BackendRevision,
        );
        mark(plan_changed, ProfileField::Plan);
        mark(gpus_changed, ProfileField::Gpus);
        mark(stored.model != current.model, ProfileField::Model);
        if stored.weights != current.weights {
            let tier_only = matches!(
                (stored.weights.rsplit_once(':'), current.weights.rsplit_once(':')),
                (Some((before, _)), Some((after, _))) if before == after
            );
            mark(
                true,
                if tier_only {
                    ProfileField::WeightsTier
                } else {
                    ProfileField::Weights
                },
            );
        }
        mark(
            !instances.accepts(stored.instances),
            ProfileField::Instances,
        );
        mark(
            stored.ple_ssd_offload != current.ple_ssd_offload,
            ProfileField::PleSsdOffload,
        );
        changes
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn contains(self, field: ProfileField) -> bool {
        self.0 & field.bit() != 0
    }

    pub fn fields(self) -> impl Iterator<Item = ProfileField> {
        ProfileField::ALL
            .into_iter()
            .filter(move |field| self.contains(*field))
    }
}

/// `host`, `host and instances`, or `host, backend revision and weights tier`.
impl fmt::Display for ProfileChanges {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let labels: Vec<&str> = self.fields().map(ProfileField::label).collect();
        formatter.write_str(&join_labels(&labels))
    }
}

pub(crate) fn join_labels(labels: &[&str]) -> String {
    match labels {
        [] => String::new(),
        [only] => (*only).to_owned(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReceiptLookup {
    Missing,
    Matched(CapacityReceipt),
    /// A receipt for another host, backend, model or profile, with the
    /// fields that differ.
    Stale {
        receipt: CapacityReceipt,
        changed: ProfileChanges,
    },
    /// A matching receipt below [`MINIMUM_RECEIPT_TOKENS`].
    BelowMinimum(CapacityReceipt),
    Invalid(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MeasuredCapacity {
    pub tokens: u64,
    pub at_ms: TimestampMs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IgnoredReceipt {
    /// The receipt's profile differs in these fields.
    Stale(ProfileChanges),
    /// The measured tokens fell below [`MINIMUM_RECEIPT_TOKENS`].
    BelowMinimum(u64),
    Invalid,
}

/// A provisional ceiling for an automatic context that a measurement on
/// some of the GPUs a launch uses gives it until a probe measures them all
/// (`/model` reads `measured on 2026-12-09 on 1 GPU; provisional across 2
/// GPUs until a probe measures them`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubsetFloor {
    /// The measured context, at most the static ceiling of the split
    /// across every GPU the launch uses.
    pub tokens: u64,
    pub measured_at_ms: TimestampMs,
    /// How many GPUs the measurement used.
    pub gpus: u32,
}

#[derive(Clone, Copy)]
struct Limits {
    configured: u64,
    model_limit: Option<u64>,
    automatic: bool,
    fallback: u64,
    instances: InstancePolicy,
    /// A measurement lowers a context pin above it. Only partial offload
    /// lets a pin run past the full-offload measurement.
    measurement_bounds_pin: bool,
    /// How many GPUs the profile's launch uses.
    gpus: u32,
    floor: Option<SubsetFloor>,
}

/// The effective ceiling and the limits that produced it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextCapacity {
    /// The context pin or backend launch limit requested by configuration.
    pub configured: u64,
    pub model_limit: Option<u64>,
    pub measured: Option<MeasuredCapacity>,
    pub ignored: Option<IgnoredReceipt>,
    pub limit: u64,
    /// The context follows measurements instead of a pin.
    pub automatic: bool,
    /// The automatic ceiling without a matching measurement.
    pub fallback: u64,
    /// The instance count the limit applies to: the pin, a matching
    /// receipt's count under an automatic policy, or one.
    pub instances: u32,
    pub instance_policy: InstancePolicy,
    /// A measurement lowers a context pin above it, unless partial offload
    /// lets the pin run past the full-offload measurement.
    pub measurement_bounds_pin: bool,
    /// How many GPUs the profile's launch uses, from the set token of its
    /// backend revision: 1 without one.
    pub gpus: u32,
    /// The provisional ceiling a measurement on fewer of the launch's GPUs
    /// set, when no receipt matches and the context is automatic.
    pub floor: Option<SubsetFloor>,
    /// Labels of the GPUs the launch uses, in CUDA order, such as
    /// `GPU 0 (GPU-e97ced9a…)`; filled only on a host whose driver lists
    /// more than one GPU, so a one-GPU host's status is unchanged.
    pub gpu_labels: Vec<String>,
}

impl ContextCapacity {
    /// A measured recommendation selects Auto. An explicit chat can
    /// use more of a shared cache that fits the launch and live checks.
    /// A configured backend ceiling still bounds each chat, even when
    /// the measurement that sets Auto falls below that pin.
    pub(crate) fn can_grow_shared(&self) -> bool {
        self.limit < self.configured
            && (self.automatic
                || self
                    .measured
                    .is_some_and(|value| value.tokens == self.limit))
    }

    pub fn configured(tokens: u64) -> Self {
        Self::resolve(tokens, None, ReceiptLookup::Missing)
    }

    /// The limits of a pinned profile, as for an external endpoint.
    pub fn resolve(configured: u64, model_limit: Option<u64>, lookup: ReceiptLookup) -> Self {
        let instances = match &lookup {
            ReceiptLookup::Matched(receipt) => receipt.profile.instances,
            _ => 1,
        };
        Self::build(
            Limits {
                configured,
                model_limit,
                automatic: false,
                fallback: configured,
                instances: InstancePolicy::Pinned(instances),
                measurement_bounds_pin: true,
                gpus: 1,
                floor: None,
            },
            lookup,
        )
    }

    fn build(limits: Limits, lookup: ReceiptLookup) -> Self {
        let (measured, ignored, measured_instances) = match lookup {
            ReceiptLookup::Missing => (None, None, None),
            ReceiptLookup::Matched(receipt) => (
                Some(MeasuredCapacity {
                    tokens: receipt.context_tokens,
                    at_ms: receipt.measured_at_ms,
                }),
                None,
                Some(receipt.profile.instances),
            ),
            ReceiptLookup::Stale { changed, .. } => {
                (None, Some(IgnoredReceipt::Stale(changed)), None)
            }
            ReceiptLookup::BelowMinimum(receipt) => (
                None,
                Some(IgnoredReceipt::BelowMinimum(receipt.context_tokens)),
                None,
            ),
            ReceiptLookup::Invalid(_) => (None, Some(IgnoredReceipt::Invalid), None),
        };
        // A floor stands in for the fallback only above it, for an
        // automatic context that no receipt measures.
        let floor = limits.floor.filter(|floor| {
            limits.automatic && measured.is_none() && floor.tokens > limits.fallback
        });
        let base = if measured.is_none() {
            floor
                .map_or(limits.fallback, |floor| floor.tokens)
                .min(limits.configured)
        } else {
            limits.configured
        };
        let bound = measured
            .filter(|_| limits.automatic || limits.measurement_bounds_pin)
            .map(|measured| measured.tokens);
        let limit = [Some(base), limits.model_limit, bound]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(base);
        let instances = match limits.instances {
            InstancePolicy::Pinned(count) => count,
            InstancePolicy::Automatic { .. } => measured_instances.unwrap_or(1),
        };
        Self {
            configured: limits.configured,
            model_limit: limits.model_limit,
            measured,
            ignored,
            limit,
            automatic: limits.automatic,
            fallback: limits.fallback,
            instances,
            instance_policy: limits.instances,
            measurement_bounds_pin: limits.measurement_bounds_pin,
            gpus: limits.gpus,
            floor,
            gpu_labels: Vec::new(),
        }
    }

    /// Disregard the measurement when the request policy cannot use it.
    pub(crate) fn without_measurement(self) -> Self {
        Self {
            measured: None,
            ignored: Some(IgnoredReceipt::Invalid),
            gpu_labels: self.gpu_labels,
            ..Self::build(
                Limits {
                    configured: self.configured,
                    model_limit: self.model_limit,
                    automatic: self.automatic,
                    fallback: self.fallback,
                    instances: self.instance_policy,
                    measurement_bounds_pin: self.measurement_bounds_pin,
                    gpus: self.gpus,
                    floor: None,
                },
                ReceiptLookup::Missing,
            )
        }
    }

    /// The ceiling is an automatic context's conservative fallback, below
    /// the configured limit, because no measurement matches this host. A
    /// chat longer than it compacts at its next turn until a probe measures
    /// the host.
    pub fn conservative(&self) -> bool {
        self.measured.is_none()
            && self.automatic
            && self.limit == self.fallback
            && self.fallback < self.configured
    }

    /// Why the effective ceiling has its value, including the configured
    /// request when the two differ.
    pub fn reason(&self) -> String {
        if self.limit < self.configured {
            format!("{}; configured {}", self.cause(), grouped(self.configured))
        } else {
            self.cause()
        }
    }

    /// Why the effective ceiling has its value.
    pub fn cause(&self) -> String {
        let model_clamp = self.model_limit == Some(self.limit) && self.limit < self.configured;
        if let Some(measured) = self.measured {
            // A measurement across several GPUs says so.
            let date = match self.gpus {
                0 | 1 => utc_date(measured.at_ms),
                gpus => format!("{} across {gpus} GPUs", utc_date(measured.at_ms)),
            };
            if measured.tokens == self.limit {
                return format!("measured on {date}");
            }
            if measured.tokens < self.limit {
                return format!(
                    "context pin with partial offload; measured {} on {date} with the model \
                     entirely on the {}",
                    grouped(measured.tokens),
                    if self.gpus > 1 { "GPUs" } else { "GPU" }
                );
            }
            let clamp = if model_clamp {
                "clamped by the model limit"
            } else {
                "clamped by the backend launch limit"
            };
            return format!("{clamp}; measured {} on {date}", grouped(measured.tokens));
        }
        if let Some(floor) = self.floor.filter(|floor| floor.tokens == self.limit) {
            return format!(
                "measured on {} on {}; provisional across {} GPUs until a probe measures them",
                utc_date(floor.measured_at_ms),
                gpu_count(floor.gpus),
                self.gpus
            );
        }
        let base = if model_clamp {
            "clamped by the model limit"
        } else if self.conservative() {
            "conservative automatic limit"
        } else if !self.automatic && self.limit == self.fallback && self.limit < self.configured {
            "limited by estimated memory"
        } else {
            "configured backend limit"
        };
        let note = match self.ignored {
            None => "not measured on this host".into(),
            Some(IgnoredReceipt::Stale(changed)) if !changed.is_empty() => {
                format!("the saved measurement is for another host or profile ({changed} changed)")
            }
            Some(IgnoredReceipt::Stale(_)) => {
                "the saved measurement is for another host or profile".into()
            }
            Some(IgnoredReceipt::BelowMinimum(tokens)) => format!(
                "the saved measurement of {} tokens is below the {}-token minimum",
                grouped(tokens),
                grouped(MINIMUM_RECEIPT_TOKENS)
            ),
            Some(IgnoredReceipt::Invalid) => "the saved measurement is unusable".into(),
        };
        format!("{base}; {note}")
    }

    /// What raising the effective ceiling would take, by the limit that set
    /// it. A managed engine applies a new measurement at its next launch and
    /// a settings change through the settings transaction, so neither needs
    /// a separate restart.
    pub fn raise_hint(&self) -> &'static str {
        let measured = self
            .measured
            .is_some_and(|measured| measured.tokens == self.limit);
        if self.model_limit == Some(self.limit) {
            "This is the largest context the model supports."
        } else if (measured || (!self.automatic && self.limit == self.fallback))
            && self.limit < self.configured
        {
            "Raising it requires a new capacity measurement."
        } else if measured {
            "Raising it requires a larger context_tokens in the backend settings and a new \
             capacity measurement."
        } else if self.conservative() || self.floor.is_some() {
            "Raising it requires a capacity measurement or a context_tokens pin in the backend \
             settings."
        } else {
            "Raising it requires a larger context_tokens in the backend settings."
        }
    }
}

/// `<state>/capacity/<backend>-<model>.json`, with unsafe name characters replaced.
pub fn receipt_path(state_dir: &Path, profile: &CapacityProfile) -> PathBuf {
    state_dir
        .join(RECEIPT_DIRECTORY)
        .join(receipt_name(profile))
}

fn receipt_name(profile: &CapacityProfile) -> String {
    format!(
        "{}.json",
        profile_file_stem(&profile.backend, &profile.model)
    )
}

/// `<backend>-<model>` with characters outside `[A-Za-z0-9_.-]` replaced,
/// at most 96 characters each, and no leading dot.
pub(crate) fn profile_file_stem(backend: &str, model: &str) -> String {
    let safe = |text: &str| {
        text.chars()
            .take(96)
            .enumerate()
            .map(|(index, ch)| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-') || (ch == '.' && index > 0)
                {
                    ch
                } else {
                    '_'
                }
            })
            .collect::<String>()
    };
    format!("{}-{}", safe(backend), safe(model))
}

/// Read the receipt for this profile and require every field to match.
/// Missing, unreadable and mismatched receipts never fail startup; the
/// configured limit applies instead.
pub fn read_receipt(state_dir: &Path, profile: &CapacityProfile) -> ReceiptLookup {
    lookup_receipt(
        state_dir,
        profile,
        InstancePolicy::Pinned(profile.instances),
    )
}

fn lookup_receipt(
    state_dir: &Path,
    profile: &CapacityProfile,
    instances: InstancePolicy,
) -> ReceiptLookup {
    let directory = match Directory::open(&state_dir.join(RECEIPT_DIRECTORY)) {
        Ok(Some(directory)) => directory,
        Ok(None) => return ReceiptLookup::Missing,
        Err(error) => return ReceiptLookup::Invalid(error.to_string()),
    };
    let bytes = match directory.read(&receipt_name(profile), MAX_CAPACITY_RECEIPT_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return ReceiptLookup::Missing,
        Err(error) => return ReceiptLookup::Invalid(error.to_string()),
    };
    let receipt: CapacityReceipt = match serde_json::from_slice(&bytes) {
        Ok(receipt) => receipt,
        Err(error) => return ReceiptLookup::Invalid(error.to_string()),
    };
    if let Err(error) = receipt.validate() {
        return ReceiptLookup::Invalid(error.into());
    }
    classify(receipt, profile, instances)
}

fn classify(
    receipt: CapacityReceipt,
    profile: &CapacityProfile,
    instances: InstancePolicy,
) -> ReceiptLookup {
    let changed = ProfileChanges::between(&receipt.profile, profile, instances);
    if !changed.is_empty() {
        ReceiptLookup::Stale { receipt, changed }
    } else if receipt.context_tokens < MINIMUM_RECEIPT_TOKENS {
        ReceiptLookup::BelowMinimum(receipt)
    } else {
        ReceiptLookup::Matched(receipt)
    }
}

/// Serialize receipt changes with model removal. A guard covers one
/// inventory. Drop it before waiting for production to launch or stop.
pub(crate) struct ReceiptGuard {
    directory: Directory,
    _lock: Lock,
}

impl ReceiptGuard {
    /// Keep the intent in the very directory that owns the receipt lock.
    #[cfg(test)]
    pub(crate) fn plan_directory(&self) -> &Directory {
        &self.directory
    }

    pub(crate) fn acquire(state_dir: &Path) -> io::Result<Self> {
        let directory =
            Directory::create(&state_dir.join(RECEIPT_DIRECTORY)).map_err(settings_io)?;
        let lock = directory.try_lock("receipts.lock").map_err(settings_io)?;
        let guard = Self {
            directory,
            _lock: lock,
        };
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        guard.recover_inventory()?;
        Ok(guard)
    }

    pub(crate) fn write_receipt(&self, receipt: &CapacityReceipt) -> io::Result<PathBuf> {
        if receipt.context_tokens < MINIMUM_RECEIPT_TOKENS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "capacity receipt is below the minimum usable context",
            ));
        }
        self.store(receipt)
    }

    fn store(&self, receipt: &CapacityReceipt) -> io::Result<PathBuf> {
        receipt
            .validate()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let bytes = serde_json::to_vec_pretty(receipt)?;
        if bytes.len() > MAX_CAPACITY_RECEIPT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "capacity receipt exceeds its size limit",
            ));
        }
        let name = receipt_name(&receipt.profile);
        self.directory
            .write(&name, &bytes, || Ok(()))
            .map_err(settings_io)?;
        Ok(self.directory.path().join(name))
    }

    fn restore(
        &self,
        profile: &CapacityProfile,
        previous: Option<&CapacityReceipt>,
    ) -> io::Result<()> {
        let name = receipt_name(profile);
        if let Some(receipt) = previous {
            if receipt_name(&receipt.profile) != name {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the previous capacity receipt names another backend or model",
                ));
            }
            return self.store(receipt).map(|_| ());
        }
        match self.directory.remove(&name, || Ok(())) {
            Ok(()) => Ok(()),
            Err(crate::settings::SettingsError::Io(error))
                if error.kind() == io::ErrorKind::NotFound =>
            {
                Ok(())
            }
            Err(error) => Err(settings_io(error)),
        }
    }
}

/// Atomically replace the receipt for its profile in the private state
/// directory. A managed engine applies it at its next launch, and an
/// external endpoint at the next daemon start.
pub fn write_receipt(state_dir: &Path, receipt: &CapacityReceipt) -> io::Result<PathBuf> {
    ReceiptGuard::acquire(state_dir)?.write_receipt(receipt)?;
    Ok(receipt_path(state_dir, &receipt.profile))
}

/// Put back the receipt `previous` for `profile`'s backend and model, or
/// remove the receipt when there was none. A previous receipt below the
/// minimum is restored as it was, since the reader ignores it anyway.
pub fn restore_receipt(
    state_dir: &Path,
    profile: &CapacityProfile,
    previous: Option<&CapacityReceipt>,
) -> io::Result<()> {
    ReceiptGuard::acquire(state_dir)?.restore(profile, previous)
}

/// A probe can undo only its own candidate. Return true if the previous
/// value is back in place, including a retry after an interrupted recovery.
fn rollback_probe_receipt(
    state_dir: &Path,
    candidate: &CapacityReceipt,
    previous: Option<&CapacityReceipt>,
) -> io::Result<bool> {
    let guard = ReceiptGuard::acquire(state_dir)?;
    let name = receipt_name(&candidate.profile);
    let Some(bytes) = guard
        .directory
        .read(&name, MAX_CAPACITY_RECEIPT_BYTES)
        .map_err(settings_io)?
    else {
        return Ok(previous.is_none());
    };
    let Ok(current) = serde_json::from_slice::<CapacityReceipt>(&bytes) else {
        return Ok(false);
    };
    if previous == Some(&current) {
        return Ok(true);
    }
    if current != *candidate {
        return Ok(false);
    }
    guard.restore(&candidate.profile, previous)?;
    Ok(true)
}

/// The receipt a probe replaces: the file for `profile`'s backend and
/// model, whatever profile it was measured for, or `None` when there is
/// none or it cannot be read.
pub fn current_receipt(state_dir: &Path, profile: &CapacityProfile) -> Option<CapacityReceipt> {
    match read_receipt(state_dir, profile) {
        ReceiptLookup::Matched(receipt)
        | ReceiptLookup::BelowMinimum(receipt)
        | ReceiptLookup::Stale { receipt, .. } => Some(receipt),
        ReceiptLookup::Missing | ReceiptLookup::Invalid(_) => None,
    }
}

fn settings_io(error: crate::settings::SettingsError) -> io::Error {
    match error {
        crate::settings::SettingsError::Io(error) => error,
        error => io::Error::other(error.to_string()),
    }
}

/// Short text without control characters, as identities require.
pub(crate) fn bounded_text(text: &str) -> bool {
    text.len() <= MAX_FIELD_BYTES && !text.chars().any(char::is_control)
}

/// SHA-256 over NUL-terminated parts, as `sha256:<hex>`.
pub(crate) fn digest(parts: &[&str]) -> String {
    let mut digest = Sha256::new();
    for part in parts {
        digest.update(part.as_bytes());
        digest.update(b"\0");
    }
    format!("sha256:{}", hex(&digest.finalize()))
}

/// The first 8 hexadecimal digits of a `sha256:` digest, for identities.
fn short_digest(digest: &str) -> &str {
    let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
    &hex[..hex.len().min(8)]
}

fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// `1 GPU` or `2 GPUs`.
fn gpu_count(gpus: u32) -> String {
    if gpus == 1 {
        "1 GPU".into()
    } else {
        format!("{gpus} GPUs")
    }
}

/// Group digits by thousands for reports, e.g. `1,048,576`.
pub fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut text = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

/// KiB of system memory as GiB: whole GiB as `16 GiB`, otherwise one
/// decimal rounded up, so a need never reads as less than it is.
pub fn ram_gib(kib: u64) -> String {
    const GIB_KIB: u64 = 1024 * 1024;
    if kib.is_multiple_of(GIB_KIB) {
        return format!("{} GiB", kib / GIB_KIB);
    }
    let tenths = (kib * 10).div_ceil(GIB_KIB);
    format!("{}.{} GiB", tenths / 10, tenths % 10)
}

/// The UTC calendar date of a Unix timestamp in milliseconds.
pub fn utc_date(ms: TimestampMs) -> String {
    // Howard Hinnant's days-to-civil conversion.
    let days = (ms / 86_400_000) as i64 + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests;
