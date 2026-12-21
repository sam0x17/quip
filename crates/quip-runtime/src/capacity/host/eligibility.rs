//! Whether this host can run Quip's managed inference, with every unmet
//! requirement named by its required and found values before any download.
//!
//! A host that is eligible but busy, such as one whose GPU another job is
//! using, is not ineligible: admission waits for it instead.

pub use super::choice::GpuChoice;
use super::{
    DetectedGpus, HostFacts,
    gpu::{ComputeMode, GpuDetails, GpuDevice, GpuInventory, driver_version},
};
use crate::capacity::{HostFact, grouped, split_member_bytes};
use quip_models::catalog::{MODEL_CATALOG, linux_ladder};
use std::{collections::HashSet, fmt, io, path::PathBuf};

const GIB: u64 = 1 << 30;
/// The macOS floor of the pinned oMLX environment.
pub const OMLX_MACOS_MAJOR: u16 = 15;
/// The unified memory the resident 8-bit oMLX profile needs.
pub const OMLX_UNIFIED_MEMORY_BYTES: u64 = 96 * GIB;
/// The system RAM the RTX 4090 qualification profile needs.
pub const LLAMA_SYSTEM_MEMORY_BYTES: u64 = 60 * GIB;

/// The GPUs the pinned llama.cpp build can use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuRequirements {
    /// How messages name the qualified GPU, with its article, such as
    /// `an RTX 4090`.
    pub label: &'static str,
    /// The models qualified with this build, as `nvidia-smi` names them.
    pub qualified_models: &'static [&'static str],
    /// The compute capabilities of the pinned binary's verified kernels.
    pub compute_capabilities: &'static [&'static str],
    pub min_memory_mib: u64,
    /// Such as `570.124.06`.
    pub min_driver: &'static str,
}

/// The pinned llama.cpp build's GPU: its CUDA kernels were verified for
/// compute 8.9, and the RTX 4090 is the qualified card.
pub const LLAMA_GPU: GpuRequirements = GpuRequirements {
    label: "an RTX 4090",
    qualified_models: &["NVIDIA GeForce RTX 4090"],
    compute_capabilities: &["8.9"],
    min_memory_mib: 24_000,
    min_driver: "570.124.06",
};

/// A requirement one GPU does not meet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuShortfall {
    ComputeCapability,
    Memory,
    Driver,
    MigEnabled,
    /// Its compute mode allows no CUDA context.
    ComputeProhibited,
}

impl GpuRequirements {
    /// What `device` lacks, with its best-effort `details` when they could be
    /// read. Unknown details are never a shortfall. A model outside the
    /// qualified list is not a shortfall either; see
    /// [`GpuRequirements::is_qualified_model`].
    pub fn shortfalls(
        &self,
        device: &GpuDevice,
        details: Option<&GpuDetails>,
    ) -> Vec<GpuShortfall> {
        let mut shortfalls = Vec::new();
        if !device
            .compute_capability
            .as_deref()
            .is_some_and(|capability| self.compute_capabilities.contains(&capability))
        {
            shortfalls.push(GpuShortfall::ComputeCapability);
        }
        if !device
            .memory_total_mib
            .is_some_and(|memory| memory >= self.min_memory_mib)
        {
            shortfalls.push(GpuShortfall::Memory);
        }
        if !device
            .driver
            .as_deref()
            .and_then(driver_version)
            .zip(driver_version(self.min_driver))
            .is_some_and(|(driver, minimum)| driver >= minimum)
        {
            shortfalls.push(GpuShortfall::Driver);
        }
        if details.is_some_and(|details| details.mig_enabled == Some(true)) {
            shortfalls.push(GpuShortfall::MigEnabled);
        }
        if details.is_some_and(|details| details.compute_mode == Some(ComputeMode::Prohibited)) {
            shortfalls.push(GpuShortfall::ComputeProhibited);
        }
        shortfalls
    }

    pub fn is_qualified_model(&self, name: &str) -> bool {
        self.qualified_models.contains(&name)
    }

    /// The device meets every required field and is a qualified model.
    pub fn qualifies(&self, device: &GpuDevice) -> bool {
        self.is_qualified_model(&device.name) && self.shortfalls(device, None).is_empty()
    }

    /// How `device` measures up, with its best-effort `details` when they
    /// were read.
    pub fn verdict(&self, device: GpuDevice, details: Option<GpuDetails>) -> GpuVerdict {
        GpuVerdict {
            shortfalls: self.shortfalls(&device, details.as_ref()),
            qualified_model: self.is_qualified_model(&device.name),
            device,
            details,
        }
    }

