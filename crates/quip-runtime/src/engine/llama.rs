//! Managed llama.cpp router with one model resident at a time, loaded explicitly before dispatch
//! with every layer on the GPU and checked for placement after each load.
//!
//! On several GPUs the router splits one copy of the model by layers: each
//! GPU holds a contiguous run of llama.cpp's layer slots, in the counts the
//! split planner gives for the GPUs' total memory (design section 2.5).
//! Independent copies can also run on disjoint GPU sets. A generation
//! owns all their routers and stops them under a single shutdown permit.

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod copies;

#[cfg(test)]
mod fake_router;
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod guarded;
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
pub(super) use guarded::RouterKind;
mod gpu;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) const MINIMUM_POOL_RAM_KIB: u64 = gpu::MINIMUM_AVAILABLE_RAM_KIB;
mod idle;
mod inventory;
mod slots;
pub(super) use slots::FixedPool;
#[cfg(test)]
use slots::FixedSlots;
#[cfg(test)]
pub(super) use slots::group::{DispatchError, Group, Handoff, Registration};
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
pub(super) use slots::group::{
    cards::Cards,
    lease::{GroupLease, LaunchFailure},
    managed::{
        Managed as ManagedWorkers, Selection as WorkerSelection,
        survey::{Instrument, ProbeCard},
    },
};
mod load;
mod placement;
mod probe;
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
pub(crate) use probe::{DedicatedFixture, PendingPair};
#[cfg(test)]
pub(super) mod tests;
mod vram;

pub use placement::WeightPlacement;
pub use probe::{
    DeviceMemory, LlamaLoad, LlamaOracle, PROBE_MEMORY_MARGIN_MIB, PROBE_NICE, ProbePreset,
    ProbeRouter, RouterMemory,
};
#[cfg(target_os = "linux")]
pub(super) use probe::{group_running, process_group};

use crate::capacity::{
    elastic::{KvCache, Layout},
    host::DetectedGpus,
    plan::{
        LinuxLayout, OverheadEstimate, SplitEstimate, VramModel,
        split::{LayerLayout, PIPELINE_MODE, PipelineMode, SplitDevice, plan_split_for},
        vram::DeviceLoad,
    },
};
use fs2::FileExt;
use quip_agent::executor::InferenceGate;
use quip_models::EndpointConfig;
use reqwest::{Client, StatusCode};
use rustix::{
    fs::OFlags,
    process::{Pid, Signal, geteuid, kill_process, kill_process_group},
};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    future::Future,
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddrV4, TcpListener},
    os::unix::fs::{MetadataExt, OpenOptionsExt, symlink},
    path::{Path, PathBuf},
    pin::Pin,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    process::{Child, Command},
    sync::{OwnedRwLockWriteGuard, RwLock},
    time::{sleep, timeout},
};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(45);
const STOP_TIMEOUT: Duration = Duration::from_secs(25);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_STATUS_BYTES: usize = 64 * 1024;

pub struct LlamaConfig {
    pub executable: PathBuf,
    pub library_directory: PathBuf,
    pub weights: PathBuf,
    pub projector: Option<PathBuf>,
    pub model_id: String,
    pub context_tokens: u32,
    pub output_tokens: u32,
    /// Unload the model this long after Quip's last inference ends. Zero keeps
    /// it loaded while the router runs.
    pub idle_timeout_seconds: u32,
    /// Where full GPU offload puts the weights, for the post-load placement
    /// check. The CPU-only fixture profile skips the check.
    pub placement: WeightPlacement,
    /// The capacity planner's estimate of the context's GPU memory for this
    /// model on this backend build. With the placement's weights and
    /// projector it sizes the free GPU memory a load needs until a full load
    /// of the preset and context is recorded.
    pub overhead: Option<OverheadEstimate>,
    /// The backend build, part of the key for the worker VRAM records.
    pub backend: String,
    /// An existing, empty, owner-only directory for this generation.
    pub working_directory: PathBuf,
    /// The GPU inventory read for this launch, sorted with the profile's
    /// eligibility options for the `[capacity] gpus` choice saved then. The
    /// router loads on every used GPU of it, in CUDA order, without reading
    /// the inventory again, so it runs on the GPUs the launch's capacity
    /// was keyed by, and the GPU reader reads every one of them. `None`
    /// when the inventory could not be read, which fails a GPU launch with
    /// [`LlamaError::GpuUnavailable`].
    pub gpu_reading: Option<Arc<DetectedGpus>>,
    /// `[capacity] allow_partial_offload`: llama.cpp fits the model to the
    /// free GPU memory, putting what does not fit on the CPU, and a load
    /// that does so is kept with a notice instead of unloaded.
    pub allow_partial_offload: bool,
    pub kv_cache: KvCache,
    /// Where production loads report placements that were not full. A
    /// probe router reports none.
    pub health: Option<Arc<crate::capacity::health::HealthMonitor>>,
    /// How the installed weights divide among their blocks and the output
    /// layer, which a split across several GPUs is planned from. `None`
    /// for a tier that pins none, which cannot be split.
    pub layer_layout: Option<&'static LayerLayout>,
    /// The model's own context limit, the catalog's, at which a split's
    /// counts are planned; never a context pin, so the counts and the
    /// preset that carries them stay the same for a GPU set.
    pub model_limit: u64,
}

/// Where the router's worker puts the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Compute {
    /// The CPU-only fixture profile.
    Cpu,
    /// Every layer on the GPU with llama.cpp's fit logic off, so a model
    /// and context that do not fit fail to load instead of moving tensors
    /// to the CPU without a report.
    FullOffload,
    /// llama.cpp fits the model to the free GPU memory and moves what does
    /// not fit to the CPU, as before production failed loudly. Placement is
    /// still classified after each load.
    PartialOffload,
}

/// The separate fitted profile carries these exact placement options in
/// its identity. Ordinary full-offload receipts keep their existing digest.
pub(crate) const FULL_FIT: &str = "fit-target = 1280\nfit-ctx = 1048576\n";

pub(crate) const Q8_FULL_KEYS: &str = "cache-type-k = q8_0\ncache-type-v = q8_0\nflash-attn = on\n";

/// Private comparison for the measured one-card model only. The
/// larger batch needs a separate fit. Keep the F16 projector loaded.
pub(crate) fn cpu_projector_trial(model: &str, cache: KvCache) -> bool {
    model == "qwen4-abliterated" && cache == KvCache::Q8
}

pub(crate) const CPU_PROJECTOR_KEYS: &str =
    "mmproj-offload = off\nbatch-size = 1920\nubatch-size = 640\n";

impl Compute {
    fn of(gpu: bool, allow_partial_offload: bool) -> Self {
        match (gpu, allow_partial_offload) {
            (false, _) => Self::Cpu,
            (true, false) => Self::FullOffload,
            (true, true) => Self::PartialOffload,
        }
    }

    /// The preset's placement keys on the GPUs of `layout` (design section
    /// 2.4). Several GPUs list every GPU;
    /// full offload adds the layer split and, with pipeline parallelism
    /// off, a tensor override that matches nothing, which turns it off.
    /// Partial offload leaves the split to llama.cpp's fit, which an
    /// override would abort, so it never carries either.
    fn keys(self, layout: &GpuLayout, context: u32) -> String {
        let gpus = layout.gpus;
        let devices = (0..gpus)
            .map(|index| format!("CUDA{index}"))
            .collect::<Vec<_>>()
            .join(",");
        match self {
            Self::Cpu => "device = none\nngl = 0\n".into(),
            Self::FullOffload if gpus <= 1 => {
                "device = CUDA0\nn-gpu-layers = all\nfit = off\n".into()
            }
            Self::FullOffload => {
                let counts = layout
                    .counts
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(",");
                let pipeline = match layout.pipeline {
                    PipelineMode::On => "",
                    PipelineMode::Off => "override-tensor = ^quip-no-match$=CUDA0\n",
                };
                format!(
                    "device = {devices}\nsplit-mode = layer\ntensor-split = {counts}\n\
                     n-gpu-layers = all\nfit = off\n{pipeline}"
                )
            }
            // A fitted 1M load left as little as 946 MiB free despite a
            // 1,024 MiB target. Budget extra room for runtime allocations
            // on every GPU and forbid shrinking the slot to make it fit.
            Self::PartialOffload if u64::from(context) == quip_types::FULL_CONTEXT_TOKENS => {
                format!("device = {devices}\n{FULL_FIT}")
            }
            Self::PartialOffload => format!("device = {devices}\nfit-target = 1024\n"),
        }
    }
}

/// How a launch divides the model among its GPUs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GpuLayout {
    gpus: usize,
    /// The `tensor-split` counts in CUDA order; empty for one GPU.
    counts: Vec<u32>,
    /// The weight bytes each GPU holds with full offload: its blocks, and
    /// the output layer on the last. Empty for one GPU.
    shares: Vec<u64>,
    /// Each GPU's part of the model with full offload, which sizes the free
    /// memory a load needs on it. Empty for one GPU.
    loads: Vec<DeviceLoad>,
    /// The allocated blocks each GPU holds, such as `20..40`. Empty for one
    /// GPU.
    blocks: Vec<std::ops::Range<u32>>,
    /// The weights' layer layout the split divides; `None` for one GPU.
    layer_layout: Option<LayerLayout>,
    pipeline: PipelineMode,
    /// The largest context the split fits on every GPU's total memory,
    /// from [`plan_split_for`]; `None` for one GPU, or when no context of at
    /// least 32,768 tokens fits.
    static_ceiling: Option<u64>,
}

impl GpuLayout {
    /// The whole model on one GPU.
    pub(crate) fn one() -> Self {
        Self {
            gpus: 1,
            counts: Vec::new(),
            shares: Vec::new(),
            loads: Vec::new(),
            blocks: Vec::new(),
            layer_layout: None,
            pipeline: PIPELINE_MODE,
            static_ceiling: None,
        }
    }

    /// The split of the weights whose blocks `layout` describes across
    /// `devices`, in CUDA order, with [`PIPELINE_MODE`], planned at the
    /// model's own context limit `model_limit` from each GPU's total
    /// memory, so it never depends on free memory. One device needs no
    /// split.
    pub(crate) fn plan(
        devices: &[SplitDevice],
        layout: Option<&LayerLayout>,
        projector_bytes: u64,
        overhead: Option<&OverheadEstimate>,
        model_limit: u64,
    ) -> Result<Self, String> {
        Self::plan_for(
            devices,
            layout,
            projector_bytes,
            overhead,
            model_limit,
            SplitEstimate::single(),
        )
    }

    /// Optimize each sequence count at its static ceiling. The pool
    /// search can shrink the cache without moving blocks between cards.
    fn plan_for(
        devices: &[SplitDevice],
        layout: Option<&LayerLayout>,
        projector_bytes: u64,
        overhead: Option<&OverheadEstimate>,
        model_limit: u64,
        estimate: SplitEstimate,
    ) -> Result<Self, String> {
        if devices.len() <= 1 {
            return Ok(Self::one());
        }
        let layout = layout.ok_or("the installed weights pin no layer layout")?;
        let overhead = overhead.ok_or("this llama.cpp build has no planning coefficients")?;
        let plan = plan_split_for(
            devices,
            layout,
            projector_bytes,
            overhead,
            PIPELINE_MODE,
            model_limit,
            estimate,
        );
        let shares = plan
            .devices
            .iter()
            .map(|device| {
                device
                    .slots
                    .clone()
                    .map(|slot| layout.slot_bytes(slot))
                    .sum()
            })
            .collect();
        Ok(Self {
            gpus: devices.len(),
            counts: plan.counts,
            shares,
            loads: plan.devices.iter().map(|device| device.load).collect(),
            blocks: plan
                .devices
                .iter()
                .map(|device| device.blocks.clone())
                .collect(),
            layer_layout: Some(*layout),
            pipeline: PIPELINE_MODE,
            static_ceiling: plan.static_ceiling,
        })
    }