    /// The GPU managed llama.cpp chooses among `devices` when it uses one:
    /// the qualified model with the lowest UUID that meets every required
    /// field, or, when `options` allow unqualified GPUs and no qualified one
    /// does, the lowest UUID that meets them. Only the device query's
    /// fields count, because the engine does not read the best-effort
    /// details. Callers read it as [`GpuSelection::legacy`] from
    /// [`GpuRequirements::select_all`], so the engine, the probe and
    /// [`Eligibility::llama`] cannot disagree about it.
    pub fn legacy_pick<'a>(
        &self,
        devices: &'a [GpuDevice],
        options: EligibilityOptions,
    ) -> Option<&'a GpuDevice> {
        let lowest = |qualified_only: bool| {
            devices
                .iter()
                .filter(|device| {
                    self.shortfalls(device, None).is_empty()
                        && (!qualified_only || self.is_qualified_model(&device.name))
                })
                .min_by(|a, b| a.uuid.cmp(&b.uuid))
        };
        lowest(true).or_else(|| lowest(false).filter(|_| options.allow_unqualified_gpu))
    }

    /// Every GPU in `devices`, sorted into the ones managed llama.cpp may
    /// use and the others, each with the reason it is not used.
    ///
    /// A GPU is used when it misses no requirement of the device query, nor
    /// of the best-effort `details` when they were read; when it is a
    /// qualified model, or `options` allow unqualified ones; and when
    /// `choice` includes it. On a qualified pair, if just one budget is
    /// capped and cannot cover its part of any supported split, the other
    /// GPU is selected alone. Used GPUs are in CUDA order: qualified models
    /// first, then unqualified ones, each by ascending UUID. The order does
    /// not depend on free memory or the PCI slot, so it survives reboots and
    /// slot moves, and the first used GPU is [`GpuRequirements::legacy_pick`]'s
    /// whenever that one is used.
    pub fn select_all(
        &self,
        devices: &[GpuDevice],
        details: Option<&[GpuDetails]>,
        options: EligibilityOptions,
        choice: &GpuChoice,
    ) -> GpuSelection {
        let legacy = self
            .legacy_pick(devices, options)
            .map(|device| device.uuid.clone());
        let (mut used, mut excluded) = (Vec::new(), Vec::new());
        let mut seen = HashSet::new();
        for device in devices {
            if !seen.insert(device.uuid.as_str()) {
                // A GPU listed twice is still one CUDA device.
                continue;
            }
            let details = details
                .and_then(|rows| rows.iter().find(|row| row.uuid == device.uuid))
                .cloned();
            let verdict = self.verdict(device.clone(), details);
            let reason = match verdict.reason(self, options) {
                Some(reason) => Some(Exclusion::Ineligible(reason)),
                None if !choice.includes(&device.uuid) => Some(Exclusion::NotChosen),
                None => None,
            };
            match reason {
                Some(reason) => excluded.push(ExcludedGpu {
                    device: verdict.device,
                    details: verdict.details,
                    reason,
                }),
                None => used.push(SelectedGpu {
                    unqualified: !verdict.qualified_model,
                    device: verdict.device,
                    details: verdict.details,
                }),
            }
        }
        used.sort_by(|a, b| {
            a.unqualified
                .cmp(&b.unqualified)
                .then_with(|| a.device.uuid.cmp(&b.device.uuid))
        });
        // Both physical cards stay listed, including the legacy pick.
        // Only the effective set changes for planning and receipt identity.
        if *self == LLAMA_GPU
            && devices.len() == 2
            && let Some(index) = unusable_split_member(&used, details, choice)
        {
            let gpu = used.remove(index);
            excluded.push(ExcludedGpu {
                device: gpu.device,
                details: gpu.details,
                reason: Exclusion::NotChosen,
            });
        }
        let missing = choice
            .chosen()
            .unwrap_or_default()
            .into_iter()
            .filter(|uuid| {
                !devices
                    .iter()
                    .any(|device| device.uuid.eq_ignore_ascii_case(uuid))
            })
            .map(str::to_owned)
            .collect();
        GpuSelection {
            used,
            excluded,
            missing,
            listed: seen.len(),
            legacy,
        }
    }

    /// Such as `an RTX 4090 (compute 8.9, at least 24,000 MiB, driver
    /// 570.124.06 or newer)`, with the MIG and compute-mode requirements when
    /// a device misses them.
    fn describe(&self, shortfalls: &[GpuShortfall]) -> String {
        let mut text = format!(
            "{} (compute {}, at least {} MiB, driver {} or newer",
            self.label,
            self.compute_capabilities.join(" or "),
            grouped(self.min_memory_mib),
            self.min_driver
        );
        if shortfalls.contains(&GpuShortfall::MigEnabled) {
            text.push_str(", MIG disabled");
        }
        if shortfalls.contains(&GpuShortfall::ComputeProhibited) {
            text.push_str(", a compute mode that allows CUDA");
        }
        text.push(')');
        text
    }
}

/// A physical cap can rule out a split independently of load, context,
/// model variant or tier. The remaining GPU must still pass normal admission.
fn unusable_split_member(
    used: &[SelectedGpu],
    details: Option<&[GpuDetails]>,
    choice: &GpuChoice,
) -> Option<usize> {
    let [first, last] = used else {
        return None;
    };
    if first.unqualified || last.unqualified || first.device.driver != last.device.driver {
        return None;
    }
    choice.validate().ok()?;
    let index = match (
        choice.percent(&first.device.uuid),
        choice.percent(&last.device.uuid),
    ) {
        (1..=99, 100) if choice.has_capped_peer(&last.device.uuid) => 0,
        (100, 1..=99) if choice.has_capped_peer(&first.device.uuid) => 1,
        _ => return None,
    };
    // Detail rows are optional, but duplicates or a different inventory
    // could have hidden a shortfall behind the first matching row.
    let rows = details.unwrap_or_default();
    if rows.len() > 2
        || matches!(rows, [a, b] if a.uuid == b.uuid
            || (a.index.is_some() && a.index == b.index)
            || !distinct_buses(a, b))
        || rows
            .iter()
            .any(|row| !used.iter().any(|gpu| row.uuid == gpu.device.uuid))
    {
        return None;
    }
    let device = &used[index].device;
    let mib = choice.limit_mib(&device.uuid, device.memory_total_mib)?;
    let bytes = mib.checked_mul(1 << 20)?;
    split_impossible(index, bytes).then_some(index)
}

// Driver tools may use different padding, case or an implicit domain.
fn distinct_buses(a: &GpuDetails, b: &GpuDetails) -> bool {
    fn address(text: &str) -> Option<[u32; 4]> {
        let mut parts = text.rsplit(['.', ':']);
        let mut value = [0; 4];
        for field in &mut value[1..] {
            *field = u32::from_str_radix(parts.next()?, 16).ok()?;
        }
        if let Some(domain) = parts.next() {
            value[0] = u32::from_str_radix(domain, 16).ok()?;
        }
        parts.next().is_none().then_some(value)
    }
    match (&a.pci_bus_id, &b.pci_bus_id) {
        (Some(a), Some(b)) => address(a).zip(address(b)).is_some_and(|(a, b)| a != b),
        _ => true,
    }
}

/// An unknown or incomplete layout leaves the original selection intact.
/// The unqualified Cascade profile also budgets its fixed worker overhead
/// on every card. Its first block alone is only about 20 MiB, with no
/// projector. Such a tiny assignment cannot pass the cold load check.
fn split_impossible(index: usize, bytes: u64) -> bool {
    !MODEL_CATALOG.is_empty()
        && MODEL_CATALOG.iter().all(|entry| {
            let ladder = linux_ladder(entry);
            !ladder.is_empty()
                && ladder.iter().all(|tier| {
                    tier.downloadable()
                        && tier
                            .linux_files()
                            .and_then(|files| split_member_bytes(files, 2, index))
                            .is_some_and(|minimum| {
                                bytes < minimum
                                    || (entry.family == quip_models::catalog::CASCADE_FAMILY
                                        && bytes
                                            < crate::capacity::plan::vram::CASCADE_OVERHEAD
                                                .base_bytes)
                            })
                })
        })
}

/// Choices that change what counts as eligible.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EligibilityOptions {
    /// Accept a GPU that meets every requirement but is not a qualified
    /// model. The selected GPU is then marked unqualified, so measurements
    /// made on it can say so.
    pub allow_unqualified_gpu: bool,
}

/// Every GPU the driver lists, sorted by [`GpuRequirements::select_all`]
/// into the ones managed llama.cpp may use and the others.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuSelection {
    /// In CUDA order: qualified models first, then unqualified ones, each
    /// by ascending UUID.
    pub used: Vec<SelectedGpu>,
    /// Listed GPUs that are not used, in the order the driver lists them,
    /// each with its reason.
    pub excluded: Vec<ExcludedGpu>,
    /// UUIDs the choice names that the driver does not list.
    pub missing: Vec<String>,
    /// How many GPUs the driver lists.
    pub listed: usize,
    /// The UUID of [`GpuRequirements::legacy_pick`]'s GPU among the listed
    /// ones, whether or not it is used.
    pub legacy: Option<String>,
}

impl GpuSelection {
    /// The GPUs the engine launches on: every used GPU, in CUDA order,
    /// across which it splits the model. The first is the legacy pick
    /// whenever that GPU is used.
    pub fn launched(&self) -> &[SelectedGpu] {
        &self.used
    }

    /// Driver shared by all selected, qualified cards. The parallel
    /// launcher requires this match before checking live memory.
    pub fn shared_driver(&self) -> Option<&str> {
        let cards = self.launched();
        let driver = cards.first()?.device.driver.as_deref()?;
        cards
            .iter()
            .all(|gpu| !gpu.unqualified && gpu.device.driver.as_deref() == Some(driver))
            .then_some(driver)
    }