    /// The largest context a split fits on every GPU's total memory, which
    /// bounds a provisional floor from a measurement on fewer of them;
    /// `None` for one GPU, or when no context of at least 32,768 tokens
    /// fits.
    pub(crate) fn static_ceiling(&self) -> Option<u64> {
        self.static_ceiling
    }

    /// What each GPU holds of the model, in CUDA order: the whole model on
    /// one GPU, each GPU's blocks with the projector on the first and the
    /// output layer on the last of a split.
    pub(crate) fn holdings(&self) -> Vec<crate::capacity::plan::GpuHolding> {
        if self.gpus <= 1 {
            return vec![crate::capacity::plan::GpuHolding::whole()];
        }
        self.blocks
            .iter()
            .zip(&self.loads)
            .map(|(blocks, load)| crate::capacity::plan::GpuHolding::split(blocks.clone(), load))
            .collect()
    }

    /// [`Self::plan`] for the catalog model `entry` with the tier files
    /// `files`, as its launch plans it.
    pub(crate) fn for_tier(
        entry: &quip_models::catalog::CatalogEntry,
        files: quip_models::catalog::LinuxModelFiles,
        devices: &[SplitDevice],
    ) -> Result<Self, String> {
        let candidate = entry.linux_candidate;
        Self::plan(
            devices,
            files.weights_bytes.layer_layout,
            files.projector_bytes.gpu_resident,
            OverheadEstimate::find(
                candidate.gguf_architecture,
                candidate.backend_source_revision,
            )
            .as_ref(),
            u64::from(entry.mac_profile.context_tokens),
        )
    }

    /// Use the same cost model and per-card caps when forecasting a
    /// shared worker or reconstructing its saved preset for validation.
    pub(crate) fn for_worker(
        entry: &quip_models::catalog::CatalogEntry,
        files: quip_models::catalog::LinuxModelFiles,
        cards: &crate::capacity::host::GpuSetFacts,
        worker: LinuxLayout,
    ) -> Option<Self> {
        let candidate = entry.linux_candidate;
        let overhead = OverheadEstimate::find(
            candidate.gguf_architecture,
            candidate.backend_source_revision,
        );
        let estimate = staging::split_estimate(worker, overhead.as_ref()).ok()?;
        Self::plan_for(
            &cards.split_devices_for(estimate)?,
            files.weights_bytes.layer_layout,
            files.projector_bytes.gpu_resident,
            overhead.as_ref(),
            u64::from(entry.mac_profile.context_tokens),
            estimate,
        )
        .ok()
    }

    /// What each GPU holds of a split loaded with `compute` at `context`
    /// tokens, which sizes the free memory a load needs on it and the host
    /// memory its pinned graph inputs take; `None` for one GPU. Full
    /// offload keeps the split's pipeline mode, and so its copies of the
    /// graph inputs. Partial offload counts four copies whatever the mode:
    /// its preset cannot carry the override that turns pipeline
    /// parallelism off, since llama.cpp's fit gives up when one is set, and
    /// a fit that keeps every layer on the GPUs without moving a tensor
    /// leaves it on.
    fn split_load(&self, compute: Compute, context: u32) -> Option<load::SplitLoad> {
        if self.gpus <= 1 {
            return None;
        }
        let pipeline = match compute {
            Compute::FullOffload => self.pipeline,
            Compute::PartialOffload | Compute::Cpu => PipelineMode::On,
        };
        Some(load::SplitLoad {
            fixed_slots: None,
            layout: self.layer_layout?,
            devices: self.loads.clone(),
            host_bytes: pipeline.host_bytes(u64::from(context)),
        })
    }

    /// Use the loader's per-device forecast when deciding whether a
    /// cold split can make progress alongside other applications.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn split_forecast(&self, estimate: &VramModel, context: u64) -> Option<Vec<u64>> {
        let split = self.split_load(Compute::FullOffload, context.try_into().ok()?)?;
        Some(load::forecast_mib(estimate, context, Some(&split)))
    }

    /// What a load with `compute` on `gpus` at `context` tokens must put
    /// where. A split's full offload checks each GPU's share and, with
    /// pipeline parallelism on, whether llama.cpp kept it, counting copies
    /// of [`placement::PIPELINE_COPY_BYTES_PER_TOKEN`]; under partial
    /// offload llama.cpp's fit decides the shares.
    fn expectation(
        &self,
        gpus: &GpuSet,
        weights: WeightPlacement,
        compute: Compute,
        context: u32,
    ) -> placement::Expectation {
        if self.gpus <= 1 {
            return placement::Expectation::one(weights);
        }
        let full = compute == Compute::FullOffload;
        placement::Expectation {
            weights,
            split: Some(placement::SplitExpectation {
                gpus: gpus
                    .gpus
                    .iter()
                    .zip(&self.shares)
                    .map(|(gpu, &share)| placement::GpuShare {
                        label: gpu.label.clone(),
                        model_bytes: full.then_some(share),
                    })
                    .collect(),
                pipeline_context: (full && self.pipeline == PipelineMode::On)
                    .then_some(u64::from(context)),
                copy_bytes_per_token: placement::PIPELINE_COPY_BYTES_PER_TOKEN,
            }),
        }
    }
}

type ListenerCheck = Arc<dyn Fn() -> bool + Send + Sync>;
/// Reads the host and GPU for a router process ID.
type GpuRead = Arc<dyn Fn(u32) -> Result<gpu::GpuState, String> + Send + Sync>;
/// The UUIDs of the GPUs the driver lists now.
type GpuList = Arc<dyn Fn() -> Result<Vec<String>, String> + Send + Sync>;

/// One GPU of a launch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LaunchedGpu {
    pub(crate) uuid: String,
    /// Such as `GPU 0 (GPU-e97ced9a…)`.
    pub(crate) label: String,
    /// Reported physical size and the Quip allocation ceiling, in MiB.
    pub(crate) memory_total_mib: Option<u64>,
    pub(crate) limit_mib: Option<u64>,
    /// A qualified model, not one the settings accept as unqualified.
    pub(crate) qualified: bool,
}

/// The GPUs that full offload uses, in CUDA order.
#[derive(Clone)]
struct GpuSet {
    gpus: Vec<LaunchedGpu>,
    driver: String,
    /// Reads the host and every GPU of the set.
    read: GpuRead,
    /// Lists the GPUs the driver lists now, which a probe router checks
    /// the set against before it starts.
    list: GpuList,
}

/// A private two-slot measurement. The owner supplies the expected
/// production identity independently of the probe generation.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct DiagnosticPreset {
    pub worker: LinuxLayout,
    pub primary_digest: String,
    pub budget_digest: String,
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
impl DiagnosticPreset {
    // The primary key covers the model, split, driver and CUDA order.
    // It omits limits and accounting that do not affect the preset text.
    fn budget_digest(device: &GpuSet, pool: &load::PoolBudget) -> String {
        let cards: Vec<_> = device
            .gpus
            .iter()
            .map(|gpu| (&gpu.uuid, gpu.memory_total_mib, gpu.limit_mib))
            .collect();
        let allocation = (
            cards,
            pool.physical_tokens,
            &pool.context_bytes,
            &pool.free_mib,
            pool.reserve_mib,
            pool.host_bytes,
        );
        crate::capacity::digest(&[
            "llama-probe-budget-v1",
            &pool.worker.load_digest(),
            &serde_json::to_string(&allocation).expect("probe budget serializes"),
        ])
    }
}

/// Which router a staged generation runs.
enum Launch {
    /// The production router, under the engine lease of the generation's
    /// parent directory, `lease_directory`, which the caller took.
    Production {
        lease: File,
        lease_directory: PathBuf,
    },
    /// A capacity probe's router, under the engine lease the probe holds.
    Probe(ProbePreset),
}

impl GpuSet {
    /// The GPUs full offload uses: every used GPU of `reading`, the
    /// inventory the launch read for its saved choice, for production and
    /// probe routers alike. Without a reading the inventory could not be
    /// read.
    fn launched_on(reading: Option<&DetectedGpus>) -> Result<Self, LlamaError> {
        if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            return Err(LlamaError::UnsupportedPlatform);
        }
        let reading = reading.ok_or(LlamaError::GpuUnavailable)?;
        let gpu = Arc::new(gpu::NvidiaGpu::launched_on(reading)?);
        let (reader, lister) = (gpu.clone(), gpu.clone());
        Self::of(
            reading,
            gpu.driver().to_owned(),
            Arc::new(move |pid| reader.state(pid)),
            Arc::new(move || lister.listed()),
        )
    }

    /// The used GPUs of `reading` with the driver `driver`, whose first GPU
    /// `read` reads and whose driver `list` lists. The selection comes from
    /// the GPUs that same reading lists, so a production launch, which
    /// reads the inventory itself, launches only on listed GPUs; a probe
    /// router, which launches on the reading the probe took at its start,
    /// asks the driver again first.
    fn of(
        reading: &DetectedGpus,
        driver: String,
        read: GpuRead,
        list: GpuList,
    ) -> Result<Self, LlamaError> {
        let used = reading.selection.launched();
        if used.is_empty() {
            return Err(reading.selection.unusable_choice(&reading.choice).map_or(
                LlamaError::GpuUnavailable,
                LlamaError::ChosenGpusUnavailable,
            ));
        }
        let gpus = used
            .iter()
            .map(|gpu| LaunchedGpu {
                uuid: gpu.device.uuid.clone(),
                label: gpu.label(),
                memory_total_mib: gpu.device.memory_total_mib,
                limit_mib: reading
                    .choice
                    .limit_mib(&gpu.device.uuid, gpu.device.memory_total_mib),
                qualified: !gpu.unqualified,
            })
            .collect();
        Ok(Self {
            gpus,
            driver,
            read,
            list,
        })
    }

    /// The first GPU of the set that `listed`, the UUIDs the driver lists,
    /// leaves out.
    fn unlisted(&self, listed: &[String]) -> Option<&LaunchedGpu> {
        self.gpus.iter().find(|gpu| {
            !listed
                .iter()
                .any(|uuid| uuid.eq_ignore_ascii_case(&gpu.uuid))
        })
    }

    /// `CUDA_VISIBLE_DEVICES`: the UUIDs in CUDA order.
    fn visible_devices(&self) -> String {
        self.gpus
            .iter()
            .map(|gpu| gpu.uuid.as_str())
            .collect::<Vec<_>>()
            .join(",")
    }

    /// The GPUs as the split planner reads them, each with its total
    /// memory.
    fn split_devices(&self, estimate: SplitEstimate) -> Result<Vec<SplitDevice>, String> {
        split_devices(&self.gpus, estimate)
    }
}

/// `gpus` as a split plans them, each with its total memory.
fn split_devices(
    gpus: &[LaunchedGpu],
    estimate: SplitEstimate,
) -> Result<Vec<SplitDevice>, String> {
    gpus.iter()
        .map(|gpu| {
            Ok(SplitDevice {
                uuid: gpu.uuid.clone(),
                memory_total_mib: gpu.memory_total_mib.ok_or_else(|| {
                    format!(
                        "nvidia-smi does not report the total memory of {}",
                        gpu.label
                    )
                })?,
            }
            .with_limit_for(gpu.limit_mib, estimate))
        })
        .collect()
}