    // The selector deliberately omits a positive budget only after
    // proving that the peer cannot hold even its mandatory tensors.
    pub(crate) fn skipped_budget(&self, choice: &GpuChoice) -> bool {
        self.excluded
            .iter()
            .any(|gpu| gpu.skipped_percent(choice).is_some())
    }

    /// Why `choice` leaves managed llama.cpp no GPU while the driver lists
    /// some, such as `none of the GPUs in capacity.gpus can run managed
    /// llama.cpp: GPU 0 (GPU-e97ced9a…): MIG enabled; GPU-0b3c56a1… is not
    /// listed by the NVIDIA driver`. `None` when a GPU is used, when the
    /// choice is every GPU, or when the driver lists none.
    pub fn unusable_choice(&self, choice: &GpuChoice) -> Option<String> {
        if !self.used.is_empty() || self.listed == 0 || choice.is_all() {
            return None;
        }
        let reasons: Vec<String> = self
            .excluded
            .iter()
            .filter(|gpu| choice.includes(&gpu.device.uuid))
            .map(|gpu| format!("{}: {}", gpu.label(), gpu.reason_for(choice)))
            .chain(self.missing.iter().map(|uuid| {
                format!(
                    "{} is not listed by the NVIDIA driver",
                    HostFact::short_gpu_uuid(uuid)
                )
            }))
            .collect();
        Some(format!(
            "none of the GPUs in capacity.gpus can run managed llama.cpp: {}",
            reasons.join("; ")
        ))
    }

    /// The device of [`GpuSelection::legacy`].
    pub fn legacy_device(&self) -> Option<&GpuDevice> {
        let uuid = self.legacy.as_deref()?;
        self.used
            .iter()
            .map(|gpu| &gpu.device)
            .chain(self.excluded.iter().map(|gpu| &gpu.device))
            .find(|device| device.uuid == uuid)
    }
}

/// A listed GPU that managed llama.cpp does not use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExcludedGpu {
    pub device: GpuDevice,
    pub details: Option<GpuDetails>,
    pub reason: Exclusion,
}

impl ExcludedGpu {
    /// A positive cap remains selected in the editor even when the
    /// launcher cannot assign the GPU its share. Use the original choice.
    pub fn budget_reason(&self, choice: &GpuChoice) -> Option<String> {
        let percent = self.skipped_percent(choice)?;
        Some(format!(
            "its {percent}% VRAM limit is too small for a split"
        ))
    }

    fn skipped_percent(&self, choice: &GpuChoice) -> Option<u8> {
        let percent = choice.percent(&self.device.uuid);
        (self.reason == Exclusion::NotChosen && (1..100).contains(&percent)).then_some(percent)
    }

    /// Explain this exclusion in the context of the saved or draft choice.
    pub fn reason_for(&self, choice: &GpuChoice) -> String {
        self.budget_reason(choice)
            .unwrap_or_else(|| self.reason.text().to_owned())
    }

    /// Such as `GPU 2 (GPU-1c2d3e4f…)`; see [`HostFact::gpu_label`].
    pub fn label(&self) -> String {
        HostFact::gpu_label(gpu_index(self.details.as_ref()), &self.device.uuid)
    }
}

/// Why a listed GPU is not used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exclusion {
    /// It cannot run the model: the text names the first requirement it
    /// misses, from [`GpuVerdict::reason`].
    Ineligible(String),
    /// Eligible but omitted from the launch. Use [`ExcludedGpu::reason_for`]
    /// to distinguish a disabled GPU from one whose budget precludes a split.
    NotChosen,
}

impl Exclusion {
    /// Such as `compute 6.1, needs 8.9` or `it is not chosen in
    /// capacity.gpus`.
    ///
    /// Use [`ExcludedGpu::reason_for`] for a launch with per-card budgets.
    pub fn text(&self) -> &str {
        match self {
            Self::Ineligible(reason) => reason,
            Self::NotChosen => "it is not chosen in capacity.gpus",
        }
    }
}

fn gpu_index(details: Option<&GpuDetails>) -> Option<u32> {
    details.and_then(|details| details.index)
}

/// How messages name the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Machine {
    Mac,
    Other,
}

/// The outcome of an eligibility check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Eligibility {
    pub machine: Machine,
    /// Every requirement the host does not meet.
    pub unmet: Vec<Requirement>,
    /// The GPU managed llama.cpp would use: the first of
    /// [`GpuSelection::used`].
    pub gpu: Option<SelectedGpu>,
    /// Every GPU the driver lists, sorted into those managed llama.cpp may
    /// use and the others with their reasons; `None` when the GPUs were
    /// not listed. The engine launches on [`Eligibility::gpu`] alone.
    pub gpus: Option<GpuSelection>,
    /// Facts worth stating that do not make the host ineligible.
    pub notices: Vec<String>,
}