/// The GPUs a probe router loads on from `reading`, the inventory the probe
/// read at its start, in CUDA order: the probe's sampler watches each, and
/// whether each is a qualified model goes into the receipt's method.
pub(crate) fn probe_gpus(reading: Option<&DetectedGpus>) -> Result<Vec<LaunchedGpu>, LlamaError> {
    Ok(GpuSet::launched_on(reading)?.gpus)
}

/// The split a probe on `gpus` measures for the catalog model `entry` with
/// the tier files `files`: the plan its routers' presets carry, from each
/// GPU's total memory. `None` on one GPU.
pub(crate) fn probe_split(
    entry: &quip_models::catalog::CatalogEntry,
    files: quip_models::catalog::LinuxModelFiles,
    gpus: &[LaunchedGpu],
) -> Result<Option<crate::capacity::probe::ProbeSplit>, String> {
    if gpus.len() <= 1 {
        return Ok(None);
    }
    let layout = GpuLayout::for_tier(entry, files, &split_devices(gpus, SplitEstimate::single())?)?;
    let layer_layout = layout
        .layer_layout
        .ok_or("the installed weights pin no layer layout")?;
    Ok(Some(crate::capacity::probe::ProbeSplit {
        layout: layer_layout,
        counts: layout.counts.clone(),
        pipeline: layout.pipeline,
        devices: gpus
            .iter()
            .zip(&layout.blocks)
            .zip(&layout.loads)
            .map(|((gpu, blocks), load)| crate::capacity::probe::SplitGpu {
                uuid: gpu.uuid.clone(),
                label: gpu.label.clone(),
                memory_total_mib: gpu.memory_total_mib,
                blocks: blocks.clone(),
                load: *load,
            })
            .collect(),
    }))
}

mod staging;

/// Worker-specific VRAM record and placement checks for one router section.
struct PreparedModel {
    preset_digest: String,
    expected: placement::Expectation,
    split: Option<load::SplitLoad>,
    pool: Option<load::PoolBudget>,
}

/// A staged generation, ready to start.
struct Prepared {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    primary_digest: String,
    command: Command,
    api_key: String,
    /// The engine lease directory, which holds the VRAM records.
    lease_directory: PathBuf,
    /// Identifies the launch apart from its context size, for the VRAM
    /// records.
    preset_digest: String,
    /// A probe router's engine claim on its probe.
    probe_claim: Option<crate::engine::ProbeEngineClaim>,
    /// What each load must put where, as the preset divides the model
    /// among the GPUs, which the router's placement check judges its loads
    /// by; a launch without a GPU gets the one-GPU expectation.
    expected: placement::Expectation,
    /// What each GPU of a split holds, which sizes what a production load
    /// needs on it; `None` on one GPU or none.
    split: Option<load::SplitLoad>,
    pool: Option<load::PoolBudget>,
    /// Additional workers in the order supplied to `prepare_inventory`.
    others: Vec<PreparedModel>,
}

#[derive(Debug, thiserror::Error)]
pub enum LlamaError {
    #[error("managed llama.cpp requires native x86_64 Linux")]
    UnsupportedPlatform,
    #[error("{0}")]
    Invalid(&'static str),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("llama.cpp did not report its configured model without loading it")]
    InvalidStatus,
    #[error("llama.cpp did not respond to its local control request")]
    Unreachable,
    #[error("llama.cpp is still starting")]
    Starting,
    #[error("could not verify the managed llama.cpp listener")]
    ListenerUnverified,
    #[error("a previously managed llama.cpp router still holds the engine lease")]
    PreviousEngineAlive,
    #[error(
        "no supported RTX 4090 found (compute 8.9, at least 24,000 MiB, driver 570.124.06 or newer)"
    )]
    GpuUnavailable,
    /// The GPUs `capacity.gpus` lists cannot run the model, while the driver
    /// lists others: the text of
    /// [`GpuSelection::unusable_choice`](crate::capacity::host::GpuSelection::unusable_choice).
    #[error("{0}")]
    ChosenGpusUnavailable(String),
    #[error("{0}")]
    Admission(String),
    /// A GPU of a probe router's set, read at the probe's start, is no
    /// longer listed by the driver.
    #[error("{0} is no longer listed by the NVIDIA driver")]
    GpuNotListed(String),
    #[error("managed llama.cpp cannot split the model across {gpus} GPUs: {reason}")]
    Split { gpus: usize, reason: String },
    #[error("llama.cpp exited while starting")]
    StartupExit,
    #[error("timed out waiting for the managed llama.cpp router to start")]
    StartupTimeout,
    #[error("llama.cpp has admitted, queued, loading, or running work")]
    Busy,
    #[error("timed out waiting for the managed llama.cpp router to stop")]
    ShutdownTimeout,
    #[error("llama.cpp refused to load the model (HTTP {0})")]
    LoadRefused(u16),
    #[error("the capacity probe did not start llama.cpp: {0}")]
    GpuRefused(crate::capacity::probe::GpuRefusal),
}

pub struct LlamaEngine {
    // Only the primary owns peers. A view of a peer is never another group.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    peers: Vec<Self>,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    copy_lease: Option<Arc<copies::GroupLease>>,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    primary_digest: String,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) pending_pair: Option<Box<super::linux_managed::publication::Pending>>,
    pub(super) launched_on: Option<super::linux_managed::LaunchedGpus>,
    pub(crate) stores: BTreeMap<String, super::weight_removal::Serving>,
    gates: BTreeMap<String, Arc<LlamaGate>>,
    /// Snapshot for GPU rollback if removal changes the primary model.
    pub(in crate::engine) profiles: BTreeMap<String, (Option<String>, u64)>,
    child: Child,
    gate: Arc<LlamaGate>,
    control: Arc<Control>,
    model_id: String,
    endpoint: EndpointConfig,
    stopping: bool,
    idle: Vec<IdleTask>,
    /// Reads the router's memory reports for the placement check.
    reports: Vec<placement::SseTask>,
}

/// Aborting the controller also releases requests waiting on its unload.
struct IdleTask(tokio::task::JoinHandle<()>);

impl Drop for IdleTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub struct LlamaShutdownPermit {
    gate: Arc<LlamaGate>,
    _guards: Vec<OwnedRwLockWriteGuard<()>>,
}

struct LlamaGate {
    hardware: Option<quip_types::GenerationHardware>,
    slots: slots::Bindings,
    transition: Arc<RwLock<()>>,
    accepting: Arc<AtomicBool>,
    pid: u32,
    /// Confirms the listener still belongs to the owned router.
    owned: ListenerCheck,
    activity: Arc<idle::Activity>,
    loader: load::Loader,
}

impl InferenceGate for LlamaGate {
    fn hardware(&self) -> Option<quip_types::GenerationHardware> {
        self.hardware
    }

    fn model_load(&self) -> Option<quip_types::ModelLoad> {
        Some(self.activity.model_load())
    }

    fn acquire(&self) -> Result<Box<dyn Send>, String> {
        let guard = self
            .transition
            .clone()
            .try_read_owned()
            .map_err(|_| "llama.cpp is stopping".to_owned())?;
        if !self.accepting.load(Ordering::Acquire) || !(self.owned)() {
            return Err("the managed llama.cpp listener is unavailable".into());
        }
        let lease = self.activity.lease();
        // Ownership checks may block. If closure crossed the check,
        // discard this lease before returning it to the caller.
        if !self.accepting.load(Ordering::Acquire) {
            return Err("llama.cpp is stopping".into());
        }
        Ok(Box::new((guard, lease)))
    }

    fn check_dispatch(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            // Admission is checked against the GPU as it will be after an
            // in-progress idle unload has ended the model process.
            self.activity.settled().await;
            if !self.accepting.load(Ordering::Acquire) || !(self.owned)() {
                return Err("the managed llama.cpp listener is unavailable".into());
            }
            // The loader admits the dispatch against the GPU and waits while
            // it is busy. Token counts and generation both follow this check,
            // and the router never loads the model on its own, so no request
            // reaches a worker whose placement is unchecked.
            while let Err(error) = self
                .loader
                .ensure_loaded(&self.activity, self.slots.recoverable())
                .await
            {
                use load::LoadError;
                match &error {
                    LoadError::PoolReserve { worker, .. } => {
                        Box::pin(self.slots.confirm_pressure(self, *worker)).await;
                        if self.slots.recoverable()
                            && !self.slots.closed()
                            && self.accepting.load(Ordering::Acquire)
                            && (self.owned)()
                        {
                            // A sibling was busy or the reserve recovered. Repeat
                            // admission for this same unsent request.
                            continue;
                        }
                    }
                    LoadError::SmallerPool
                    | LoadError::Placement { .. }
                    | LoadError::Failed { .. }
                    | LoadError::Refused { .. }
                    | LoadError::Stalled { .. }
                    | LoadError::Timeout { .. } => self.slots.failed_check(),
                    // An unreadable router cannot grant the idle permit needed
                    // to replace a pool. Let the turn retry the status check.
                    LoadError::Unresponsive { .. } | LoadError::InvalidStatus { .. }
                        if self.slots.recoverable() =>
                    {
                        return Err(format!("{error}. {}", load::RECOVERY));
                    }
                    _ => {}
                }
                return Err(error.to_string());
            }
            if self.loader.fixed_count().is_some() {
                self.slots.after_load(self).await;
            }
            Ok(())
        })
    }
}

/// Authenticated control requests for one model, sent only after the
/// listener is confirmed to belong to the owned router.
#[derive(Clone)]
struct Router {
    control: Arc<Control>,
    model_id: String,
    /// Confirms the listener still belongs to the owned router before the
    /// API key is sent to it.
    owned: ListenerCheck,
}

impl Router {
    fn verify(&self) -> Result<(), LlamaError> {
        if (self.owned)() {
            Ok(())
        } else {
            Err(LlamaError::ListenerUnverified)
        }
    }

    async fn state(&self) -> Result<ModelState, LlamaError> {
        self.verify()?;
        self.control.model_state(&self.model_id).await
    }

    /// The worker reports its per-slot context in /props. The model list
    /// only exposes the training limit without the probe's memory flag.
    async fn full_slot(&self) -> Result<bool, LlamaError> {
        #[derive(Deserialize)]
        struct Properties {
            total_slots: u32,
            default_generation_settings: Generation,
        }
        #[derive(Deserialize)]
        struct Generation {
            n_ctx: u64,
        }
        self.verify()?;
        let bytes = self
            .control
            .get(&format!("/props?model={}&autoload=false", self.model_id))
            .await?;
        let props: Properties =
            serde_json::from_slice(&bytes).map_err(|_| LlamaError::InvalidStatus)?;
        Ok(props.total_slots == 1
            && props.default_generation_settings.n_ctx == quip_types::FULL_CONTEXT_TOKENS)
    }
}

impl LlamaEngine {
    /// All routers in placement order, including the primary.
    pub(super) fn copies(&self) -> impl Iterator<Item = &Self> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            std::iter::once(self).chain(&self.peers)
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        std::iter::once(self)
    }

    /// A managed router can outlive its original GPU settings. Every
    /// worker checks the saved limits immediately before a cold load.
    pub(super) fn guard_loads(&self, allowed: Arc<dyn Fn() -> bool + Send + Sync>) {
        for gate in self.copies().flat_map(|router| router.gates.values()) {
            assert!(gate.loader.load_allowed.set(allowed.clone()).is_ok());
        }
    }

    // The live slot ledger has no bound worker yet. Check the count used
    // to construct it along with the settings actually staged for it.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn matches_primary(&self, layout: LinuxLayout, digest: &str) -> bool {
        // The ordinary worker has no fixed pool, even on a split.
        let count = layout.sequences();
        let expected = (layout.layout == Layout::Fixed || count > 1).then_some(count);
        self.gate.loader.fixed_count() == expected
            && self.gate.loader.shared_pool() == layout.shared_pool().map(u64::from)
            && self.primary_digest == digest
    }

    pub async fn start(config: LlamaConfig) -> Result<Self, LlamaError> {
        let device = GpuSet::launched_on(config.gpu_reading.as_deref())?;
        Self::launch(config, Some(device)).await
    }

    async fn launch(config: LlamaConfig, device: Option<GpuSet>) -> Result<Self, LlamaError> {
        let store = super::weight_removal::Serving::acquire(
            config
                .weights
                .parent()
                .ok_or(LlamaError::Invalid("missing model directory"))?,
        )?;
        let stores = BTreeMap::from([(config.model_id.clone(), store)]);
        Self::launch_inventory(config, device, Vec::new(), stores, LinuxLayout::default()).await
    }

    pub(super) async fn start_inventory(
        config: LlamaConfig,
        others: Vec<LlamaConfig>,
        stores: BTreeMap<String, super::weight_removal::Serving>,
        worker: LinuxLayout,
    ) -> Result<Self, LlamaError> {
        let device = GpuSet::launched_on(config.gpu_reading.as_deref())?;
        Self::launch_inventory(config, Some(device), others, stores, worker).await
    }

    async fn launch_inventory(
        config: LlamaConfig,
        device: Option<GpuSet>,
        others: Vec<LlamaConfig>,
        stores: BTreeMap<String, super::weight_removal::Serving>,
        worker: LinuxLayout,
    ) -> Result<Self, LlamaError> {
        Self::launch_with_lease(config, device, others, stores, worker, None).await
    }

    async fn launch_with_lease(
        config: LlamaConfig,
        device: Option<GpuSet>,
        others: Vec<LlamaConfig>,
        stores: BTreeMap<String, super::weight_removal::Serving>,
        worker: LinuxLayout,
        lease: Option<(Launch, &mut Option<Box<Self>>)>,
    ) -> Result<Self, LlamaError> {
        if stores.len() != 1 + others.len()
            || std::iter::once(&config)
                .chain(&others)
                .any(|worker| !stores.contains_key(&worker.model_id))
        {
            return Err(LlamaError::Invalid("missing llama.cpp model lease"));
        }
        // Read each worker's file sizes before spawning anything. A 1M
        // model must pass its own host admission check, irrespective of
        // its position in the inventory or the other models' limits.
        let host_floors = std::iter::once(&config)
            .chain(&others)
            .map(|worker| worker.host_floor(device.as_ref()))
            .collect::<Result<Vec<_>, _>>()?;
        // A shared lease permits further launches. A failed startup must
        // return its entire process handle to that lease's owner.
        let (launch, failed) = lease.unzip();
        let Prepared {
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            primary_digest,
            command,
            api_key,
            lease_directory,
            preset_digest,
            expected,
            split,
            pool,
            others: prepared,
            ..
        } = match launch {
            Some(Launch::Probe(_)) => return Err(LlamaError::Invalid("invalid router lease")),
            Some(launch) => config.prepare_models(device.as_ref(), launch, &others, worker)?,
            None => {
                config
                    .prepare_inventory(device.as_ref(), &others, worker)
                    .await?
            }
        };
        let Spawned {
            child,
            pid,
            control,
            endpoint,
            owned,
        } = Spawned::with_stores(
            command,
            api_key,
            stores.values(),
            stores.keys().cloned().collect(),
        )?;
        // A shared shutdown lock fences every worker. Placement, movement
        // of the idle clock and memory measurements belong to one worker.
        let transition = Arc::new(RwLock::new(()));
        let accepting = Arc::new(AtomicBool::new(false));
        let mut gates = BTreeMap::new();
        let mut workers = Vec::new();
        let first = PreparedModel {
            preset_digest,
            expected,
            split,
            pool,
        };
        for ((worker, staged), host_floor) in std::iter::once((&config, first))
            .chain(others.iter().zip(prepared))
            .zip(host_floors)
        {
            let router = Router {
                control: control.clone(),
                model_id: worker.model_id.clone(),
                owned: owned.clone(),
            };
            let (offload, reports) = match device.as_ref() {
                Some(device) => {
                    let gpus = staged.expected.gpus();
                    let reports = placement::MemoryReports::for_gpus(gpus);
                    let offload = load::Offload {
                        placement: placement::PlacementCheck::expecting(
                            staged.expected,
                            reports.clone(),
                        )
                        .with_cache(worker.kv_cache),
                        gpu: device.read.clone(),
                        expected: vram::ExpectedVram::open(
                            &lease_directory,
                            staged.preset_digest,
                            worker.context_tokens,
                            gpus,
                        ),
                        estimate: worker.overhead.map(|overhead| VramModel {
                            weights_bytes: worker.placement.gpu_bytes,
                            projector_bytes: worker.placement.projector_bytes,
                            overhead,
                        }),
                        split: staged.split,
                    };
                    (Some(offload), Some(reports))
                }
                None => (None, None),
            };
            let loader = load::Loader::new(
                router.clone(),
                pid,
                worker.context_tokens,
                offload,
                load::LOAD_TIMING,
            )
            .with_pool(staged.pool)
            .with_health(worker.health.clone(), worker.allow_partial_offload)
            .with_host_floor(host_floor);
            let gate = Arc::new(LlamaGate {
                hardware: worker.hardware(device.as_ref()),
                slots: Default::default(),
                transition: transition.clone(),
                accepting: accepting.clone(),
                pid,
                owned: owned.clone(),
                activity: idle::Activity::new(),
                loader,
            });
            gates.insert(worker.model_id.clone(), gate.clone());
            workers.push((router, gate, reports));
        }
        let mut engine = Self {
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            peers: Vec::new(),
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            copy_lease: None,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            primary_digest,
            child,
            gate: gates[&config.model_id].clone(),
            gates,
            control,
            model_id: config.model_id.clone(),
            endpoint,
            stopping: false,
            idle: Vec::new(),
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            pending_pair: None,
            launched_on: None,
            stores,
            profiles: BTreeMap::new(),
            reports: Vec::new(),
        };
        let ready = timeout(STARTUP_TIMEOUT, engine.wait_for_ready())
            .await
            .unwrap_or(Err(LlamaError::StartupTimeout));
        if let Err(error) = ready {
            if let Some(failed) = failed {
                *failed = Some(Box::new(engine));
            } else {
                engine.terminate(true).await?;
            }
            return Err(error);
        }
        for (router, gate, reports) in workers {
            if let Some(reports) = reports {
                engine
                    .reports
                    .push(placement::watch_memory_reports(router.clone(), reports));
            }
            if config.idle_timeout_seconds > 0 {
                engine.idle.push(IdleTask(tokio::spawn(idle::run(
                    gate.activity.clone(),
                    transition.clone(),
                    router,
                    Duration::from_secs(u64::from(config.idle_timeout_seconds)),
                ))));
            }
        }
        accepting.store(true, Ordering::Release);
        Ok(engine)
    }

    async fn wait_for_ready(&mut self) -> Result<(), LlamaError> {
        let child = &mut self.child;
        wait_for_router(
            || Ok(child.try_wait()?.is_some()),
            &self.control,
            self.gate.pid,
            &self.model_id,
        )
        .await
    }

    pub fn endpoint_config(&self) -> Result<EndpointConfig, LlamaError> {
        Ok(self.endpoint.clone())
    }

    pub fn gate(&self) -> Arc<dyn InferenceGate> {
        self.gate.clone()
    }

    pub fn pid(&self) -> u32 {
        self.gate.pid
    }

    /// Why a dispatch is waiting for the GPU, while one is.
    pub fn gpu_wait(&self) -> Option<String> {
        self.copies()
            .flat_map(|router| router.gates.values())
            .find_map(|gate| gate.loader.wait_status())
    }

    fn close_gates(&self) {
        self.gate.accepting.store(false, Ordering::Release);
        for gate in self.gates.values() {
            gate.slots.close();
        }
    }

    // Call only after reaping our own router. Check every observed slot
    // worker separately in case it left the inherited process group.
    // Inconclusive checks keep the old charge for the next poll.
    fn reaped(&self) {
        self.close_gates();
        if let Ok(raw) = i32::try_from(self.gate.pid)
            && raw > 1
            && let Some(pid) = Pid::from_raw(raw)
            && rustix::process::test_kill_process_group(pid) == Err(rustix::io::Errno::SRCH)
            && self.gates.values().all(|gate| gate.slots.workers_gone())
        {
            for gate in self.gates.values() {
                gate.slots.confirm_exit();
            }
        }
    }

    /// Check a stopped generation without signalling any reaped group.
    pub(super) fn workers_exited(&self) -> bool {
        self.copies().all(|router| {
            router.reaped();
            router.gate.slots.exited.is_cancelled()
        })
    }

    /// A successful router wait can leave a GPU worker stuck in the
    /// driver even after a group kill. Never signal a reaped group again.
    /// Allow a short grace period for the kernel to finish normal exits.
    pub(super) async fn confirm_worker_exit(&self) -> Result<(), LlamaError> {
        timeout(Duration::from_secs(2), async {
            while !self.workers_exited() {
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .map_err(|_| LlamaError::Invalid(
            "The llama.cpp router stopped, but Quip could not confirm that all workers exited. Automatic loading is off. Check the GPU driver before running `quip engine start`."
        ))
    }

    pub async fn wait_for_exit(&mut self) -> Result<(), LlamaError> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if !self.peers.is_empty() {
            return self.wait_for_copy_exit().await;
        }
        let result = self.child.wait().await;
        self.close_gates();
        self.idle.clear();
        self.reports.clear();
        result?;
        self.reaped();
        Ok(())
    }

    pub(crate) async fn status(
        &mut self,
    ) -> Result<Option<quip_types::EngineActivity>, LlamaError> {
        let mut total = model_activity(ModelState::Unloaded, (0, 0));
        if !self.add_activity(&mut total).await? {
            return Ok(None);
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        for router in &mut self.peers {
            if !router.add_activity(&mut total).await? {
                return Ok(None);
            }
        }
        Ok(Some(total))
    }

    async fn add_activity(
        &mut self,
        total: &mut quip_types::EngineActivity,
    ) -> Result<bool, LlamaError> {
        if !self.running()? {
            return Ok(false);
        }
        if !self.control.owns_listener(self.gate.pid)? {
            return Err(LlamaError::ListenerUnverified);
        }
        for (id, state) in self.control.states(&self.model_id).await? {
            let requests = if state == ModelState::Loaded {
                if !(self.gate.owned)() {
                    return Err(LlamaError::ListenerUnverified);
                }
                self.control.requests(&id).await?
            } else {
                (0, 0)
            };
            let activity = model_activity(state, requests);
            total.loaded_models += activity.loaded_models;
            total.loading_models += activity.loading_models;
            total.sleeping_models += activity.sleeping_models;
            total.active_requests = total
                .active_requests
                .saturating_add(activity.active_requests);
            total.queued_requests = total
                .queued_requests
                .saturating_add(activity.queued_requests);
        }
        Ok(true)
    }

    pub(crate) async fn stop_owned(&mut self) -> Result<(), LlamaError> {
        self.terminate(true).await
    }

    pub async fn prepare_stop(&mut self) -> Result<LlamaShutdownPermit, LlamaError> {
        let guards = vec![self.prepare_router_stop().await?];
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let guards = {
            let mut guards = guards;
            for router in &mut self.peers {
                guards.push(router.prepare_router_stop().await?);
            }
            guards
        };
        Ok(LlamaShutdownPermit {
            gate: self.gate.clone(),
            _guards: guards,
        })
    }

    async fn prepare_router_stop(&mut self) -> Result<OwnedRwLockWriteGuard<()>, LlamaError> {
        let gate = self.gate.clone();
        // Let an idle unload finish instead of reporting it as busy work.
        for worker in self.gates.values() {
            worker.activity.settled().await;
        }
        let guard = gate
            .transition
            .clone()
            .try_write_owned()
            .map_err(|_| LlamaError::Busy)?;
        if self.running()? && !self.stopping {
            if !self.control.owns_listener(gate.pid)? {
                return Err(LlamaError::ListenerUnverified);
            }
            for (id, state) in self.control.states(&self.model_id).await? {
                match state {
                    ModelState::Unloaded | ModelState::Failed { .. } | ModelState::Sleeping => {}
                    ModelState::Loaded if self.control.requests(&id).await? == (0, 0) => {}
                    _ => return Err(LlamaError::Busy),
                }
            }
        }
        Ok(guard)
    }

    pub async fn stop_prepared(&mut self, permit: LlamaShutdownPermit) -> Result<(), LlamaError> {
        if !Arc::ptr_eq(&permit.gate, &self.gate) {
            return Err(LlamaError::Invalid(
                "shutdown permit belongs to another router",
            ));
        }
        self.terminate(false).await
    }

    pub async fn stop(&mut self, force: bool) -> Result<(), LlamaError> {
        let _permit = self.prepare_stop().await?;
        self.terminate(force).await
    }

    async fn terminate(&mut self, force: bool) -> Result<(), LlamaError> {
        for router in self.copies() {
            router.close_gates();
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            let mut result = self.terminate_router(force).await;
            for router in &mut self.peers {
                // Even a stop timeout must not strand the other processes.
                result = result.and(router.terminate_router(force).await);
            }
            if result.is_ok() {
                drop(self.copy_lease.take());
            }
            result
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        self.terminate_router(force).await
    }

    async fn terminate_router(&mut self, force: bool) -> Result<(), LlamaError> {
        // Stopping the router stops its model child, so idle release ends here.
        self.idle.clear();
        self.reports.clear();
        if !self.running()? {
            return Ok(());
        }
        // Holding the unreaped Child prevents its PID from being recycled.
        let pid = i32::try_from(self.gate.pid)
            .ok()
            .and_then(Pid::from_raw)
            .ok_or(LlamaError::Invalid("invalid llama.cpp process ID"))?;
        match kill_process(pid, Signal::TERM) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => {}
            Err(error) => return Err(io::Error::from(error).into()),
        }
        // A timed-out shutdown can leave the owned process alive after its
        // listener closes. A retry can still signal that child.
        self.stopping = true;
        self.close_gates();
        match timeout(STOP_TIMEOUT, self.child.wait()).await {
            Ok(result) => {
                result?;
                Ok(())
            }
            Err(_) if force => {
                // Workers inherit this router's freshly initialized process group.
                match kill_process_group(pid, Signal::KILL) {
                    Ok(()) | Err(rustix::io::Errno::SRCH) => {}
                    Err(error) => return Err(io::Error::from(error).into()),
                }
                timeout(STOP_TIMEOUT, self.child.wait())
                    .await
                    .map_err(|_| LlamaError::ShutdownTimeout)??;
                Ok(())
            }
            Err(_) => Err(LlamaError::ShutdownTimeout),
        }?;
        self.reaped();
        Ok(())
    }

    fn running(&mut self) -> Result<bool, LlamaError> {
        let running = self.child.try_wait()?.is_none();
        if !running {
            self.reaped();
        }
        Ok(running)
    }
}

impl Drop for LlamaEngine {
    fn drop(&mut self) {
        self.close_gates();
    }
}

/// A router process started on a reserved loopback port, not yet ready.
struct Spawned {
    child: Child,
    pid: u32,
    control: Arc<Control>,
    endpoint: EndpointConfig,
    /// Confirms the listener belongs to this router.
    owned: ListenerCheck,
}

impl Spawned {
    /// Start the staged `command` on a free loopback port. The router and
    /// its workers authenticate with `api_key`.
    fn start(command: Command, api_key: String, weights: &Path) -> Result<Self, LlamaError> {
        let store = super::weight_removal::Serving::acquire(
            weights
                .parent()
                .ok_or(LlamaError::Invalid("missing model directory"))?,
        )?;
        Self::with_stores(command, api_key, [&store], Vec::new())
    }

    fn with_stores<'a>(
        mut command: Command,
        api_key: String,
        stores: impl IntoIterator<Item = &'a super::weight_removal::Serving>,
        inventory: Vec<String>,
    ) -> Result<Self, LlamaError> {
        let reservation = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let address = match reservation.local_addr()? {
            std::net::SocketAddr::V4(address) => address,
            _ => return Err(LlamaError::Invalid("llama.cpp requires an IPv4 listener")),
        };
        let mut control = Control::new(address, api_key)?;
        let endpoint = control.endpoint()?;
        control.inventory = inventory;
        let control = Arc::new(control);
        command.arg("--port").arg(address.port().to_string());

        // Inherit exactly the locks used to verify the generation. A
        // second open of the same directory would block our own upgrade
        // to an exclusive lock when removing an idle model.
        drop(reservation);
        let child = super::weight_removal::Serving::spawn(&mut command, stores)?;
        let pid = child.id().ok_or(LlamaError::StartupExit)?;
        let owned: ListenerCheck = Arc::new(move || owns_listener(pid, address).unwrap_or(false));
        Ok(Self {
            child,
            pid,
            control,
            endpoint,
            owned,
        })
    }
}

/// Wait until the router with process ID `pid` owns its listener and
/// reports `model_id` unloaded. `exited` says whether the router has exited.
async fn wait_for_router(
    mut exited: impl FnMut() -> io::Result<bool>,
    control: &Control,
    pid: u32,
    model_id: &str,
) -> Result<(), LlamaError> {
    loop {
        if exited()? {
            return Err(LlamaError::StartupExit);
        }
        if control.owns_listener(pid)? {
            match control.states(model_id).await {
                Ok(states) if states.values().all(|state| *state == ModelState::Unloaded) => {
                    return Ok(());
                }
                Err(LlamaError::Starting | LlamaError::Unreachable) => {}
                Ok(_) => return Err(LlamaError::InvalidStatus),
                Err(error) => return Err(error),
            }
        }
        sleep(Duration::from_millis(100)).await;
    }
}

impl LlamaConfig {
    /// Price the exact primary section without creating links or starting a
    /// router. Return its digest, the required free MiB in CUDA order and
    /// the shared worker's host bytes above the ordinary memory floor.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn shared_fit(
        &self,
        worker: LinuxLayout,
    ) -> Result<(String, Vec<u64>, u64), LlamaError> {
        let device = GpuSet::launched_on(self.gpu_reading.as_deref())?;
        self.shared_fit_on(worker, &device)
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn shared_fit_on(
        &self,
        worker: LinuxLayout,
        device: &GpuSet,
    ) -> Result<(String, Vec<u64>, u64), LlamaError> {
        if worker.shared_pool().is_none() {
            return Err(LlamaError::Invalid("missing unified KV capacity"));
        }
        let (key, budget) = self.pool_fit_on(worker, device)?;
        Ok((key, budget.free_mib, budget.host_bytes))
    }

    /// Rehearse the private generation without taking the engine lease
    /// or inspecting free memory while the serving worker may be loaded.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn diagnostic_preset(
        &self,
        worker: LinuxLayout,
    ) -> Result<DiagnosticPreset, LlamaError> {
        let device = GpuSet::launched_on(self.gpu_reading.as_deref())?;
        let (primary_digest, budget) = self.pool_fit_on(worker, &device)?;
        if device
            .gpus
            .iter()
            .zip(&budget.free_mib)
            .any(|(gpu, need)| gpu.memory_total_mib.is_none_or(|total| *need > total))
        {
            return Err(LlamaError::Invalid("probe exceeds available GPU capacity"));
        }
        Ok(DiagnosticPreset {
            worker,
            primary_digest,
            budget_digest: DiagnosticPreset::budget_digest(&device, &budget),
        })
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn pool_fit_on(
        &self,
        worker: LinuxLayout,
        device: &GpuSet,
    ) -> Result<(String, load::PoolBudget), LlamaError> {
        let section = staging::Section::for_model(worker, true);
        let mut inventory = staging::Inventory::default();
        let staged = inventory.add_section(
            self,
            Some(device),
            &self.validated_worker_layout(Some(device), worker)?,
            section,
        )?;
        let key = primary_digest(
            worker,
            self.context_tokens,
            &staged.preset_digest,
            &inventory.primary_text(),
            &section.arguments(&ROUTER_ARGUMENTS),
        );
        let budget = staged
            .pool
            .ok_or(LlamaError::Invalid("missing worker budget"))?;
        if device.gpus.iter().zip(&budget.free_mib).any(|(gpu, need)| {
            gpu.limit_mib
                .is_some_and(|cap| *need > cap.saturating_add(budget.reserve_mib))
        }) {
            return Err(LlamaError::Invalid("worker exceeds a GPU budget"));
        }
        Ok((key, budget))
    }

    /// Stage the production router's generation under the engine lease of
    /// its parent directory. Production may have stopped for a probe that
    /// just ended, so taking the lease waits for that holder to let it go.
    async fn prepare(&self, device: Option<&GpuSet>) -> Result<Prepared, LlamaError> {
        self.prepare_as(device, self.production_launch().await?)
    }

    async fn prepare_inventory(
        &self,
        device: Option<&GpuSet>,
        others: &[LlamaConfig],
        worker: LinuxLayout,
    ) -> Result<Prepared, LlamaError> {
        if others.is_empty() && worker == LinuxLayout::default() {
            return self.prepare(device).await;
        }
        self.prepare_models(device, self.production_launch().await?, others, worker)
    }

    async fn production_launch(&self) -> Result<Launch, LlamaError> {
        let lease_directory = self.production_lease_directory()?;
        let lease = settled_engine_lease(&lease_directory).await?;
        Ok(Launch::Production {
            lease,
            lease_directory,
        })
    }

    /// [`Self::prepare`] for a synchronous test, blocking while it waits
    /// for the lease.
    #[cfg(test)]
    fn prepare_blocking(&self, device: Option<&GpuSet>) -> Result<Prepared, LlamaError> {
        let lease_directory = self.production_lease_directory()?;
        let lease = super::generations::settled_lease_blocking(
            || engine_lease(&lease_directory),
            |error| matches!(error, LlamaError::PreviousEngineAlive),
        )?;
        self.prepare_as(
            device,
            Launch::Production {
                lease,
                lease_directory,
            },
        )
    }

    /// The directory whose engine lease a production router takes: the
    /// parent of its generation directory.
    fn production_lease_directory(&self) -> Result<PathBuf, LlamaError> {
        if !self.working_directory.is_absolute() {
            return Err(LlamaError::Invalid("llama.cpp paths must be absolute"));
        }
        self.working_directory
            .canonicalize()?
            .parent()
            .map(Path::to_path_buf)
            .ok_or(LlamaError::Invalid(
                "llama.cpp needs a stable generation parent",
            ))
    }

    fn host_floor(&self, device: Option<&GpuSet>) -> Result<Option<u64>, LlamaError> {
        Ok(
            if device.is_some()
                && self.allow_partial_offload
                && u64::from(self.context_tokens) == quip_types::FULL_CONTEXT_TOKENS
            {
                let overhead = self
                    .overhead
                    .ok_or(LlamaError::Invalid("missing 1M memory estimate"))?;
                let projector = self.projector.as_ref().map(fs::metadata).transpose()?;
                let files = fs::metadata(&self.weights)?
                    .len()
                    .checked_add(projector.map_or(0, |file| file.len()))
                    .ok_or(LlamaError::Invalid("invalid 1M model file sizes"))?;
                Some(
                    crate::capacity::probe::measure::full_window_host_bytes(
                        files,
                        overhead.bytes(quip_types::FULL_CONTEXT_TOKENS),
                        device.is_some_and(|set| set.gpus.len() > 1),
                        cpu_projector_trial(&self.model_id, self.kv_cache),
                    )
                    .map_err(LlamaError::Invalid)?,
                )
            } else {
                None
            },
        )
    }

    /// Only a full-offload worker with a matching launch snapshot has a
    /// known device class. Each independent copy has its own GPU set.
    fn hardware(&self, device: Option<&GpuSet>) -> Option<quip_types::GenerationHardware> {
        let actual = &device?.gpus;
        let selected = self.gpu_reading.as_ref()?.selection.launched();
        if self.allow_partial_offload || actual.len() != selected.len() {
            return None;
        }
        let hardware = quip_types::GenerationHardware::rtx_4090(actual.len())?;
        for (index, (card, gpu)) in actual.iter().zip(selected).enumerate() {
            if !card.qualified
                || gpu.unqualified
                || gpu.device.name != "NVIDIA GeForce RTX 4090"
                || card.uuid != gpu.device.uuid
                || card.uuid.is_empty()
                || actual[..index].iter().any(|other| other.uuid == card.uuid)
            {
                return None;
            }
        }
        Some(hardware)
    }

    /// Where the router's worker puts the model, with or without a GPU.
    fn compute(&self, gpu: bool) -> Compute {
        Compute::of(gpu, self.allow_partial_offload)
    }

    /// How a launch on `device` divides the model among its GPUs.
    fn layout(&self, device: Option<&GpuSet>) -> Result<GpuLayout, LlamaError> {
        self.worker_layout(device, LinuxLayout::default())
    }

    fn worker_layout(
        &self,
        device: Option<&GpuSet>,
        worker: LinuxLayout,
    ) -> Result<GpuLayout, LlamaError> {
        let Some(set) = device.filter(|set| set.gpus.len() > 1) else {
            return Ok(GpuLayout::one());
        };
        let split = |reason| LlamaError::Split {
            gpus: set.gpus.len(),
            reason,
        };
        let estimate = staging::split_estimate(worker, self.overhead.as_ref()).map_err(split)?;
        GpuLayout::plan_for(
            &set.split_devices(estimate).map_err(split)?,
            self.layer_layout,
            self.placement.projector_bytes,
            self.overhead.as_ref(),
            self.model_limit,
            estimate,
        )
        .map_err(split)
    }

    fn prepare_as(&self, device: Option<&GpuSet>, launch: Launch) -> Result<Prepared, LlamaError> {
        self.prepare_models(device, launch, &[], LinuxLayout::default())
    }

    fn validated_layout(&self, device: Option<&GpuSet>) -> Result<GpuLayout, LlamaError> {
        self.validated_worker_layout(device, LinuxLayout::default())
    }

    fn validated_worker_layout(
        &self,
        device: Option<&GpuSet>,
        worker: LinuxLayout,
    ) -> Result<GpuLayout, LlamaError> {
        if self.model_id.is_empty()
            || self.model_id.len() > 96
            || !self
                .model_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            || self.context_tokens <= self.output_tokens
            || self.context_tokens > i32::MAX as u32
            || self.output_tokens == 0
            || self.idle_timeout_seconds > i32::MAX as u32
        {
            return Err(LlamaError::Invalid("invalid llama.cpp model profile"));
        }
        for path in [
            &self.executable,
            &self.library_directory,
            &self.weights,
            &self.working_directory,
        ]
        .into_iter()
        .chain(&self.projector)
        {
            if !path.is_absolute() {
                return Err(LlamaError::Invalid("llama.cpp paths must be absolute"));
            }
        }
        let layout = self.worker_layout(device, worker)?;
        if self.kv_cache == KvCache::Q8
            && (self.compute(device.is_some()) != Compute::PartialOffload
                || layout.gpus != 1
                || device.is_none_or(|set| set.gpus.iter().any(|gpu| !gpu.qualified))
                || u64::from(self.context_tokens) != quip_types::FULL_CONTEXT_TOKENS
                || self.output_tokens != quip_types::FULL_CONTEXT_OUTPUT
                || self.overhead != Some(crate::capacity::plan::QWEN4_B13085_OVERHEAD)
                || self.placement.gpu_bytes != 17_157_345_792
                || self.placement.projector_bytes != 899_263_424)
        {
            return Err(LlamaError::Invalid("unsupported q8_0 full-context profile"));
        }
        Ok(layout)
    }

    fn prepare_models(
        &self,
        device: Option<&GpuSet>,
        launch: Launch,
        others: &[LlamaConfig],
        worker: LinuxLayout,
    ) -> Result<Prepared, LlamaError> {
        if let Launch::Probe(preset) = &launch
            && preset.worker()? != worker
        {
            return Err(LlamaError::Invalid("probe worker differs from its preset"));
        }
        // One layout governs both the command line and every alias in
        // this router. Global overrides would also affect the companions.
        let primary = staging::Section::for_model(worker, true);
        let companion = staging::Section::for_model(worker, false);
        let mut inventory = staging::Inventory::new(self, others, &launch)?;
        let layout = self.validated_worker_layout(device, worker)?;
        let root = self.working_directory.canonicalize()?;
        private_directory(&root)?;
        if fs::read_dir(&root)?.next().is_some() {
            return Err(LlamaError::Invalid(
                "llama.cpp generation directory is not empty",
            ));
        }
        let libraries = self.library_directory.canonicalize()?;
        private_directory(&libraries)?;
        let executable = self.executable.canonicalize()?;
        if !executable.is_file() || !executable.starts_with(&libraries) {
            return Err(LlamaError::Invalid(
                "llama.cpp executable is outside its environment",
            ));
        }
        let PreparedModel {
            preset_digest,
            expected,
            split,
            pool,
        } = inventory.add_section(self, device, &layout, primary)?;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let primary_text = inventory.primary_text();
        let others = others
            .iter()
            .map(|model| {
                inventory.add_section(model, device, &model.validated_layout(device)?, companion)
            })
            .collect::<Result<_, LlamaError>>()?;
        let generation_parent = root.parent().ok_or(LlamaError::Invalid(
            "llama.cpp needs a stable generation parent",
        ))?;
        let mut router_arguments = primary.arguments(&ROUTER_ARGUMENTS);
        // Preserve the ordinary probe's identity. A dedicated worker
        // must match production before adding the router-only margin.
        if matches!(launch, Launch::Probe(_)) && worker == LinuxLayout::default() {
            router_arguments.extend(probe::ROUTER_ARGUMENTS);
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let primary_digest = primary_digest(
            worker,
            self.context_tokens,
            &preset_digest,
            &primary_text,
            &router_arguments,
        );
        let (lease, lease_directory, probe_claim) = match launch {
            Launch::Production {
                lease,
                lease_directory,
            } => {
                if generation_parent != lease_directory {
                    return Err(LlamaError::Invalid(
                        "a llama.cpp generation belongs in its engine lease directory",
                    ));
                }
                (lease, lease_directory, None)
            }
            Launch::Probe(preset) => {
                if generation_parent != preset.directory {
                    return Err(LlamaError::Invalid(
                        "a llama.cpp probe generation belongs in its probe directory",
                    ));
                }
                #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                if let Some(target) = preset.diagnostic {
                    if primary_digest != target.primary_digest {
                        return Err(LlamaError::Invalid("probe primary digest changed"));
                    }
                    if device.zip(pool.as_ref()).is_none_or(|(device, pool)| {
                        DiagnosticPreset::budget_digest(device, pool) != target.budget_digest
                    }) {
                        return Err(LlamaError::Invalid("probe allocation changed"));
                    }
                    router_arguments.extend(probe::ROUTER_ARGUMENTS);
                }
                (preset.lease, preset.lease_directory, Some(preset.claim))
            }
        };

        let visible = device.map(GpuSet::visible_devices);
        let mut entropy = [0_u8; 32];
        File::open("/dev/urandom")?.read_exact(&mut entropy)?;
        let key: String = entropy.iter().map(|byte| format!("{byte:02x}")).collect();
        inventory.write(&root, &key)?;
        let mut command = Command::new(executable);
        // The router strips API-key options from child presets. The private key
        // file environment variable survives spawning and authenticates both.
        // Without autoload only the dispatch check's explicit load starts a
        // worker, so a request after a worker exits is refused instead of
        // loading a model whose placement nobody checked.
        command
            .args(&router_arguments)
            .current_dir(&root)
            .env_clear()
            .env("HOME", &root)
            .env("PATH", "/usr/bin:/bin")
            .env("LLAMA_CACHE", root.join("cache"))
            .env("LD_LIBRARY_PATH", libraries)
            .env("LLAMA_ARG_API_KEY_FILE", root.join("api-key"))
            .env("CUDA_VISIBLE_DEVICES", visible.as_deref().unwrap_or(""))
            .stdin(Stdio::from(lease))
            // Worker errors can echo a chat payload. Ephemeral sessions share this router.
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true);
        Ok(Prepared {
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            primary_digest,
            command,
            api_key: key,
            lease_directory,
            preset_digest,
            probe_claim,
            expected,
            split,
            pool,
            others,
        })
    }
}