/// A GPU an eligible Linux host would use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectedGpu {
    pub device: GpuDevice,
    pub details: Option<GpuDetails>,
    /// It meets every requirement but is not a qualified model, and the
    /// options allowed it.
    pub unqualified: bool,
}

impl SelectedGpu {
    /// Such as `GPU 0 (GPU-e97ced9a…)`; see [`HostFact::gpu_label`].
    pub fn label(&self) -> String {
        HostFact::gpu_label(gpu_index(self.details.as_ref()), &self.device.uuid)
    }
}

/// One unmet requirement with the required and found values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Requirement {
    /// The operating system and processor.
    Platform { need: &'static str, found: String },
    /// An x86_64 build of Quip running under Rosetta on Apple Silicon.
    NativeBuild,
    MacosVersion {
        need_major: u16,
        found: Option<String>,
    },
    UnifiedMemory {
        need_bytes: u64,
        found_bytes: Option<u64>,
    },
    SystemMemory {
        need_bytes: u64,
        found_bytes: Option<u64>,
    },
    Gpu {
        need: GpuRequirements,
        found: GpuFound,
    },
    /// The GPUs `capacity.gpus` lists cannot run the model, while the
    /// driver lists others: the text of [`GpuSelection::unusable_choice`].
    ChosenGpus(String),
    Disk {
        /// What needs the space, such as `Q3_K_M weights`.
        purpose: String,
        directory: PathBuf,
        need_bytes: u64,
        free_bytes: u64,
    },
}

/// What a GPU requirement found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GpuFound {
    /// The GPUs could not be listed, for this reason.
    Unreadable(String),
    /// Each listed GPU and what it lacks; empty when there is none.
    Devices(Vec<GpuVerdict>),
}

/// One GPU and how it measures up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuVerdict {
    pub device: GpuDevice,
    pub details: Option<GpuDetails>,
    pub shortfalls: Vec<GpuShortfall>,
    pub qualified_model: bool,
}

impl GpuVerdict {
    fn eligible(&self) -> bool {
        self.shortfalls.is_empty()
    }

    /// Such as `GPU 0 (GPU-e97ced9a…)`; see [`HostFact::gpu_label`].
    pub fn label(&self) -> String {
        HostFact::gpu_label(gpu_index(self.details.as_ref()), &self.device.uuid)
    }

    /// Why managed llama.cpp cannot use this GPU, naming the first
    /// requirement of `need` it misses, such as `compute 6.1, needs 8.9`.
    /// A GPU that meets them all but is not a qualified model gets the
    /// setting that accepts it, unless `options` already do. `None` when
    /// the GPU can run the model.
    pub fn reason(&self, need: &GpuRequirements, options: EligibilityOptions) -> Option<String> {
        let device = &self.device;
        if let Some(shortfall) = self.shortfalls.first() {
            return Some(match shortfall {
                GpuShortfall::ComputeCapability => format!(
                    "compute {}, needs {}",
                    device.compute_capability.as_deref().unwrap_or("unknown"),
                    need.compute_capabilities.join(" or ")
                ),
                GpuShortfall::Memory => match device.memory_total_mib {
                    Some(mib) => format!(
                        "{} MiB, needs at least {}",
                        grouped(mib),
                        grouped(need.min_memory_mib)
                    ),
                    None => format!(
                        "memory unknown, needs at least {} MiB",
                        grouped(need.min_memory_mib)
                    ),
                },
                GpuShortfall::Driver => format!(
                    "driver {}, needs {} or newer",
                    device.driver.as_deref().unwrap_or("unknown"),
                    need.min_driver
                ),
                GpuShortfall::MigEnabled => "MIG enabled".into(),
                GpuShortfall::ComputeProhibited => {
                    "compute mode Prohibited, which allows no CUDA context".into()
                }
            });
        }
        (!self.qualified_model && !options.allow_unqualified_gpu).then(|| {
            "not a qualified model; quip settings set execution.allow_unqualified_gpu true \
             accepts it"
                .into()
        })
    }

    /// Such as `NVIDIA GeForce RTX 3080 (compute 8.6, 10,240 MiB, driver
    /// 560.35.03)`.
    fn describe(&self) -> String {
        let device = &self.device;
        let mut text = format!(
            "{} (compute {}, {}, driver {}",
            device.name,
            device.compute_capability.as_deref().unwrap_or("unknown"),
            device
                .memory_total_mib
                .map_or("memory unknown".to_owned(), |mib| format!(
                    "{} MiB",
                    grouped(mib)
                )),
            device.driver.as_deref().unwrap_or("unknown")
        );
        if self.shortfalls.contains(&GpuShortfall::MigEnabled) {
            text.push_str(", MIG enabled");
        }
        if self.shortfalls.contains(&GpuShortfall::ComputeProhibited) {
            text.push_str(", compute mode Prohibited");
        }
        text.push(')');
        if self.eligible() && !self.qualified_model {
            text.push_str(", which meets these requirements but is not a qualified model");
        }
        text
    }
}