#[cfg(test)]
impl LlamaConfig {
    /// Rehearse the exact independent slot before starting either router.
    /// Keep the measured preset, file lengths and load floor on the same
    /// staging path as a real launch. No links, process or settings writes.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn independent_minimum_mib(&self, expected: &str) -> Result<u64, LlamaError> {
        let device = GpuSet::launched_on(self.gpu_reading.as_deref())?;
        let [card] = device.gpus.as_slice() else {
            return Err(LlamaError::GpuUnavailable);
        };
        let worker = LinuxLayout::new(1, Layout::Fixed, KvCache::F16)
            .map_err(|_| LlamaError::Invalid("invalid independent worker layout"))?;
        let section = staging::Section::for_model(worker, true);
        let mut inventory = staging::Inventory::default();
        let prepared = inventory.add_section(
            self,
            Some(&device),
            &self.validated_layout(Some(&device))?,
            section,
        )?;
        let key = primary_digest(
            worker,
            self.context_tokens,
            &prepared.preset_digest,
            &inventory.primary_text(),
            &section.arguments(&ROUTER_ARGUMENTS),
        );
        let budget = prepared
            .pool
            .ok_or(LlamaError::Invalid("missing independent GPU budget"))?;
        let [need] = budget.free_mib.as_slice() else {
            return Err(LlamaError::GpuUnavailable);
        };
        // The driver already deducts other GPU usage from free memory.
        // The reserve counts against free memory only, never the user cap.
        if key != expected
            || card
                .limit_mib
                .is_some_and(|limit| *need > limit.saturating_add(budget.reserve_mib))
        {
            return Err(LlamaError::Invalid(
                "independent worker preset or GPU budget changed",
            ));
        }
        Ok(*need)
    }

    /// Stage this generation for a CPU router without starting it, and
    /// return its preset.
    pub(crate) fn staged_preset(&self) -> String {
        drop(self.prepare_blocking(None).unwrap());
        fs::read_to_string(self.working_directory.join("models.ini")).unwrap()
    }

    /// Stage this generation on the used GPUs of its reading without
    /// starting it: its preset, its `CUDA_VISIBLE_DEVICES` and the capacity
    /// digest of that preset.
    pub(crate) fn staged_on_gpus(&self) -> Result<(String, String, String), LlamaError> {
        let reading = self
            .gpu_reading
            .as_deref()
            .ok_or(LlamaError::GpuUnavailable)?;
        let set = GpuSet::of(
            reading,
            "595.91.07".into(),
            Arc::new(|_| Err("no GPU in this test".into())),
            Arc::new(|| Err("no GPU in this test".into())),
        )?;
        let Prepared {
            command, expected, ..
        } = self.prepare_blocking(Some(&set))?;
        let visible = command
            .as_std()
            .get_envs()
            .find(|(name, _)| *name == "CUDA_VISIBLE_DEVICES")
            .and_then(|(_, value)| value?.to_str().map(str::to_owned))
            .unwrap_or_default();
        let preset = fs::read_to_string(self.working_directory.join("models.ini"))?;
        let digest = capacity_digest(&preset, self.placement, expected.gpus());
        Ok((preset, visible, digest))
    }
}

/// The router preset's sections: the model and its files, the context and
/// output limits, and the runtime and placement keys.
struct PresetText {
    model: String,
    limits: String,
    runtime: String,
}

// An unrecognized legacy model keeps the original vision requirement.
fn needs_projector(id: &str) -> bool {
    quip_models::catalog::catalog_entry(id)
        .is_none_or(|entry| entry.mac_profile.capabilities.supports_images)
}

impl PresetText {
    fn model_section(model_id: &str, weights: &str, weight_name: &str, projector: &str) -> String {
        let mut section = format!("[{model_id}]\nmodel = {weights}/{weight_name}\n");
        if needs_projector(model_id) {
            section.push_str(&format!("mmproj = {projector}\n"));
        }
        section
    }

    fn new(
        model_id: &str,
        weight_name: &str,
        context: u32,
        output: u32,
        compute: Compute,
        layout: &GpuLayout,
    ) -> Self {
        let compute = compute.keys(layout, context);
        // Sleep keeps the child process and its CUDA context resident. Quip's
        // idle controller unloads the model through the router instead.
        let section = Self::model_section(model_id, "weights", weight_name, "projector.gguf");
        Self {
            model: format!("version = 1\n{section}"),
            limits: format!("ctx-size = {context}\npredict = {output}\n"),
            runtime: format!(
                "sleep-idle-seconds = -1\nlazy-mode = auto\nspec-type = none\n{compute}"
            ),
        }
    }