impl Requirement {
    /// One line naming the requirement, the required value and the found one.
    pub fn line(&self) -> String {
        match self {
            Self::Platform { need, found } => format!("Platform: need {need}; found {found}"),
            Self::NativeBuild => "Quip build: need the arm64 build; found the x86_64 build \
                                  running under Rosetta. Install the arm64 build of Quip"
                .into(),
            Self::MacosVersion { need_major, found } => format!(
                "macOS: need {need_major} or newer; found {}",
                found.as_deref().unwrap_or("an unknown version")
            ),
            Self::UnifiedMemory {
                need_bytes,
                found_bytes,
            } => format!(
                "Unified memory: need at least {} for the resident 8-bit profile; found {}",
                gib(*need_bytes),
                found_bytes.map_or("an unknown amount".into(), gib)
            ),
            Self::SystemMemory {
                need_bytes,
                found_bytes,
            } => format!(
                "System RAM: need at least {}; found {}",
                gib(*need_bytes),
                found_bytes.map_or("an unknown amount".into(), gib)
            ),
            Self::Gpu { need, found } => {
                let (shortfalls, found): (Vec<GpuShortfall>, String) = match found {
                    GpuFound::Unreadable(reason) => (Vec::new(), format!("none, because {reason}")),
                    GpuFound::Devices(devices) if devices.is_empty() => {
                        (Vec::new(), "no NVIDIA GPU".into())
                    }
                    GpuFound::Devices(devices) => (
                        devices
                            .iter()
                            .flat_map(|device| device.shortfalls.iter().copied())
                            .collect(),
                        devices
                            .iter()
                            .map(GpuVerdict::describe)
                            .collect::<Vec<_>>()
                            .join("; "),
                    ),
                };
                format!(
                    "NVIDIA GPU: need {}; found {found}",
                    need.describe(&shortfalls)
                )
            }
            Self::ChosenGpus(reason) => format!("NVIDIA GPU: {reason}"),
            Self::Disk {
                purpose,
                directory,
                need_bytes,
                free_bytes,
            } => format!(
                "Disk: {purpose} need {} bytes in {}; {} free",
                grouped(*need_bytes),
                directory.display(),
                grouped(*free_bytes)
            ),
        }
    }
}

/// Whole GiB, or one decimal rounded down so a value just under a floor
/// never prints as the floor.
fn gib(bytes: u64) -> String {
    if bytes.is_multiple_of(GIB) {
        format!("{} GiB", bytes / GIB)
    } else {
        let tenths = u128::from(bytes) * 10 / u128::from(GIB);
        format!("{}.{} GiB", tenths / 10, tenths % 10)
    }
}

impl Eligibility {
    /// Managed oMLX: native Apple Silicon, macOS 15 or newer and 96 GiB of
    /// unified memory.
    pub fn omlx(facts: &HostFacts) -> Self {
        let mut unmet = Vec::new();
        let mac = facts.mac();
        if facts.os != "macos" {
            unmet.push(Requirement::Platform {
                need: "native Apple Silicon macOS",
                found: format!("{} {}", facts.os, facts.arch),
            });
        } else if facts.arch != "aarch64" {
            unmet.push(if mac.is_some_and(|mac| mac.translated) {
                Requirement::NativeBuild
            } else {
                Requirement::Platform {
                    need: "Apple Silicon",
                    found: format!("an Intel Mac ({})", facts.arch),
                }
            });
        }
        if let Some(mac) = mac {
            if !mac
                .macos_major()
                .is_some_and(|major| major >= OMLX_MACOS_MAJOR)
            {
                unmet.push(Requirement::MacosVersion {
                    need_major: OMLX_MACOS_MAJOR,
                    found: mac.os_version.clone(),
                });
            }
            if !mac
                .memory_bytes
                .is_some_and(|bytes| bytes >= OMLX_UNIFIED_MEMORY_BYTES)
            {
                unmet.push(Requirement::UnifiedMemory {
                    need_bytes: OMLX_UNIFIED_MEMORY_BYTES,
                    found_bytes: mac.memory_bytes,
                });
            }
        }
        Self {
            machine: if facts.os == "macos" {
                Machine::Mac
            } else {
                Machine::Other
            },
            unmet,
            gpu: None,
            gpus: None,
            notices: Vec::new(),
        }
    }

    /// Managed llama.cpp: x86_64 Linux, 60 GiB of system RAM and an NVIDIA
    /// GPU that meets [`LLAMA_GPU`]. It checks the first GPU the engine
    /// would use, the first used GPU of [`GpuRequirements::select_all`]
    /// with the same `options` and the saved `choice`, and lists every GPU
    /// with its reason in [`Eligibility::gpus`]; the engine loads on every
    /// used one.
    pub fn llama(
        facts: &HostFacts,
        gpus: &dyn GpuInventory,
        options: EligibilityOptions,
        choice: &GpuChoice,
    ) -> Self {
        Self::llama_with_inventory(facts, gpus, options, choice).0
    }

    /// Return the inventory used for eligibility so a probe plan can
    /// explain the receipt and the predicted layout from one reading.
    pub(crate) fn llama_with_inventory(
        facts: &HostFacts,
        gpus: &dyn GpuInventory,
        options: EligibilityOptions,
        choice: &GpuChoice,
    ) -> (Self, Option<DetectedGpus>) {
        let mut eligibility = Self {
            machine: Machine::Other,
            unmet: Vec::new(),
            gpu: None,
            gpus: None,
            notices: Vec::new(),
        };
        if !(facts.os == "linux" && facts.arch == "x86_64") {
            eligibility.unmet.push(Requirement::Platform {
                need: "x86_64 Linux",
                found: format!("{} {}", facts.os, facts.arch),
            });
        }
        let Some(linux) = facts.linux() else {
            return (eligibility, None);
        };
        let memory = linux.memory_total_kib.map(|kib| kib.saturating_mul(1024));
        if !memory.is_some_and(|bytes| bytes >= LLAMA_SYSTEM_MEMORY_BYTES) {
            eligibility.unmet.push(Requirement::SystemMemory {
                need_bytes: LLAMA_SYSTEM_MEMORY_BYTES,
                found_bytes: memory,
            });
        }
        let detected = eligibility.check_gpu(gpus, options, choice);
        (eligibility, detected)
    }

    fn check_gpu(
        &mut self,
        gpus: &dyn GpuInventory,
        options: EligibilityOptions,
        choice: &GpuChoice,
    ) -> Option<DetectedGpus> {
        let need = LLAMA_GPU;
        let (detected, warning) = match DetectedGpus::read(gpus, options, choice) {
            Ok(reading) => reading,
            Err(error) => {
                let reason = if error.kind() == io::ErrorKind::NotFound {
                    "nvidia-smi was not found; install the NVIDIA driver".to_owned()
                } else {
                    format!("nvidia-smi failed: {error}")
                };
                self.unmet.push(Requirement::Gpu {
                    need,
                    found: GpuFound::Unreadable(reason),
                });
                return None;
            }
        };
        if let Some(error) = warning
            && !detected.devices.is_empty()
        {
            self.notices.push(format!(
                "Could not read the GPU's compute mode, MIG mode and display state \
                 ({error}), so they were not checked."
            ));
        }
        let selection = &detected.selection;
        let unusable = selection.unusable_choice(choice);
        let selected = selection.used.first().cloned();
        self.gpus = Some(selection.clone());
        let Some(selected) = selected else {
            self.unmet.push(match unusable {
                Some(reason) => Requirement::ChosenGpus(reason),
                None => Requirement::Gpu {
                    need,
                    found: GpuFound::Devices(
                        detected
                            .devices
                            .iter()
                            .map(|device| {
                                let details = detected
                                    .details
                                    .iter()
                                    .flatten()
                                    .find(|details| details.uuid == device.uuid)
                                    .cloned();
                                need.verdict(device.clone(), details)
                            })
                            .collect(),
                    ),
                },
            });
            return Some(detected);
        };
        if detected.devices.len() > 1 {
            self.notices.extend(several_gpu_notices(selection, choice));
        } else {
            self.notices.extend(one_gpu_notices(&selected));
        }
        self.gpu = Some(selected);
        Some(detected)
    }

    /// Add a disk requirement: `purpose` needs `need_bytes` in `directory`,
    /// which has `free_bytes`. Unmet only when the space is short.
    pub fn require_disk(
        &mut self,
        purpose: impl Into<String>,
        directory: impl Into<PathBuf>,
        need_bytes: u64,
        free_bytes: u64,
    ) {
        if free_bytes < need_bytes {
            self.unmet.push(Requirement::Disk {
                purpose: purpose.into(),
                directory: directory.into(),
                need_bytes,
                free_bytes,
            });
        }
    }

    pub fn is_eligible(&self) -> bool {
        self.unmet.is_empty()
    }

    /// The eligible outcome, or an error naming every unmet requirement.
    pub fn into_result(self) -> Result<Self, HostIneligible> {
        if self.is_eligible() {
            Ok(self)
        } else {
            Err(HostIneligible {
                machine: self.machine,
                unmet: self.unmet,
            })
        }
    }
}