    fn text(&self) -> String {
        format!("{}{}{}", self.model, self.limits, self.runtime)
    }
}

/// A digest of the launch settings that change what a GPU worker allocates,
/// for the capacity profile's backend revision: the preset without
/// `ctx-size` and `predict`, which the capacity receipt decides, the router's
/// arguments, the per-image token limit, where full offload puts the
/// installed tier's weights and projector, and the placement rules that judge
/// a load full. `files` are that tier's files, and `layout` divides them
/// among the launch's GPUs, so the device list, the split and the pipeline
/// override are in the preset text. The placement keys are always full
/// offload's: every probe measures the ceiling with them, whatever
/// `allow_partial_offload` says, so a receipt holds the same measurement
/// under either setting and stays valid when it changes.
pub(crate) fn capacity_preset_digest(
    model_id: &str,
    files: quip_models::catalog::LinuxModelFiles,
    layout: &GpuLayout,
    worker: LinuxLayout,
) -> String {
    // The limits are placeholders; the digest leaves them out.
    let section = staging::Section::for_model(worker, true);
    let mut preset = PresetText::new(
        model_id,
        files.weights,
        32_768,
        1_024,
        Compute::FullOffload,
        layout,
    );
    preset.runtime.push_str(&section.keys());
    capacity_digest_for(
        model_id,
        &preset.text(),
        WeightPlacement::full_offload(files.weights_bytes, files.projector_bytes),
        layout.gpus,
        section,
    )
}

#[cfg(test)]
fn capacity_digest(preset: &str, placement: WeightPlacement, gpus: usize) -> String {
    let model_id = preset
        .lines()
        .find_map(|line| line.strip_prefix('[')?.strip_suffix(']'))
        .expect("model section");
    capacity_digest_for(
        model_id,
        preset,
        placement,
        gpus,
        staging::Section::default(),
    )
}

/// [`capacity_preset_digest`] of the preset text `preset` on `gpus` GPUs,
/// whose loads are judged by the placement rules of one GPU or of a split.
fn capacity_digest_for(
    model_id: &str,
    preset: &str,
    placement: WeightPlacement,
    gpus: usize,
    section: staging::Section,
) -> String {
    let keys: Vec<&str> = preset
        .lines()
        .filter(|line| {
            let key = line.split('=').next().unwrap_or_default().trim();
            !matches!(key, "ctx-size" | "predict")
        })
        .collect();
    let placement_key = format!(
        "{} {} {}",
        placement.gpu_bytes, placement.host_bytes, placement.projector_bytes
    );
    let images = if placement.projector_bytes == 0 {
        0
    } else {
        quip_models::ProviderProfile::managed_llama_cpp(model_id)
            .image_tokens
            .unknown_image_tokens()
    }
    .to_string();
    crate::capacity::digest(&[
        "quip-llama-capacity-preset-v1",
        &keys.join("\n"),
        &section.arguments(&ROUTER_ARGUMENTS).join(" "),
        &images,
        &placement_key,
        &if gpus > 1 {
            placement::rules_identity_multi()
        } else {
            placement::rules_identity()
        },
    ])
}

/// The VRAM key covers the worker allocation, including the physical
/// size of any unified pool. Per-chat context is tracked separately.
struct PresetKey<'a> {
    backend: &'a str,
    /// The GPUs' UUIDs joined with `,` in CUDA order, which is one UUID on
    /// one GPU, and the driver version; `None` for the CPU profile.
    device: Option<(&'a str, &'a str)>,
    /// The preset's model section, which names the weights file.
    model: &'a str,
    /// The preset's placement and runtime keys.
    runtime: &'a str,
    section: staging::Section,
    router_arguments: &'a [&'a str],
    /// Where full offload puts the pinned weights and projector.
    placement: WeightPlacement,
    /// The weights and projector files by name and length, so a record never
    /// outlives a file replaced under the same name.
    weights: (&'a str, u64),
    projector: Option<(&'a str, u64)>,
}

impl PresetKey<'_> {
    fn digest(&self) -> String {
        let placement = format!(
            "{} {} {}",
            self.placement.gpu_bytes, self.placement.host_bytes, self.placement.projector_bytes
        );
        let files = std::iter::once(self.weights)
            .chain(self.projector)
            .map(|(name, length)| format!("{name} {length}"))
            .collect::<Vec<_>>()
            .join("\n");
        self.section.allocation_key(vram::digest(&[
            "quip-llama-preset-v2",
            self.backend,
            self.device.map_or("cpu", |(uuid, _)| uuid),
            self.device.map_or("", |(_, driver)| driver),
            self.model,
            &format!("{}{}", self.runtime, self.section.keys()),
            &self.section.arguments(self.router_arguments).join(" "),
            &placement,
            &files,
        ]))
    }
}

/// The worker key binds the backend, ordered devices and driver, file
/// names and lengths, and placement. The exact preset text also commits
/// to the total pool and output, including the per-chat prediction cap.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn primary_digest(
    worker: LinuxLayout,
    window: u32,
    key: &str,
    text: &str,
    arguments: &[&str],
) -> String {
    crate::capacity::digest(&[
        "llama-primary-v1",
        &worker.load_digest(),
        &window.to_string(),
        key,
        text,
        &arguments.join("\0"),
    ])
}

/// Derive this from the pinned catalog and reviewed GPU set. The staged
/// worker derives its key from the files and devices it actually uses.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) fn reviewed_primary_digest(
    model_id: &str,
    files: quip_models::catalog::LinuxModelFiles,
    layout: &GpuLayout,
    worker: LinuxLayout,
    (window, output): (u32, u32),
    devices: &[String],
    driver: &str,
) -> Option<String> {
    let section = staging::Section::for_model(worker, true);
    let mut preset = PresetText::new(
        model_id,
        files.weights,
        worker
            .shared_pool()
            .or_else(|| window.checked_mul(u32::from(worker.sequences())))?,
        output,
        Compute::FullOffload,
        layout,
    );
    let key = PresetKey {
        backend: &super::linux_provision::environment_identity(),
        device: Some((&devices.join(","), driver)),
        model: &preset.model,
        runtime: &preset.runtime,
        section,
        router_arguments: &ROUTER_ARGUMENTS,
        placement: WeightPlacement::full_offload(files.weights_bytes, files.projector_bytes),
        weights: (files.weights, files.weights_bytes.size),
        projector: files
            .projector
            .map(|path| (path, files.projector_bytes.size)),
    }
    .digest();
    preset.runtime.push_str(&section.keys());
    Some(primary_digest(
        worker,
        window,
        &key,
        &preset.text(),
        &section.arguments(&ROUTER_ARGUMENTS),
    ))
}

/// Router options before `--port`.
const ROUTER_ARGUMENTS: [&str; 14] = [
    "--host",
    "127.0.0.1",
    "--models-preset",
    "models.ini",
    "--no-models-autoload",
    "--models-max",
    "1",
    "--parallel",
    "1",
    "--metrics",
    "--offline",
    "--no-webui",
    "--cache-ram",
    "0",
];

fn private_directory(path: &Path) -> Result<(), LlamaError> {
    let meta = path.metadata()?;
    if !meta.is_dir() || meta.uid() != geteuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(LlamaError::Invalid(
            "llama.cpp directories must be owner-only",
        ));
    }
    Ok(())
}

fn private_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
}

/// [`engine_lease`], waiting for a holder that has stopped to let it go.
pub(super) async fn settled_engine_lease(parent: &Path) -> Result<File, LlamaError> {
    super::generations::settled_lease(
        || engine_lease(parent),
        |error| matches!(error, LlamaError::PreviousEngineAlive),
    )
    .await
}

pub(super) fn engine_lease(parent: &Path) -> Result<File, LlamaError> {
    private_directory(parent)?;
    let lease = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(parent.join("engine.lock"))?;
    let meta = lease.metadata()?;
    if !meta.is_file() || meta.uid() != geteuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(LlamaError::Invalid(
            "llama.cpp engine lease must be owner-only",
        ));
    }
    match FileExt::try_lock_exclusive(&lease) {
        Ok(()) => Ok(lease),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            Err(LlamaError::PreviousEngineAlive)
        }
        Err(error) => Err(error.into()),
    }
}

struct Control {
    // Empty only for standalone and probe routers, where the requested
    // model must be the sole result.
    inventory: Vec<String>,
    client: Client,
    address: SocketAddrV4,
    api_key: String,
}

impl Control {
    fn endpoint(&self) -> Result<EndpointConfig, LlamaError> {
        let address = self.address;
        Ok(
            EndpointConfig::new(&format!("http://{address}/v1/chat/completions"))
                .map_err(|_| LlamaError::Invalid("invalid llama.cpp endpoint"))?
                .with_tokenizer_endpoint(&format!(
                    "http://{address}/v1/chat/completions/input_tokens"
                ))
                .map_err(|_| LlamaError::Invalid("invalid llama.cpp tokenizer endpoint"))?
                .with_api_key(&self.api_key),
        )
    }