/// The notices of a host that lists one GPU, `gpu`, which needs no name.
fn one_gpu_notices(gpu: &SelectedGpu) -> Vec<String> {
    let mut notices = Vec::new();
    if gpu.unqualified {
        notices.push(unqualified_notice(&gpu.device.name));
    }
    let details = gpu.details.as_ref();
    if details.is_some_and(|details| details.compute_mode == Some(ComputeMode::ExclusiveProcess)) {
        notices.push(
            "The GPU is in Exclusive_Process compute mode, so Quip's llama.cpp worker must be its \
             only compute process."
                .into(),
        );
    }
    if details.is_some_and(|details| details.display_active == Some(true)) {
        notices.push(
            "The GPU drives a display, whose memory use varies and lowers the context Quip can \
             hold."
                .into(),
        );
    }
    notices
}

/// The notices of a host that lists several GPUs (design section 3.3):
/// which GPUs the model uses, whether they are different models, what
/// each used GPU's state means, and why each other GPU is not used.
fn several_gpu_notices(selection: &GpuSelection, choice: &GpuChoice) -> Vec<String> {
    let used = &selection.used;
    let labels: Vec<String> = used.iter().map(SelectedGpu::label).collect();
    let mut notices = vec![match labels.as_slice() {
        [only] => format!("Quip uses one GPU, {only}."),
        _ => format!(
            "Quip splits the model across {} GPUs: {}.",
            labels.len(),
            and_list(&labels)
        ),
    }];
    let mut models: Vec<&str> = Vec::new();
    for gpu in used {
        if !models.contains(&gpu.device.name.as_str()) {
            models.push(&gpu.device.name);
        }
    }
    if models.len() > 1 {
        let models: Vec<String> = models.into_iter().map(str::to_owned).collect();
        notices.push(format!(
            "Quip splits the model across different GPU models ({}); it sizes each GPU's share \
             from its own memory.",
            and_list(&models)
        ));
    }
    let mut unqualified: Vec<&str> = Vec::new();
    for gpu in used.iter().filter(|gpu| gpu.unqualified) {
        if !unqualified.contains(&gpu.device.name.as_str()) {
            unqualified.push(&gpu.device.name);
            notices.push(unqualified_notice(&gpu.device.name));
        }
    }
    for (gpu, label) in used.iter().zip(&labels) {
        let Some(details) = &gpu.details else {
            continue;
        };
        if details.display_active == Some(true) {
            notices.push(format!(
                "{label} drives a display, whose memory use varies and lowers the context Quip \
                 can hold."
            ));
        }
        if details.compute_mode == Some(ComputeMode::ExclusiveProcess) {
            notices.push(format!(
                "{label} is in Exclusive_Process compute mode, so Quip's llama.cpp worker must \
                 be its only compute process."
            ));
        }
    }
    for gpu in &selection.excluded {
        notices.push(format!(
            "{} is not used: {}.",
            gpu.label(),
            gpu.reason_for(choice)
        ));
    }
    for uuid in &selection.missing {
        notices.push(format!(
            "{} is chosen in capacity.gpus but the NVIDIA driver does not list it.",
            HostFact::short_gpu_uuid(uuid)
        ));
    }
    notices
}

fn unqualified_notice(name: &str) -> String {
    format!(
        "The {name} is not a qualified GPU. Quip uses it because unqualified GPUs are allowed, \
         and marks its measurements as unqualified."
    )
}

/// `a`, `a and b`, or `a, b and c`.
pub(crate) fn and_list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [only] => only.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// The host does not meet one or more requirements. Its message lists each
/// with the required and found values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostIneligible {
    pub machine: Machine,
    pub unmet: Vec<Requirement>,
}

impl HostIneligible {
    /// A listed GPU that meets every requirement but is not a qualified
    /// model, which [`EligibilityOptions::allow_unqualified_gpu`] accepts.
    pub fn unqualified_gpu(&self) -> Option<&GpuDevice> {
        self.unmet.iter().find_map(|requirement| match requirement {
            Requirement::Gpu {
                found: GpuFound::Devices(verdicts),
                ..
            } => verdicts
                .iter()
                .find(|verdict| verdict.eligible() && !verdict.qualified_model)
                .map(|verdict| &verdict.device),
            _ => None,
        })
    }

    /// The unmet requirements on one line, for a status report.
    pub fn summary(&self) -> String {
        let lines: Vec<String> = self.unmet.iter().map(Requirement::line).collect();
        format!("{}.", lines.join(". "))
    }
}

impl fmt::Display for HostIneligible {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let machine = match self.machine {
            Machine::Mac => "this Mac",
            Machine::Other => "this machine",
        };
        writeln!(f, "Quip's managed inference cannot run on {machine}:")?;
        for requirement in &self.unmet {
            writeln!(f, "  - {}", requirement.line())?;
        }
        write!(
            f,
            "To use another inference server instead, set mode = \"external_qwen\" with `quip \
             settings edit`."
        )
    }
}

impl std::error::Error for HostIneligible {}

#[cfg(test)]
mod tests;