    fn new(address: SocketAddrV4, api_key: String) -> Result<Self, LlamaError> {
        let client = Client::builder()
            .timeout(CONTROL_TIMEOUT)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| LlamaError::Unreachable)?;
        Ok(Self {
            client,
            address,
            api_key,
            inventory: Vec::new(),
        })
    }

    async fn load(&self, model_id: &str) -> Result<load::LoadRequest, LlamaError> {
        self.load_with_timeout(model_id, CONTROL_TIMEOUT).await
    }

    async fn load_with_timeout(
        &self,
        model_id: &str,
        timeout: Duration,
    ) -> Result<load::LoadRequest, LlamaError> {
        let response = self
            .client
            .post(format!("http://{}/models/load", self.address))
            .timeout(timeout)
            .bearer_auth(&self.api_key)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(serde_json::json!({ "model": model_id }).to_string())
            .send()
            .await
            .map_err(|_| LlamaError::Unreachable)?;
        match response.status() {
            StatusCode::OK => Ok(load::LoadRequest::Started),
            // The router refuses a load for a model that is loading or loaded.
            // The caller reads the model state again.
            StatusCode::BAD_REQUEST => Ok(load::LoadRequest::AlreadyRunning),
            StatusCode::SERVICE_UNAVAILABLE => Err(LlamaError::Starting),
            status => Err(LlamaError::LoadRefused(status.as_u16())),
        }
    }

    async fn unload(&self, model_id: &str) -> Result<(), LlamaError> {
        let response = self
            .client
            .post(format!("http://{}/models/unload", self.address))
            .bearer_auth(&self.api_key)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(serde_json::json!({ "model": model_id }).to_string())
            .send()
            .await
            .map_err(|_| LlamaError::Unreachable)?;
        match response.status() {
            StatusCode::OK => Ok(()),
            // The router rejects an unload for a model that is not running.
            // The caller reads the model state again in either case.
            StatusCode::BAD_REQUEST => Ok(()),
            StatusCode::SERVICE_UNAVAILABLE => Err(LlamaError::Starting),
            _ => Err(LlamaError::InvalidStatus),
        }
    }

    async fn get(&self, route: &str) -> Result<Vec<u8>, LlamaError> {
        let mut response = self
            .client
            .get(format!("http://{}{route}", self.address))
            .bearer_auth(&self.api_key)
            .send()
            .await
            .map_err(|_| LlamaError::Unreachable)?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::SERVICE_UNAVAILABLE => return Err(LlamaError::Starting),
            _ => return Err(LlamaError::InvalidStatus),
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| LlamaError::Unreachable)?
        {
            if bytes.len().saturating_add(chunk.len()) > MAX_STATUS_BYTES {
                return Err(LlamaError::InvalidStatus);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    fn owns_listener(&self, pid: u32) -> Result<bool, LlamaError> {
        owns_listener(pid, self.address).map_err(|_| LlamaError::ListenerUnverified)
    }

    async fn model_state(&self, model_id: &str) -> Result<ModelState, LlamaError> {
        self.states(model_id)
            .await?
            .remove(model_id)
            .ok_or(LlamaError::InvalidStatus)
    }

    async fn states(&self, primary: &str) -> Result<BTreeMap<String, ModelState>, LlamaError> {
        let bytes = self.get("/v1/models").await?;
        if self.inventory.is_empty() {
            model_states(&bytes, &[primary])
        } else {
            model_states(&bytes, &self.inventory)
        }
    }

    async fn requests(&self, model_id: &str) -> Result<(u64, u64), LlamaError> {
        let metrics = self.metrics(model_id).await?;
        Ok((metrics.processing, metrics.deferred))
    }

    async fn metrics(&self, model_id: &str) -> Result<Metrics, LlamaError> {
        // Metrics do not wake a sleeping worker. The autoload override
        // also prevents a teardown check from starting a missing worker.
        let bytes = self
            .get(&format!("/metrics?model={model_id}&autoload=false"))
            .await?;
        parse_metrics(&bytes)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModelState {
    Unloaded,
    Loading,
    Loaded,
    Sleeping,
    /// Unloaded because the model's worker exited with this nonzero code
    /// while it loaded, for example when a CUDA allocation failed with full
    /// GPU offload. The next load request starts a new worker.
    Failed {
        exit_code: i32,
    },
}

/// Sleeping, unloaded and failed models hold no weights. Only a sleeping
/// model keeps its server process, CUDA context and part of its VRAM.
fn model_activity(state: ModelState, requests: (u64, u64)) -> quip_types::EngineActivity {
    quip_types::EngineActivity {
        loaded_models: u32::from(state == ModelState::Loaded),
        loading_models: u32::from(state == ModelState::Loading),
        sleeping_models: u32::from(state == ModelState::Sleeping),
        active_requests: requests.0,
        queued_requests: requests.1,
    }
}

#[cfg(test)]
fn model_state(bytes: &[u8], model_id: &str) -> Result<ModelState, LlamaError> {
    model_states(bytes, &[model_id])?
        .remove(model_id)
        .ok_or(LlamaError::InvalidStatus)
}

/// A router may reorder its rows. Every staged section must appear once,
/// and at most one worker may be resident, even during a switch.
fn model_states(
    bytes: &[u8],
    expected: &[impl AsRef<str>],
) -> Result<BTreeMap<String, ModelState>, LlamaError> {
    #[derive(Deserialize)]
    struct Models {
        data: Vec<Model>,
    }
    #[derive(Deserialize)]
    struct Model {
        id: String,
        status: Status,
    }
    #[derive(Deserialize)]
    struct Status {
        value: Value,
        // The router adds both fields when a worker exited during its load.
        #[serde(default)]
        failed: bool,
        #[serde(default)]
        exit_code: Option<i32>,
    }
    #[derive(Clone, Copy, Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum Value {
        Unloaded,
        Loading,
        Loaded,
        Sleeping,
    }

    let models: Models = serde_json::from_slice(bytes).map_err(|_| LlamaError::InvalidStatus)?;
    if models.data.len() != expected.len() || expected.is_empty() {
        return Err(LlamaError::InvalidStatus);
    }
    let mut states = BTreeMap::new();
    let mut resident = false;
    for Model { id, status } in models.data {
        let state = match (status.value, status.failed, status.exit_code) {
            (Value::Unloaded, true, Some(exit_code)) if exit_code != 0 => {
                ModelState::Failed { exit_code }
            }
            (_, true, _) => return Err(LlamaError::InvalidStatus),
            (Value::Unloaded, false, _) => ModelState::Unloaded,
            (Value::Loading, false, _) => ModelState::Loading,
            (Value::Loaded, false, _) => ModelState::Loaded,
            (Value::Sleeping, false, _) => ModelState::Sleeping,
        };
        if !matches!(state, ModelState::Unloaded | ModelState::Failed { .. })
            && std::mem::replace(&mut resident, true)
        {
            return Err(LlamaError::InvalidStatus);
        }
        if states.insert(id, state).is_some() {
            return Err(LlamaError::InvalidStatus);
        }
    }
    if expected.iter().any(|id| !states.contains_key(id.as_ref())) {
        return Err(LlamaError::InvalidStatus);
    }
    Ok(states)
}

/// The worker metrics Quip reads from the router.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Metrics {
    processing: u64,
    deferred: u64,
    /// `None` when the worker does not report both token counters.
    work: Option<WorkCounters>,
}

/// The worker's running totals of its work. Requests sent to the router
/// directly advance them too.
///
/// The pinned server prints each total as a `double` with six significant
/// digits, so once a token total reaches a million a small request may leave
/// its printed value unchanged. The time totals keep millisecond resolution
/// until about 1,000 seconds of prompt processing or generation, and 10 ms
/// until 10,000, so any request still advances one of them in practice.
#[derive(Clone, Copy, Debug, PartialEq)]
struct WorkCounters {
    prompt_tokens: f64,
    predicted_tokens: f64,
    /// Seconds spent on prompts and on generation, and `llama_decode()`
    /// calls, when the worker reports them.
    prompt_seconds: Option<f64>,
    predicted_seconds: Option<f64>,
    decodes: Option<f64>,
}

fn parse_metrics(bytes: &[u8]) -> Result<Metrics, LlamaError> {
    let metrics = std::str::from_utf8(bytes).map_err(|_| LlamaError::InvalidStatus)?;
    let mut processing = None;
    let mut queued = None;
    let mut counters = [Counter::Missing; 5];
    for line in metrics.lines() {
        let Some((name, value)) = line.split_once(' ') else {
            continue;
        };
        let counter = match name {
            "llamacpp:prompt_tokens_total" => Some(0),
            "llamacpp:tokens_predicted_total" => Some(1),
            "llamacpp:prompt_seconds_total" => Some(2),
            "llamacpp:tokens_predicted_seconds_total" => Some(3),
            "llamacpp:n_decode_total" => Some(4),
            _ => None,
        };
        if let Some(counter) = counter {
            counters[counter].read(value);
            continue;
        }
        let target = match name {
            "llamacpp:requests_processing" => &mut processing,
            "llamacpp:requests_deferred" => &mut queued,
            _ => continue,
        };
        let value: u64 = value
            .trim()
            .parse()
            .map_err(|_| LlamaError::InvalidStatus)?;
        if target.replace(value).is_some() {
            return Err(LlamaError::InvalidStatus);
        }
    }
    match (processing, queued) {
        (Some(processing), Some(deferred)) => Ok(Metrics {
            processing,
            deferred,
            work: match counters {
                [
                    Counter::Value(prompt_tokens),
                    Counter::Value(predicted_tokens),
                    prompt_seconds,
                    predicted_seconds,
                    decodes,
                ] => Some(WorkCounters {
                    prompt_tokens,
                    predicted_tokens,
                    prompt_seconds: prompt_seconds.value(),
                    predicted_seconds: predicted_seconds.value(),
                    decodes: decodes.value(),
                }),
                _ => None,
            },
        }),
        _ => Err(LlamaError::InvalidStatus),
    }
}

/// A token counter line. The pinned server prints counters as `double`
/// values, so totals from a million up arrive in exponent notation.
#[derive(Clone, Copy)]
enum Counter {
    Missing,
    Value(f64),
    /// Repeated or not a finite, non-negative number.
    Invalid,
}

impl Counter {
    fn read(&mut self, value: &str) {
        *self = match (*self, value.trim().parse::<f64>()) {
            (Self::Missing, Ok(value)) if value.is_finite() && value >= 0.0 => Self::Value(value),
            _ => Self::Invalid,
        };
    }

    fn value(self) -> Option<f64> {
        match self {
            Self::Value(value) => Some(value),
            Self::Missing | Self::Invalid => None,
        }
    }
}

#[cfg(target_os = "linux")]
fn owns_listener(pid: u32, address: SocketAddrV4) -> io::Result<bool> {
    let proc = PathBuf::from(format!("/proc/{pid}"));
    let sockets = fs::read_to_string(proc.join("net/tcp"))?;
    let loopback = u32::from_ne_bytes(address.ip().octets());
    let local = format!("{loopback:08X}:{:04X}", address.port());
    let inodes: Vec<_> = sockets
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            if fields.get(1) == Some(&local.as_str()) && fields.get(3) == Some(&"0A") {
                fields.get(9).map(|inode| format!("socket:[{inode}]"))
            } else {
                None
            }
        })
        .collect();
    if inodes.len() != 1 {
        return Ok(false);
    }
    for entry in fs::read_dir(proc.join("fd"))? {
        match fs::read_link(entry?.path()) {
            Ok(path) if path.as_os_str() == inodes[0].as_str() => return Ok(true),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

#[cfg(not(target_os = "linux"))]
fn owns_listener(_pid: u32, _address: SocketAddrV4) -> io::Result<bool> {
    Ok(false)
}
