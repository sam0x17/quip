//! Bind the provisioned server and the verified GGUF pair to daemon execution.
use super::{
    generations::{self, ProbeGenerations},
    linux_provision::{self, ENVIRONMENTS},
    llama::{
        self, LlamaConfig, LlamaEngine, LlamaError, ProbePreset, ProbeRouter, WeightPlacement,
    },
    llama_weights::{self, GgufTier, VerifiedWeights},
    omlx::ManagedInference,
};
use crate::{
    ExecutionConfig, Result as RuntimeResult, RuntimePaths,
    capacity::{
        AppliedCapacity, CapacityTarget, ContextCapacity,
        elastic::KvCache,
        health::HealthMonitor,
        host::{
            DetectedGpus, Eligibility, EligibilityOptions, GpuChoice, GpuFacts, GpuInventory,
            GpuSetFacts, HostFacts, NvidiaSmi, ReadHostFacts, choice::lowercase_uuid,
        },
        plan::{LinuxLayout, OverheadEstimate},
        probe::GpuRefusal,
        validations,
    },
    execution::BackendModels,
    settings::{
        ExecutionSettings, ManagedLlamaSettings, Settings, SettingsError, SettingsResult,
        SettingsStore, filesystem::Directory,
    },
};
use quip_models::{
    EndpointConfig,
    catalog::{CatalogEntry, catalog_entry},
};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

/// Why a probe router did not start.
#[derive(Debug, thiserror::Error)]
pub enum ProbeStartError {
    /// The GPUs or the system memory refused the start before anything ran
    /// on them: another compute process, a GPU without its share of the
    /// model free, too little available system memory, or a reading that
    /// could not be read.
    #[error("the capacity probe did not start llama.cpp: {0}")]
    Refused(GpuRefusal),
    #[error(transparent)]
    Runtime(#[from] crate::RuntimeError),
}

/// Reads `[capacity] gpus` at each launch, so a saved change applies at the
/// next engine launch without a daemon restart. A settings file that cannot
/// be read, or holds an invalid value, keeps the last choice read and logs
/// why; one that is missing keeps it quietly.
pub(crate) struct GpuChoiceReader {
    store: Option<SettingsStore>,
    last: Mutex<(GpuChoice, bool)>,
    // Allocation percentages are hot. The OS reserve belongs to the
    // daemon's settings generation, like the macOS engine budget.
    reserve: u8,
    inventory: Mutex<Option<Arc<DetectedGpus>>>,
}

impl GpuChoiceReader {
    /// A reader of the settings in `store`, which starts from `initial`, the
    /// choice the daemon started with.
    pub(super) fn new(store: Option<SettingsStore>, initial: GpuChoice) -> Self {
        Self {
            store,
            last: Mutex::new((initial, false)),
            reserve: 0,
            inventory: Mutex::default(),
        }
    }

    // A switch between "all" and an equivalent list need not restart
    // the generation. Compare the actual devices before loading weights.
    #[cfg(any(test, all(target_os = "linux", target_arch = "x86_64")))]
    fn permits_placement(&self, used: &[String], original: &GpuChoice) -> bool {
        let current = self.read();
        used.iter()
            .all(|id| current.percent(id) >= original.percent(id))
            && !self.reserve_tightened(used, original, &current)
    }

    // A save can precede the watcher. Re-evaluate just this candidate
    // against the cached inventory, without a driver query. The selector
    // only omits qualified pairs regardless of the unqualified override.
    pub(super) fn reserve_tightened(
        &self,
        used: &[String],
        original: &GpuChoice,
        saved: &GpuChoice,
    ) -> bool {
        // Capped workers already enforce the physical reserve.
        let [id] = used else { return false };
        if original == saved || original.percent(id) != 100 || !saved.has_capped_peer(id) {
            return false;
        }
        let inventory = self.inventory.lock().expect("GPU inventory").clone();
        let Some(read) = inventory else {
            // Let the watcher resolve an unknown inventory before dispatch.
            return true;
        };
        if &read.choice == saved {
            return read.selection.skipped_budget(saved);
        }
        crate::capacity::host::LLAMA_GPU
            .select_all(
                &read.devices,
                read.details.as_deref(),
                Default::default(),
                saved,
            )
            .skipped_budget(saved)
    }

    /// The saved choice, or the last one read when the file cannot be read.
    /// While the file is unchanged this costs a few metadata calls.
    pub(crate) fn read(&self) -> GpuChoice {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(store) = &self.store {
            match store.load_cached() {
                Ok(snapshot) => {
                    *last = (
                        snapshot.settings.capacity.gpus.with_reserve(self.reserve),
                        false,
                    )
                }
                Err(SettingsError::Missing) => {}
                Err(_) if last.1 => {}
                Err(error) => {
                    last.1 = true;
                    eprintln!(
                        "quip: capacity.gpus could not be read ({error}); the engine keeps the \
                         previous GPU choice."
                    );
                }
            }
        }
        last.0.clone()
    }
}

/// What a launch, a probe or a capacity resolution reads of this host:
/// its facts and the GPU inventory sorted for the saved choice, from one
/// reading, so the capacity receipt it keys and the GPU a router loads on
/// cannot disagree.
#[derive(Debug)]
pub(crate) struct LaunchGpus {
    pub(crate) host: HostFacts,
    /// `None` when `nvidia-smi` could not list the GPUs.
    pub(crate) reading: Option<Arc<DetectedGpus>>,
}

impl LaunchGpus {
    /// The GPUs the launch uses, which key its capacity receipt. Without a
    /// reading they are unknown on a host that lists several GPUs, and
    /// known to need no set token on one that lists at most one.
    pub(crate) fn facts(&self) -> GpuFacts {
        self.reading.as_ref().map_or_else(
            || GpuFacts::unread(&self.host),
            |reading| reading.receipt_facts(),
        )
    }

    // Pinning a restore to its actual UUIDs can drop an unused positive
    // budget. The original choice still governs partial offload.
    fn capped(&self, expected: Option<&LaunchedGpus>) -> bool {
        expected.is_some_and(|snapshot| snapshot.choice.has_limits())
            || self
                .reading
                .as_ref()
                .is_some_and(|read| read.choice.has_limits())
    }

    /// Why the saved choice leaves managed llama.cpp no GPU while the
    /// driver lists some, as
    /// [`GpuSelection::unusable_choice`](crate::capacity::host::GpuSelection::unusable_choice)
    /// says.
    pub(crate) fn unusable_choice(&self) -> Option<String> {
        let reading = self.reading.as_ref()?;
        reading.selection.unusable_choice(&reading.choice)
    }
}

/// Read `host`'s facts and the GPU inventory through `inventory`, sorted
/// with `options` for `choice`, which refreshes the inventory cache under
/// `state`.
fn read_launch_gpus(
    state: &Path,
    host: &ReadHostFacts,
    inventory: &dyn GpuInventory,
    options: EligibilityOptions,
    choice: &GpuChoice,
) -> LaunchGpus {
    let host = host();
    let reading = GpuSetFacts::detect(state, &host, inventory, options, choice)
        .ok()
        .map(Arc::new);
    LaunchGpus { host, reading }
}

/// The actual launch, including a one-card host whose receipt omits UUIDs.
#[derive(Clone, Debug)]
pub(super) struct LaunchedGpus {
    pub choice: GpuChoice,
    pub used: Vec<String>,
    pub labels: Vec<String>,
    pub multiple: bool,
    /// A skipped budget requires the full physical reserve on the sole worker.
    pub skipped_budget: bool,
    pub profile: Option<String>,
    /// Only an applying probe requires a specific receipt. Its digest
    /// covers the measured profile, including the host fingerprint.
    pub probe_receipt: Option<String>,
    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    pub reviewed: Option<Arc<crate::capacity::elastic::pair_check::Reviewed>>,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    recovery: Option<Box<Recovery>>,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    copy_cost: Option<Arc<crate::capacity::plan::vram::VramModel>>,
    /// Set only on an actual launch. A candidate has no measured limits yet.
    pub limit: Option<u64>,
    /// The host and inventory used by this generation. A pending GPU
    /// edit can replace the settings cache before any router switches.
    snapshot: Option<Arc<LaunchGpus>>,
}

impl LaunchedGpus {
    pub(super) fn selected(reading: &DetectedGpus) -> Self {
        let labels = reading
            .selection
            .launched()
            .iter()
            .map(|gpu| gpu.label())
            .collect();
        Self {
            choice: reading.choice.clone(),
            used: reading.facts().used,
            labels,
            multiple: reading.selection.listed > 1,
            skipped_budget: reading.selection.skipped_budget(&reading.choice),
            profile: None,
            probe_receipt: None,
            #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
            reviewed: None,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            recovery: None,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            copy_cost: None,
            limit: None,
            snapshot: None,
        }
    }

    // Keep both positive budgets when reproving a one-card placement.
    // The launch still requires exactly the old UUIDs before starting.
    fn launch_choice(&self) -> GpuChoice {
        if self.limit.is_none()
            || matches!(self.used.as_slice(), [id] if self.choice.has_capped_peer(id))
        {
            self.choice.clone()
        } else {
            self.choice.restricted_to(&self.used)
        }
    }

    /// The pending GPU choice belongs to the installation. Probe receipts
    /// and pair approvals belong to the previous model alone.
    pub(super) fn replace_primary(&mut self, profile: &Option<String>, limit: u64) {
        self.profile.clone_from(profile);
        self.limit = Some(limit);
        self.probe_receipt = None;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            #[cfg(test)]
            {
                self.reviewed = None;
            }
            self.recovery = None;
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn retry_at(&self) -> Option<tokio::time::Instant> {
        self.recovery.as_deref()?.retry_at()
    }

    fn check_measurement(&self, applied: Option<&AppliedCapacity>) -> RuntimeResult<()> {
        if let Some(expected) = self.probe_receipt.as_deref()
            && applied.and_then(|record| record.receipt_digest.as_deref()) != Some(expected)
        {
            return Err(super::state_error(
                "the host, model or measurement changed during the probe. Run `quip probe` again",
            ));
        }
        Ok(())
    }
}

mod budgets;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) mod copies;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod overlap;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) use overlap::OverlapBinding;
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
pub(super) mod paired;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod parallel;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) mod publication;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod recovery;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) mod single;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use recovery::Recovery;
mod inventory;
use inventory::{OtherModel, Stores};

/// Only a rejected, unpublished and fully stopped pair permits a second
/// launch. Ordinary launch errors and uncertain shutdowns propagate.
enum Startup {
    Running(Box<(ExecutionConfig, LlamaEngine)>),
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    Restore(Box<Rejected>),
}

impl Startup {
    #[cfg(any(test, all(target_os = "linux", target_arch = "x86_64")))]
    fn finish(self) -> RuntimeResult<(ExecutionConfig, LlamaEngine)> {
        match self {
            Self::Running(started) => Ok(*started),
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            Self::Restore(_) => Err(super::state_error("the staged worker changed after review")),
        }
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
struct Rejected {
    previous: LaunchedGpus,
    measurement: (CapacityTarget, validations::Earlier),
    ordinary_digest: String,
}

#[derive(Clone)]
pub struct ManagedLlamaPlan {
    build: linux_provision::Build,
    settings: Settings,
    managed: ManagedLlamaSettings,
    catalog: &'static CatalogEntry,
    config_dir: PathBuf,
    state_dir: PathBuf,
    exec_helper: PathBuf,
    /// The quantization tier of the weights verified at preflight.
    tier: GgufTier,
    /// What the host check noted without refusing the host.
    host_notices: Vec<String>,
    /// Reads the host facts at each launch, since a driver can change while
    /// the daemon runs.
    host: ReadHostFacts,
    /// Where production loads report placements that were not full.
    health: Option<Arc<HealthMonitor>>,
    /// Reads `[capacity] gpus` at each launch.
    pub(super) gpu_choice: Arc<GpuChoiceReader>,
    /// The GPU inventory each launch, probe and capacity resolution reads,
    /// which keys the capacity receipt by the GPUs a launch uses and
    /// refreshes the inventory cache. The daemon never keys a receipt from
    /// that cache.
    inventory: Arc<dyn GpuInventory>,
    /// Starts production routers in place of [`LlamaEngine::start`], which
    /// needs the GPU.
    #[cfg(test)]
    launch: Option<WorkerLaunch>,
    // Only the isolated fake-router tests can supply a trusted replay.
    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    reviewed_pair: Option<String>,
    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    copy_runtime: Option<PathBuf>,
}

/// How a test starts a production router from its staged configuration.
#[cfg(test)]
type Launched = std::pin::Pin<Box<dyn Future<Output = Result<LlamaEngine, LlamaError>> + Send>>;
#[cfg(test)]
type WorkerLaunch =
    Arc<dyn Fn(LlamaConfig, Vec<LlamaConfig>, Stores, LinuxLayout) -> Launched + Send + Sync>;
#[cfg(all(test, target_os = "linux"))]
pub(crate) type RouterLaunch =
    Arc<dyn Fn(LlamaConfig, Vec<LlamaConfig>, Stores) -> Launched + Send + Sync>;

impl ManagedLlamaPlan {
    /// Validate all installation receipts before a setup transaction stops the current daemon.
    pub fn preflight(
        settings: &Settings,
        paths: &RuntimePaths,
        exec_helper: PathBuf,
    ) -> SettingsResult<Option<Self>> {
        let ExecutionSettings::ManagedLlamaCpp(managed) = &settings.execution else {
            return Ok(None);
        };
        // The host is judged on every GPU it lists. A saved choice none of
        // whose GPUs can run, after a GPU was removed or changed mode, is
        // the engine launch's to report: the daemon still starts and says
        // why the engine did not.
        let host = check_candidate_host(managed.gpu_options())
            .map_err(|error| SettingsError::ManagedLlama(error.to_string()))?;
        settings.validate()?;
        if !exec_helper.is_absolute() || !exec_helper.is_file() {
            return Err(SettingsError::Invalid(
                "execution helper must be an existing absolute file",
            ));
        }
        let config_dir = paths.config.canonicalize()?;
        let state_dir = paths.state.canonicalize()?;
        let catalog =
            catalog_entry(&managed.model).ok_or(SettingsError::Invalid("unknown Linux model"))?;
        let mut plan = Self {
            build: linux_provision::Build::for_state(&state_dir, catalog),
            settings: settings.clone(),
            managed: managed.clone(),
            catalog,
            config_dir,
            state_dir,
            exec_helper,
            tier: GgufTier::setup(catalog),
            host_notices: host.notices,
            host: std::sync::Arc::new(HostFacts::detect),
            health: None,
            gpu_choice: Arc::new(GpuChoiceReader {
                reserve: managed.os_reserve_percent,
                ..GpuChoiceReader::new(
                    SettingsStore::open(&paths.config).ok(),
                    settings.effective_gpus(),
                )
            }),
            inventory: Arc::new(NvidiaSmi::system()),
            #[cfg(test)]
            launch: None,
            #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
            reviewed_pair: None,
            #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
            copy_runtime: None,
        };
        plan.tier = plan.verified_inputs()?.1.tier;
        Ok(Some(plan))
    }

    /// Facts the host check noted without refusing the host, such as a GPU
    /// that drives a display, for the daemon's log.
    pub fn host_notices(&self) -> &[String] {
        &self.host_notices
    }

    /// The verified CUDA environment and the verified weights with their
    /// quantization tier.
    fn verified_inputs(
        &self,
    ) -> SettingsResult<(linux_provision::LinuxEnvironment, VerifiedWeights)> {
        let environment = self
            .build
            .installed(&self.state_dir.join(ENVIRONMENTS))
            .map_err(|error| SettingsError::ManagedLlama(error.to_string()))?
            .ok_or(SettingsError::Invalid(
                "the pinned CUDA environment is missing; run quip setup --linux-candidate",
            ))?;
        Ok((environment, self.verified_weights()?))
    }

    fn lease_store(&self) -> RuntimeResult<super::weight_removal::Serving> {
        let location = self
            .settings
            .model_storage
            .destination(&self.config_dir, self.catalog.id)
            .map_err(super::state_error)?;
        super::weight_removal::Serving::acquire(&location).map_err(super::state_error)
    }

    fn verified_weights(&self) -> SettingsResult<VerifiedWeights> {
        let location = self
            .settings
            .model_storage
            .destination(&self.config_dir, self.catalog.id)?;
        llama_weights::verified_weights(&self.config_dir, self.catalog.id, &location)
            .map_err(|error| SettingsError::ManagedLlama(error.to_string()))
    }

    /// The capacity profile of these settings with the weights of `tier` on
    /// this host as it is now, with the GPUs a launch with the saved choice
    /// uses, read now.
    #[cfg(test)]
    pub(crate) fn capacity_target(&self, tier: GgufTier) -> Option<CapacityTarget> {
        let gpus = self.read_gpus_now();
        self.capacity_target_on(tier, &gpus.host, &gpus.facts())
    }

    /// [`Self::capacity_target`] on a host with the facts `host`, whose
    /// launch uses `gpus`.
    fn capacity_target_on(
        &self,
        tier: GgufTier,
        host: &HostFacts,
        gpus: &GpuFacts,
    ) -> Option<CapacityTarget> {
        CapacityTarget::llama_on_build(
            &self.managed,
            tier,
            self.build,
            host,
            self.settings.capacity.allow_partial_offload,
            gpus,
        )
    }

    /// Read the host and the GPUs a launch with the saved choice uses, with
    /// `nvidia-smi` on a blocking thread, which refreshes the inventory
    /// cache. Each launch, probe and capacity resolution reads them once,
    /// so the receipt it keys names the GPU its router loads on.
    pub(crate) async fn read_gpus(&self) -> LaunchGpus {
        self.read_choice(self.saved_choice()).await
    }

    pub(super) fn incompatible_limits(&self, choice: &GpuChoice) -> bool {
        self.settings.capacity.allow_partial_offload && choice.has_limits()
    }

    pub(super) fn saved_choice(&self) -> GpuChoice {
        self.gpu_choice.read()
    }

    /// Status while inhibited uses the last actual inventory only.
    pub(super) fn cached_choice(&self, choice: &GpuChoice) -> Option<DetectedGpus> {
        let mut read = self
            .gpu_choice
            .inventory
            .lock()
            .expect("GPU inventory")
            .as_deref()?
            .clone();
        read.selection = crate::capacity::host::LLAMA_GPU.select_all(
            &read.devices,
            read.details.as_deref(),
            self.gpu_options(),
            choice,
        );
        read.choice = choice.clone();
        Some(read)
    }

    pub(super) async fn read_choice(&self, choice: GpuChoice) -> LaunchGpus {
        let (state, host, inventory, options) = (
            self.state_dir.clone(),
            self.host.clone(),
            self.inventory.clone(),
            self.gpu_options(),
        );
        let gpus = tokio::task::spawn_blocking(move || {
            read_launch_gpus(&state, &host, &*inventory, options, &choice)
        })
        .await
        .unwrap_or_else(|_| LaunchGpus {
            host: (self.host)(),
            reading: None,
        });
        self.gpu_choice
            .inventory
            .lock()
            .expect("GPU inventory")
            .clone_from(&gpus.reading);
        gpus
    }

    /// [`Self::read_gpus`] on this thread.
    #[cfg(test)]
    pub(crate) fn read_gpus_now(&self) -> LaunchGpus {
        read_launch_gpus(
            &self.state_dir,
            &self.host,
            &*self.inventory,
            self.gpu_options(),
            &self.gpu_choice.read(),
        )
    }

    /// The profile a capacity probe measures, with the weights verified at
    /// preflight, and what it read of the host: the facts behind its
    /// fingerprint and the GPUs its routers load on, from one reading.
    pub(crate) async fn probe_target(&self) -> Option<(CapacityTarget, LaunchGpus)> {
        let gpus = self.read_gpus().await;
        let tier = self.probe_weights()?.tier;
        let target = self.capacity_target_on(tier, &gpus.host, &gpus.facts())?;
        Some((target, gpus))
    }

    /// The model's catalog entry and the quantization tier verified at
    /// preflight.
    pub(crate) fn installed(&self) -> (&'static CatalogEntry, GgufTier) {
        (self.catalog, self.tier)
    }

    /// The `[capacity]` settings the plan was built with.
    pub(crate) fn capacity_settings(&self) -> &crate::settings::CapacitySettings {
        &self.settings.capacity
    }

    /// Report production loads that are not entirely on the GPU to
    /// `health`.
    pub(crate) fn observe_health(&mut self, health: Arc<HealthMonitor>) {
        self.health = Some(health);
    }

    /// How the profile's routers choose their GPU.
    fn gpu_options(&self) -> EligibilityOptions {
        self.managed.gpu_options()
    }

    /// A probe uses the preflight tier throughout, including its split,
    /// search and measurement receipt. A replacement needs a new plan.
    fn probe_weights(&self) -> Option<VerifiedWeights> {
        self.verified_weights()
            .ok()
            .filter(|weights| weights.tier == self.tier)
    }

    /// All files the worker will read, including a projector for vision models.
    pub(crate) fn weight_files(&self) -> Option<Vec<PathBuf>> {
        let weights = self.probe_weights()?;
        let files = weights.tier.files;
        Some(
            std::iter::once(files.weights)
                .chain(files.projector)
                .map(|name| weights.directory.join(name))
                .collect(),
        )
    }

    /// The capacity the next launch with the weights verified at preflight
    /// resolves from the receipts and earlier measurements saved under
    /// `state`, for the GPUs it uses, read now. Nothing is written.
    #[cfg(test)]
    pub(crate) async fn next_capacity(&self, state: &Path) -> ContextCapacity {
        let gpus = self.read_gpus().await;
        self.resolve_launch(state, self.tier, &gpus).0
    }

    /// A stopped engine will use the latest saved choice. Only promise
    /// this measurement on its next start if that same preview resolves it.
    pub(super) async fn probe_preview(
        &self,
        state: &Path,
        expected: &LaunchedGpus,
        endpoint: EndpointConfig,
    ) -> RuntimeResult<ExecutionConfig> {
        let gpus = self.read_gpus().await;
        if expected.used.is_empty()
            || gpus.reading.as_deref().is_none_or(|reading| {
                reading.facts().used != expected.used || reading.choice != self.saved_choice()
            })
        {
            return Err(super::state_error(
                "the selected GPUs changed or are unavailable. Review the GPU selection in /settings",
            ));
        }
        let weights = self.verified_weights().map_err(super::state_error)?;
        let (capacity, applied, _) = self.resolve_launch(state, weights.tier, &gpus);
        expected.check_measurement(applied.as_ref())?;
        let others = self.others(state, &gpus, None);
        let mut config = self.execution_serving(endpoint, &others)?;
        config.capacity = capacity;
        Ok(config)
    }

    /// [`Self::next_capacity`] on this thread.
    #[cfg(test)]
    pub(crate) fn resolve(&self, state: &Path) -> ContextCapacity {
        let gpus = self.read_gpus_now();
        self.resolve_launch(state, self.tier, &gpus).0
    }

    /// The capacity a launch of `tier` on the host and GPUs of `gpus`
    /// resolves from the receipts saved under `state`, with the record of
    /// applying it from one reading of the receipt. A router runs one
    /// instance. Without a matching receipt, an earlier measurement
    /// restores or carries one over, or sets a provisional floor
    /// ([`validations`]). Commit the receipt only once the router starts.
    fn resolve_launch(
        &self,
        state: &Path,
        tier: GgufTier,
        gpus: &LaunchGpus,
    ) -> (
        ContextCapacity,
        Option<AppliedCapacity>,
        Option<(CapacityTarget, validations::Earlier)>,
    ) {
        let Some(target) = self.capacity_target_on(tier, &gpus.host, &gpus.facts()) else {
            return (
                ContextCapacity::configured(u64::from(self.managed.configured_context_tokens())),
                None,
                None,
            );
        };
        let host_facts = gpus.host.fingerprint_facts();
        let earlier = validations::resolve(state, &target, &host_facts, target.lookup(state));
        let mut capacity = target.resolve_with_floor(earlier.lookup.clone(), earlier.floor);
        let mut applied = AppliedCapacity::new(
            &target.profile,
            &earlier.lookup,
            &capacity,
            1,
            crate::now_ms(),
        );
        // A host that lists several GPUs names the ones the launch uses.
        if let Some(reading) = gpus
            .reading
            .as_ref()
            .filter(|reading| reading.selection.listed > 1)
        {
            let launched = reading.selection.launched();
            capacity.gpu_labels = launched.iter().map(|gpu| gpu.label()).collect();
            applied = applied.on_gpus(
                launched
                    .iter()
                    .map(|gpu| lowercase_uuid(&gpu.device.uuid))
                    .collect(),
            );
        }
        (capacity, Some(applied), Some((target, earlier)))
    }

    /// The `ctx-size` and `predict` a generation with `capacity` launches
    /// with: the resolved ceiling, and the output pin or an eighth of the
    /// ceiling up to 32,768 tokens.
    fn launch_limits(&self, capacity: &ContextCapacity) -> (u32, u32) {
        let context = u32::try_from(capacity.limit)
            .unwrap_or(u32::MAX)
            .min(i32::MAX as u32);
        (context, self.managed.output_tokens_for(context))
    }

    /// The router configuration of a generation in `work` that runs
    /// `weights` from the environment's `(executable, library directory)`
    /// with `capacity` on the used GPUs of `gpu_reading`.
    fn launch_config(
        &self,
        (executable, library_directory): (&Path, &Path),
        weights: &VerifiedWeights,
        capacity: &ContextCapacity,
        work: PathBuf,
        gpu_reading: Option<Arc<DetectedGpus>>,
    ) -> LlamaConfig {
        let files = weights.tier.files;
        let (context_tokens, output_tokens) = self.launch_limits(capacity);
        LlamaConfig {
            executable: executable.to_owned(),
            library_directory: library_directory.to_owned(),
            weights: weights.directory.join(files.weights),
            projector: files.projector.map(|path| weights.directory.join(path)),
            model_id: self.catalog.id.to_owned(),
            context_tokens,
            output_tokens,
            idle_timeout_seconds: self.managed.idle_timeout_seconds,
            placement: WeightPlacement::full_offload(files.weights_bytes, files.projector_bytes),
            overhead: OverheadEstimate::find(
                self.catalog.linux_candidate.gguf_architecture,
                self.catalog.linux_candidate.backend_source_revision,
            ),
            backend: self.build.environment_identity(),
            working_directory: work,
            gpu_reading,
            allow_partial_offload: self.settings.capacity.allow_partial_offload,
            kv_cache: KvCache::F16,
            health: self.health.clone(),
            layer_layout: files.weights_bytes.layer_layout,
            model_limit: u64::from(self.catalog.mac_profile.context_tokens),
        }
    }

    pub(super) async fn start_serving(
        &self,
        paths: &RuntimePaths,
        only: Option<&[String]>,
    ) -> RuntimeResult<(ExecutionConfig, LlamaEngine)> {
        self.start_selected(paths, false, None, only).await
    }

    pub(super) async fn full_window_available(
        &self,
        state: &Path,
        expected: Option<&LaunchedGpus>,
    ) -> bool {
        let Ok(weights) = self.verified_weights() else {
            return false;
        };
        let gpus = match expected {
            Some(ordinary) => {
                self.read_choice(ordinary.choice.restricted_to(&ordinary.used))
                    .await
            }
            None => self.read_gpus().await,
        };
        if expected.is_some_and(|ordinary| {
            gpus.reading
                .as_deref()
                .is_none_or(|read| read.facts().used != ordinary.used)
        }) {
            return false;
        }
        self.full_window(state, weights.tier, &gpus, expected)
            .is_some()
    }

    fn full_window(
        &self,
        state: &Path,
        tier: GgufTier,
        gpus: &LaunchGpus,
        expected: Option<&LaunchedGpus>,
    ) -> Option<(ContextCapacity, KvCache)> {
        // Full-window workers use partial offload. Their device charges
        // are unknown before load, so they cannot replace a capped worker.
        if gpus.capped(expected) {
            return None;
        }
        gpus.reading.as_ref()?.selection.launched().first()?;
        let target = self.capacity_target_on(tier, &gpus.host, &gpus.facts())?;
        Some((target.full_window(state)?, target.full_context_cache()))
    }

    /// A switch pins the selected devices. A rollback also requires the
    /// exact profile and resolved ceiling of the last ordinary launch.
    pub(super) async fn start_on(
        &self,
        paths: &RuntimePaths,
        full: bool,
        expected: Option<&LaunchedGpus>,
    ) -> RuntimeResult<(ExecutionConfig, LlamaEngine)> {
        self.start_selected(paths, full, expected, None).await
    }

    pub(super) async fn start_selected(
        &self,
        paths: &RuntimePaths,
        full: bool,
        expected: Option<&LaunchedGpus>,
        only: Option<&[String]>,
    ) -> RuntimeResult<(ExecutionConfig, LlamaEngine)> {
        #[cfg(test)]
        if let Some(launch) = self.launch.clone() {
            return self
                .start_recovering(
                    paths,
                    full,
                    expected,
                    only,
                    move |config, others, stores, worker| launch(config, others, stores, worker),
                )
                .await;
        }
        self.start_recovering(paths, full, expected, only, LlamaEngine::start_inventory)
            .await
    }

    /// Re-resolve from the installed inputs after dropping the rejected
    /// process and its leases. Do not change the GPUs or the per-chat limit.
    async fn start_recovering<Started>(
        &self,
        paths: &RuntimePaths,
        full: bool,
        expected: Option<&LaunchedGpus>,
        only: Option<&[String]>,
        mut launch: impl FnMut(LlamaConfig, Vec<LlamaConfig>, Stores, LinuxLayout) -> Started,
    ) -> RuntimeResult<(ExecutionConfig, LlamaEngine)>
    where
        Started: Future<Output = Result<LlamaEngine, LlamaError>>,
    {
        // Keep the two possible launch futures out of the controller stack.
        match Box::pin(self.start_once(
            paths,
            full,
            expected,
            only,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            None,
            &mut launch,
        ))
        .await?
        {
            Startup::Running(engine) => Ok(*engine),
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            Startup::Restore(rejected) => Box::pin(self.start_once(
                paths,
                false,
                Some(&rejected.previous),
                only,
                Some(&rejected),
                launch,
            ))
            .await?
            .finish(),
        }
    }

    #[cfg(test)]
    async fn start_with<Started>(
        &self,
        paths: &RuntimePaths,
        full: bool,
        expected: Option<&LaunchedGpus>,
        only: Option<&[String]>,
        launch: impl FnOnce(LlamaConfig, Vec<LlamaConfig>, Stores, LinuxLayout) -> Started,
    ) -> RuntimeResult<(ExecutionConfig, LlamaEngine)>
    where
        Started: Future<Output = Result<LlamaEngine, LlamaError>>,
    {
        self.start_once(
            paths,
            full,
            expected,
            only,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            None,
            launch,
        )
        .await?
        .finish()
    }

    /// [`Self::start_serving`], with `launch` starting the router from its staged
    /// configuration. One resolution sets both the router's `ctx-size` and
    /// the limit the generation's chats are routed with.
    async fn start_once<Started>(
        &self,
        paths: &RuntimePaths,
        full: bool,
        expected: Option<&LaunchedGpus>,
        only: Option<&[String]>,
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))] retry: Option<&Rejected>,
        launch: impl FnOnce(LlamaConfig, Vec<LlamaConfig>, Stores, LinuxLayout) -> Started,
    ) -> RuntimeResult<Startup>
    where
        Started: Future<Output = Result<LlamaEngine, LlamaError>>,
    {
        if paths.state != self.state_dir || paths.config != self.config_dir {
            return Err(super::state_error(
                "managed llama.cpp preflight belongs to a different state or config directory",
            ));
        }
        // Resolve even an ordinary fallback from the last complete inventory.
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        crate::capacity::ReceiptGuard::before_launch(&paths.state).map_err(super::state_error)?;
        let lease = self.lease_store()?;
        let (environment, weights) = self.verified_inputs().map_err(super::state_error)?;
        let lease_dir = paths.state.join("managed-llama");
        let work = lease_dir.join(format!("generation-{}", quip_types::CommandId::new()));
        Directory::create(&work).map_err(super::state_error)?;
        // The capacity profile follows the verified tier, as the launched
        // files do, and the GPUs of one inventory reading, on every used
        // GPU of which the router loads.
        let gpus = match expected {
            Some(snapshot) => self.read_choice(snapshot.launch_choice()).await,
            None => self.read_gpus().await,
        };
        let partial = full || self.settings.capacity.allow_partial_offload;
        if partial && (gpus.capped(expected) || self.saved_choice().has_limits()) {
            return Err(super::state_error(
                "Partial offload cannot be sized under a GPU memory limit. Use full GPU offload with an ordinary window or remove the limit.",
            ));
        }
        let mut devices = gpus.reading.as_deref().map(LaunchedGpus::selected);
        if let Some(snapshot) = expected {
            let actual = devices
                .as_mut()
                .filter(|actual| {
                    !actual.used.is_empty()
                        && actual.used == snapshot.used
                        && actual.skipped_budget == snapshot.skipped_budget
                })
                .ok_or_else(|| super::state_error("the selected GPUs are no longer available"))?;
            actual.choice = snapshot.choice.clone();
        }
        let validated = self.full_window(&paths.state, weights.tier, &gpus, expected);
        let has_full_window = validated.is_some();
        let (capacity, launched, cache, resolution) = if full {
            let (capacity, cache) = validated.ok_or_else(|| super::state_error(
                "The selected GPU or model has no matching 1M trial. Run quip probe --full-context."
            ))?;
            (capacity, None, cache, None)
        } else {
            let (capacity, launched, resolution) =
                self.resolve_launch(&paths.state, weights.tier, &gpus);
            (capacity, launched, KvCache::F16, resolution)
        };
        if let Some(snapshot) = expected.filter(|_| !full) {
            snapshot.check_measurement(launched.as_ref())?;
        }
        if let Some(actual) = &mut devices {
            actual.profile = resolution
                .as_ref()
                .map(|(target, _)| target.profile.digest());
            actual.limit = Some(capacity.limit);
            if let Some(snapshot) = expected.filter(|snapshot| !full && snapshot.limit.is_some())
                && (snapshot.profile != actual.profile || snapshot.limit != actual.limit)
            {
                return Err(super::state_error(
                    "the previous GPU profile or context capacity changed",
                ));
            }
        }
        // An omitted budget can leave just one unrestricted card. Recheck
        // this placement even if no parallel worker was considered.
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let subset = if !full
            && let (Some(snapshot), Some(reading)) = (&devices, &gpus.reading)
            && let [id] = snapshot.used.as_slice()
            && snapshot.choice.has_capped_peer(id)
            && reading.selection.listed == 2
            && reading
                .devices
                .iter()
                .all(|gpu| snapshot.choice.includes(&gpu.uuid))
        {
            Some(&reading.devices)
        } else {
            None
        };
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if subset.is_some() && resolution.is_none() {
            return Err(super::state_error(
                "the selected GPU has no capacity profile",
            ));
        }
        // Keep the ordinary per-chat capacity for fallback. Physical
        // cache space is sized independently for this GPU inventory.
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Some(rejected) = retry
            && resolution.as_ref() != Some(&rejected.measurement)
        {
            return Err(super::state_error(
                "the measurement changed before the ordinary retry",
            ));
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let config_for = |reading| {
            self.launch_config(
                (environment.executable(), environment.library_directory()),
                &weights,
                &capacity,
                work.clone(),
                reading,
            )
        };
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let candidate = if let Some(resolved) = &resolution
            && !self.settings.capacity.allow_partial_offload
        {
            self.parallel(
                &gpus,
                weights.tier,
                config_for(gpus.reading.clone()),
                &capacity,
                resolved,
                None,
            )
            .await
        } else {
            None
        };
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let recovery = candidate.as_ref().map(|candidate| {
            let previous = expected.and_then(|d| d.recovery.as_deref());
            // Window and probe restores must bring back the pinned solo
            // layout even if the timer elapsed during the interruption.
            // Leave that retry due for the ordinary transition, which has
            // its own rollback if the pair fails to launch.
            if only.is_some()
                && retry.is_none()
                && let Some(solo @ Recovery::Single { .. }) = previous
            {
                return solo.clone();
            }
            let solo = retry.is_some() || candidate.layout.sequences() == 1;
            let recovery = Recovery::choose(previous, solo, tokio::time::Instant::now());
            if let Some(reason) = &candidate.retry {
                recovery.constrained(reason.clone())
            } else {
                recovery
            }
        });
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let signal = recovery.as_ref().and_then(Recovery::signal);
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let reviewed = candidate.as_ref().filter(|_| signal.is_some());
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let worker = reviewed
            .as_ref()
            .map(|item| item.layout)
            .unwrap_or_default();
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        let worker = LinuxLayout::default();
        let mut router = self.launch_config(
            (environment.executable(), environment.library_directory()),
            &weights,
            &capacity,
            work.clone(),
            gpus.reading.clone(),
        );
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if worker.shared_pool().is_some() {
            self.shared_output(&mut router, &capacity);
        }
        if full {
            // Stage the allocation tested by the trial. Chat requests
            // still respect a smaller saved output preference.
            router.output_tokens = quip_types::FULL_CONTEXT_OUTPUT;
            router.allow_partial_offload = true;
            router.kv_cache = cache;
            router.health = None;
        }
        let others = if full {
            Vec::new()
        } else {
            self.others(&paths.state, &gpus, only)
        };
        let launched = launched
            .map(|primary| primary.serving(others.iter().map(OtherModel::applied).collect()));
        let mut workers = Vec::new();
        let mut stores = Stores::from([(router.model_id.clone(), lease)]);
        let mut health = std::collections::BTreeMap::new();
        for other in &others {
            let mut worker = other.plan.launch_config(
                (environment.executable(), environment.library_directory()),
                &other.weights,
                &other.capacity,
                work.clone(),
                gpus.reading.clone(),
            );
            let monitor = Arc::new(HealthMonitor::pending_other(
                self.health.as_deref(),
                launched.as_ref(),
                other.id(),
            ));
            worker.health = Some(monitor.clone());
            health.insert(other.id().to_owned(), monitor);
            stores.insert(other.id().to_owned(), other.lease.clone());
            workers.push(worker);
        }
        let result = launch(router, workers, stores, worker).await;
        // These errors are returned after the launcher reaps the child.
        // Never start a replacement after an uncertain shutdown or lease error.
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Err(LlamaError::StartupExit | LlamaError::StartupTimeout | LlamaError::InvalidStatus) =
            &result
            && let Some(candidate) = reviewed
        {
            let mut previous =
                devices.ok_or_else(|| super::state_error("missing GPU selection"))?;
            previous.recovery = expected.and_then(|d| d.recovery.clone());
            previous.probe_receipt = launched
                .as_ref()
                .and_then(|record| record.receipt_digest.clone());
            return Ok(Startup::Restore(Box::new(Rejected {
                previous,
                measurement: resolution.expect("parallel capacity"),
                ordinary_digest: candidate.ordinary_digest.clone(),
            })));
        }
        let mut engine = result.map_err(super::state_error)?;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let checked = subset.is_some()
            || candidate.is_some()
            || retry.is_some()
            || (!full && expected.is_some_and(|snapshot| snapshot.recovery.is_some()));
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if checked {
            // An awaited launch can overlap a change of device inventory
            // or a new receipt. Read the same choice, never a pending edit.
            let fresh = self
                .read_choice(
                    gpus.reading
                        .as_ref()
                        .expect("checked inventory")
                        .choice
                        .clone(),
                )
                .await;
            let current = self.resolve_launch(&paths.state, weights.tier, &fresh).2;
            let same = fresh.reading.as_ref().is_some_and(|reading| {
                devices.as_ref().is_some_and(|previous| {
                    previous.used == reading.facts().used
                        && previous.skipped_budget
                            == reading.selection.skipped_budget(&reading.choice)
                }) && subset.is_none_or(|prior| {
                    // Compare both devices by identity, independent of query order.
                    prior.len() == reading.devices.len()
                        && prior.iter().all(|gpu| reading.devices.contains(gpu))
                })
            }) && current == resolution
                && others.iter().all(|other| {
                    other
                        .plan
                        .resolve_launch(&paths.state, other.weights.tier, &fresh)
                        .2
                        .is_some_and(|(target, earlier)| {
                            target == other.target && earlier == other.earlier
                        })
                });
            if !same {
                engine.stop_owned().await.map_err(super::state_error)?;
                return Err(super::state_error(
                    "the GPU inventory or measurement changed during startup",
                ));
            }
            let ordinary_digest = retry.map(|r| &r.ordinary_digest).or_else(|| {
                candidate
                    .as_ref()
                    .filter(|_| reviewed.is_none())
                    .map(|review| &review.ordinary_digest)
            });
            if let Some(digest) = ordinary_digest
                && !engine.matches_primary(worker, digest)
            {
                engine.stop_owned().await.map_err(super::state_error)?;
                return Err(super::state_error(
                    "the ordinary worker changed during startup",
                ));
            }
            if let Some(review) = reviewed
                && (!engine.matches_primary(review.layout, &review.primary_digest)
                    || self
                        .parallel(
                            &fresh,
                            weights.tier,
                            config_for(fresh.reading.clone()),
                            &capacity,
                            resolution.as_ref().expect("parallel capacity"),
                            Some(review.layout),
                        )
                        .await
                        .as_ref()
                        != Some(review))
            {
                // No route has been published. Reap the owned process before
                // another launch can acquire its port, storage and model leases.
                engine.stop_owned().await.map_err(super::state_error)?;
                let mut previous =
                    devices.ok_or_else(|| super::state_error("missing GPU selection"))?;
                previous.recovery = expected.and_then(|d| d.recovery.clone());
                previous.probe_receipt = launched
                    .as_ref()
                    .and_then(|record| record.receipt_digest.clone());
                return Ok(Startup::Restore(Box::new(Rejected {
                    previous,
                    measurement: resolution.expect("reviewed capacity"),
                    ordinary_digest: review.ordinary_digest.clone(),
                })));
            }
        }
        // Only a successful preset match and the post-launch inventory
        // check above establish which parallel worker actually started.
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let launched = launched.map(|primary| match reviewed {
            Some(review) if worker.sequences() > 1 => {
                primary.on_worker(worker, review.primary_digest.clone())
            }
            _ => primary,
        });
        if let Some(snapshot) = &devices {
            engine.profiles.insert(
                self.catalog.id.into(),
                (snapshot.profile.clone(), capacity.limit),
            );
        }
        for other in &others {
            engine.profiles.insert(
                other.id().into(),
                (Some(other.target.profile.digest()), other.capacity.limit),
            );
        }
        // The healthy router holds the lease, so no earlier router can still
        // use an earlier generation, and no probe can be running.
        generations::prune_previous(&lease_dir, &work, 0, "llama.cpp");
        generations::remove_leftover_probes(&lease_dir, "llama.cpp");
        let bind = || -> RuntimeResult<ExecutionConfig> {
            let endpoint = engine.endpoint_config().map_err(super::state_error)?;
            let mut config = self.execution_serving(endpoint.clone(), &others)?;
            config.worker_health = health;
            config.capacity = capacity;
            config.launched = launched;
            config.full_window = has_full_window;
            // The router's idle release unloads the model once no request has
            // run for the idle timeout, and the route's residency follows it.
            let idle = (self.managed.idle_timeout_seconds > 0).then(|| {
                std::time::Duration::from_secs(u64::from(self.managed.idle_timeout_seconds))
            });
            let mut inference = if others.is_empty() {
                ManagedInference::single(config.provider.clone(), engine.gate(), idle)
            } else {
                let mut slots = vec![(self.catalog.id, config.provider.clone(), engine.gate())];
                for other in &others {
                    let provider = other.plan.execution(endpoint.clone())?.provider;
                    slots.push((
                        other.id(),
                        provider,
                        engine.gate_for(other.id()).map_err(super::state_error)?,
                    ));
                }
                ManagedInference::serving(slots).with_residency(engine.residency(idle))
            };
            let mut fixed = engine.fixed_pools();
            match (worker.sequences(), fixed.next(), fixed.next()) {
                (1, None, None) => {}
                (2.., Some(pool), None) if pool.matches(self.catalog.id, &engine.gate()) => {
                    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                    if let Some(signal) = signal {
                        pool.recover_on_failure(signal.clone());
                        #[cfg(test)]
                        if let Some(review) = reviewed.and_then(|c| c.review.as_ref()) {
                            pool.require_approval(review.approval(&paths.state));
                        }
                    }
                    inference = inference.with_fixed_pool(pool)?;
                }
                _ => return Err(super::state_error("the launched slot inventory changed")),
            }
            drop(fixed);
            config.managed_inference = Some(inference);
            Ok(config)
        };
        let config = match bind() {
            Ok(config) => config,
            Err(error) => {
                engine.stop_owned().await.map_err(super::state_error)?;
                return Err(error);
            }
        };
        // A checked inventory must be accepted together. A second lock
        // acquisition for each alias would allow a probe or removal between
        // the last review and the first write. Never await while locked.
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        let checked = false;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if checked {
            let pending = Box::new(publication::Pending {
                measurements: std::iter::once(
                    resolution.as_ref().expect("verified primary").clone(),
                )
                .chain(others.iter().map(|o| (o.target.clone(), o.earlier.clone())))
                .collect(),
                facts: gpus.host.fingerprint_facts(),
                #[cfg(test)]
                review: reviewed.and_then(|c| c.review.clone()),
            });
            // Check now to avoid handing off a known stale launch, but
            // defer all writes until the controller accepts this router.
            if let Err(error) = pending.check(&paths.state).map(drop) {
                engine.stop_owned().await.map_err(super::state_error)?;
                return Err(super::state_error(error));
            }
            engine.pending_pair = Some(pending);
        }
        if !checked {
            // Do not publish recovered measurements before all routes bind.
            if let Some((target, earlier)) = &resolution {
                validations::apply(
                    &paths.state,
                    target,
                    &gpus.host.fingerprint_facts(),
                    earlier,
                );
            }
            for other in &others {
                validations::apply(
                    &paths.state,
                    &other.target,
                    &gpus.host.fingerprint_facts(),
                    &other.earlier,
                );
            }
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Some(actual) = &mut devices {
            #[cfg(test)]
            {
                actual.reviewed = reviewed.and_then(|c| c.review.clone()).map(Arc::new);
            }
            actual.recovery = recovery.map(Box::new);
            if !partial {
                actual.copy_cost = self.copy_cost().map(Arc::new);
            }
        }
        if let Some(actual) = &mut devices {
            actual.snapshot = Some(Arc::new(gpus));
        }
        if let Some(actual) = &devices {
            let reader = self.gpu_choice.clone();
            let original = actual.choice.clone();
            let used = actual.used.clone();
            let skipped = actual.skipped_budget;
            engine.guard_loads(Arc::new(move || {
                let current = reader.read();
                (!partial || !current.has_limits())
                    && (skipped || !reader.reserve_tightened(&used, &original, &current))
                    && used
                        .iter()
                        .all(|id| original.percent(id) <= current.percent(id))
            }));
        }
        engine.launched_on = devices;
        Ok(Startup::Running(Box::new((config, engine))))
    }

    /// Take the llama.cpp engine lease for capacity probe `run` and create
    /// the probe's directory under it. The production router must have
    /// stopped, since it holds the lease while it runs.
    pub async fn begin_probe(
        &self,
        paths: &RuntimePaths,
        run: &str,
    ) -> RuntimeResult<ProbeGenerations> {
        if paths.state != self.state_dir || paths.config != self.config_dir {
            return Err(super::state_error(
                "managed llama.cpp preflight belongs to a different state or config directory",
            ));
        }
        let lease_dir = paths.state.join("managed-llama");
        Directory::create(&lease_dir).map_err(super::state_error)?;
        // Production has just stopped for the probe.
        let lease = llama::settled_engine_lease(&lease_dir)
            .await
            .map_err(super::state_error)?;
        ProbeGenerations::create(&lease_dir, lease, run).map_err(super::state_error)
    }

    /// Stage and start a probe router in `probe` at `context_tokens` with the
    /// weights verified now: the production preset at that context with the
    /// output limit a launch derives for it, the router's memory figures, no
    /// idle release, and nice 19. Its placement keys are full offload, or
    /// with `partial_offload` llama.cpp's fit, which measures past the
    /// full-offload ceiling with part of the model on the CPU. It loads on
    /// every used GPU of `gpus`, the inventory the probe read at its start,
    /// in CUDA order, so every router of one probe measures the GPUs its
    /// receipt is keyed by. A changed choice stops the trial before the
    /// next load or request. Resource refusals defer the probe.
    pub async fn start_probe(
        &self,
        probe: &ProbeGenerations,
        context_tokens: u32,
        partial_offload: bool,
        kv_cache: KvCache,
        gpus: Option<Arc<DetectedGpus>>,
    ) -> Result<ProbeRouter, ProbeStartError> {
        let mut router = self
            .spawn_probe(probe, context_tokens, partial_offload, kv_cache, gpus)
            .await?;
        if let Err(error) = router.wait_ready().await {
            router.stop().await.map_err(super::state_error)?;
            return Err(super::state_error(error).into());
        }
        Ok(router)
    }

    /// The controller journals the process before waiting for readiness.
    pub(super) async fn spawn_probe(
        &self,
        probe: &ProbeGenerations,
        context_tokens: u32,
        partial_offload: bool,
        kv_cache: KvCache,
        gpus: Option<Arc<DetectedGpus>>,
    ) -> Result<ProbeRouter, ProbeStartError> {
        let current = self.probe_choice_check(gpus.as_deref());
        self.start_probe_with(
            probe,
            context_tokens,
            partial_offload,
            gpus,
            |mut config, mut preset| {
                preset.gpu_choice = Some(current);
                config.kv_cache = kv_cache;
                ProbeRouter::spawn(config, preset)
            },
        )
        .await
    }

    /// A running probe owns the controller. Read the saved choice directly
    /// since the ordinary watcher can be waiting for this probe to finish.
    fn probe_choice_check(
        &self,
        reading: Option<&DetectedGpus>,
    ) -> Arc<dyn Fn() -> bool + Send + Sync> {
        let reader = self.gpu_choice.clone();
        let captured = reading.map(|snapshot| snapshot.choice.clone());
        Arc::new(move || captured.as_ref() == Some(&reader.read()))
    }

    /// [`Self::start_probe`], with `launch` starting the router.
    pub(super) async fn start_probe_with<Started>(
        &self,
        probe: &ProbeGenerations,
        context_tokens: u32,
        partial_offload: bool,
        gpus: Option<Arc<DetectedGpus>>,
        launch: impl FnOnce(LlamaConfig, ProbePreset) -> Started,
    ) -> Result<ProbeRouter, ProbeStartError>
    where
        Started: Future<Output = Result<ProbeRouter, LlamaError>>,
    {
        if partial_offload
            && (self.saved_choice().has_limits()
                || gpus.as_ref().is_some_and(|read| read.choice.has_limits()))
        {
            return Err(super::state_error(
                "Partial offload probes require an unrestricted GPU budget. Remove the limits before probing.",
            ).into());
        }
        // The preset takes the probe's engine claim first, so nothing is
        // staged while an earlier probe router has not stopped.
        let preset = ProbePreset::new(probe).map_err(super::state_error)?;
        let lease = self.lease_store()?;
        let (environment, weights) = self.verified_inputs().map_err(super::state_error)?;
        // Between probe steps no router holds the previous store lease.
        // Never attribute a new tier's measurement to the old profile.
        if weights.tier != self.tier {
            return Err(super::state_error(
                "The installed weights tier changed. Restart Quip before probing again.",
            )
            .into());
        }
        let work = probe.next_generation();
        Directory::create(&work).map_err(super::state_error)?;
        let mut config = self.launch_config(
            (environment.executable(), environment.library_directory()),
            &weights,
            &ContextCapacity::configured(u64::from(context_tokens)),
            work,
            gpus,
        );
        config.idle_timeout_seconds = 0;
        // The probe judges its own loads; production's health is not its.
        config.allow_partial_offload = partial_offload;
        if partial_offload && u64::from(context_tokens) == quip_types::FULL_CONTEXT_TOKENS {
            config.output_tokens = quip_types::FULL_CONTEXT_OUTPUT;
        }
        config.health = None;
        let mut router = launch(config, preset).await.map_err(|error| match error {
            LlamaError::GpuRefused(refusal) => ProbeStartError::Refused(refusal),
            error => super::state_error(error).into(),
        })?;
        router.store_lease = Some(lease);
        Ok(router)
    }

    /// The execution profile without a generation. Its compaction policy is
    /// the model's limit and the largest output a launch can stage, the
    /// backend's maximum; each route carries the ceiling of the generation
    /// it reaches.
    pub(crate) fn execution(&self, endpoint: EndpointConfig) -> RuntimeResult<ExecutionConfig> {
        self.execution_serving(endpoint, &[])
    }

    fn execution_serving(
        &self,
        endpoint: EndpointConfig,
        others: &[OtherModel],
    ) -> RuntimeResult<ExecutionConfig> {
        let backend = BackendModels::llama(&self.managed, self.catalog)
            .serving(others.iter().map(|model| (model.id().into(), None)));
        let mut config = ExecutionConfig::for_backend(endpoint, backend, self.exec_helper.clone())?;
        // A verified installation can use a different tier from setup, and
        // each additional model has its own receipt.
        for row in Arc::make_mut(&mut config.chat_models) {
            let (entry, tier) = if row.id == self.catalog.id {
                (self.catalog, self.tier)
            } else if let Some(other) = others.iter().find(|other| other.id() == row.id) {
                (other.plan.catalog, other.weights.tier)
            } else {
                continue;
            };
            row.name = crate::models::storage::linux_tier_name(entry, tier.id).into();
        }
        config.other_capacity = others
            .iter()
            .map(|model| (model.id().into(), model.capacity.clone()))
            .collect();
        config.max_active_runs = self.managed.max_active_runs;
        self.settings
            .apply_execution_preferences(&mut config, self.managed.replay_thinking);
        Ok(config)
    }
}

/// Whether process `pid` runs a llama.cpp server provisioned under
/// `state_dir`: a managed router or its model worker, which runs the
/// router's own executable. A probe stops them before it measures. The
/// kernel's `/proc/<pid>/exe` link names the executable, which only the
/// user's own processes let Quip read; without `/proc` nothing matches.
pub fn runs_managed_llama(state_dir: &Path, pid: u32) -> bool {
    let Ok(environments) = state_dir.join(ENVIRONMENTS).canonicalize() else {
        return false;
    };
    std::fs::read_link(format!("/proc/{pid}/exe"))
        .is_ok_and(|executable| executable.starts_with(&environments))
}

/// This host against the RTX 4090 qualification profile: x86_64 Linux,
/// 60 GiB of system RAM and a qualified GPU, or with `options` any GPU that
/// meets the requirements, among those `choice` includes, with every unmet
/// requirement and every notice, such as a GPU that drives a display.
pub fn candidate_host(options: EligibilityOptions, choice: &GpuChoice) -> Eligibility {
    Eligibility::llama(&HostFacts::detect(), &NvidiaSmi::system(), options, choice)
}

/// Check the RTX 4090 qualification profile before downloads, on every GPU
/// the host lists. The eligible outcome carries the notices for the caller
/// to show; the error lists every unmet requirement with the required and
/// found values. Whether the saved `capacity.gpus` leaves a GPU the model
/// can use is the engine launch's to report.
pub fn check_candidate_host(options: EligibilityOptions) -> std::io::Result<Eligibility> {
    candidate_host(options, &GpuChoice::All)
        .into_result()
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::Unsupported, error))
}

#[cfg(test)]
impl ManagedLlamaPlan {
    /// A plan for `managed` with the canonical private `config_dir` and
    /// `state_dir`, whose weights are sparse files recorded as verified, and
    /// its settings. `exec_helper` runs tools.
    pub(crate) fn fixture(
        config_dir: PathBuf,
        state_dir: PathBuf,
        managed: ManagedLlamaSettings,
        exec_helper: PathBuf,
    ) -> (Self, Settings) {
        let settings = Settings {
            execution: ExecutionSettings::ManagedLlamaCpp(managed.clone()),
            ..Settings::default()
        };
        let catalog = catalog_entry(&managed.model).unwrap();
        let weights = settings
            .model_storage
            .destination(&config_dir, catalog.id)
            .unwrap();
        llama_weights::sparse_verified_fixture(&config_dir, catalog.id, &weights);
        let plan = Self {
            build: linux_provision::Build::for_state(&state_dir, catalog),
            settings: settings.clone(),
            managed,
            catalog,
            config_dir,
            state_dir,
            exec_helper,
            tier: GgufTier::setup(catalog),
            host_notices: Vec::new(),
            host: std::sync::Arc::new(HostFacts::detect),
            health: None,
            gpu_choice: Arc::new(GpuChoiceReader::new(None, GpuChoice::All)),
            inventory: {
                use crate::capacity::host::gpu::tests::{FIRST, FakeGpus, device};
                Arc::new(FakeGpus {
                    devices: vec![device(
                        FIRST,
                        "NVIDIA GeForce RTX 4090",
                        "8.9",
                        24_564,
                        "595.91.07",
                    )],
                    details: Some(Vec::new()),
                    ..FakeGpus::default()
                })
            },
            launch: None,
            #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
            reviewed_pair: None,
            #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
            copy_runtime: None,
        };
        (plan, settings)
    }

    /// Start production routers with `launch`.
    #[cfg(target_os = "linux")]
    pub(crate) fn with_launch(mut self, launch: RouterLaunch) -> Self {
        self.launch = Some(Arc::new(move |config, others, stores, worker| {
            assert_eq!(worker, LinuxLayout::default());
            launch(config, others, stores)
        }));
        self
    }

    /// The plan with `capacity` as the `[capacity]` settings.
    #[cfg(target_os = "linux")]
    pub(crate) fn with_capacity(mut self, capacity: crate::settings::CapacitySettings) -> Self {
        self.settings.capacity = capacity;
        self
    }

    /// The plan reading `[capacity] gpus` with `reader`.
    pub(crate) fn with_gpu_choice(mut self, reader: GpuChoiceReader) -> Self {
        self.gpu_choice = Arc::new(reader);
        self
    }

    /// The plan reading the GPU inventory from `inventory` at each launch.
    pub(crate) fn with_inventory(mut self, inventory: Arc<dyn GpuInventory>) -> Self {
        self.inventory = inventory;
        self
    }

    /// The plan reading the host facts with `host`.
    pub(crate) fn with_host(mut self, host: ReadHostFacts) -> Self {
        self.host = host;
        self
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
impl LaunchedGpus {
    // Only touch the private rollback snapshot. A new solo interval
    // starts at publication, even if restoring the router takes a while.
    pub(super) fn after_failed_launch(mut self) -> Self {
        if let Some(last @ Recovery::Single { .. }) = self.recovery.as_deref_mut() {
            *last = Recovery::choose(Some(last), true, tokio::time::Instant::now());
        }
        self
    }

    pub(super) fn published(&mut self, now: tokio::time::Instant) {
        if let Some(recovery) = self.recovery.as_deref_mut() {
            recovery.published(now);
        }
    }

    #[cfg(test)]
    pub(super) fn constrain_for_test(&mut self) {
        let recovery = self.recovery.take().unwrap();
        self.recovery = Some(Box::new(
            (*recovery).constrained(recovery::Retry::MoreSlots),
        ));
    }

    #[cfg(test)]
    pub(super) fn expire_for_test(&mut self) {
        let Some(Recovery::Single { retry_at, .. }) = self.recovery.as_deref_mut() else {
            panic!("solo cooldown")
        };
        *retry_at = Some(tokio::time::Instant::now());
    }
}

#[cfg(test)]
mod tests {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    mod fixed_pair;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    mod overlap;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    mod paired;
    use super::*;
    use crate::capacity::CapacityTarget;
    use std::os::unix::fs::DirBuilderExt;

    /// A process running an executable copied into a provisioned
    /// environment is a managed llama.cpp process; one running the same
    /// program from elsewhere is not.
    #[cfg(target_os = "linux")]
    #[test]
    fn only_processes_running_a_provisioned_executable_are_managed_llama() {
        use std::{
            os::unix::fs::PermissionsExt,
            process::{Child, Command},
        };
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state with spaces");
        let environment = state.join(ENVIRONMENTS).join("environment-1");
        std::fs::create_dir_all(&environment).unwrap();
        let system = std::path::Path::new("/bin/sleep").canonicalize().unwrap();
        let copied = environment.join("llama-server");
        std::fs::copy(&system, &copied).unwrap();
        std::fs::set_permissions(&copied, std::fs::Permissions::from_mode(0o700)).unwrap();
        let spawn = |program: &Path| -> Child {
            // Another test's fork can briefly hold the copy open for
            // writing, which refuses its execution.
            for _ in 0..100 {
                match Command::new(program).arg("30").spawn() {
                    Err(error)
                        if error.raw_os_error()
                            == Some(rustix::io::Errno::TXTBSY.raw_os_error()) =>
                    {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    spawned => return spawned.unwrap(),
                }
            }
            panic!("{} stayed busy", program.display());
        };
        let mut managed = spawn(&copied);
        let mut other = spawn(&system);
        assert!(runs_managed_llama(&state, managed.id()));
        assert!(!runs_managed_llama(&state, other.id()));
        assert!(!runs_managed_llama(
            &root.path().join("elsewhere"),
            managed.id()
        ));
        for child in [&mut managed, &mut other] {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        // An exited process matches nothing.
        assert!(!runs_managed_llama(&state, managed.id()));
    }

    fn private(path: PathBuf) -> PathBuf {
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        path.canonicalize().unwrap()
    }

    /// A plan for `managed` whose weights are sparse files recorded as
    /// verified, with its settings.
    fn fixture_plan(root: &Path, managed: ManagedLlamaSettings) -> (ManagedLlamaPlan, Settings) {
        ManagedLlamaPlan::fixture(
            private(root.join("config")),
            private(root.join("state with spaces")),
            managed,
            "/fixture/quip-exec".into(),
        )
    }

    #[test]
    fn setup_upgrades_a_mixed_inventory_without_reusing_an_earlier_measurement() {
        use crate::capacity::{ReceiptLookup, host::gpu::tests::FIRST};
        use linux_provision::Build;

        let root = tempfile::tempdir().unwrap();
        let (plan, settings) = fixture_plan(root.path(), Default::default());
        let mut plan = on_gpus(plan, &[FIRST]);
        let paths = RuntimePaths::new(&plan.state_dir, &plan.config_dir).unwrap();
        let environments = paths.state.join(ENVIRONMENTS);
        let primary = plan.catalog;
        let setup_build = || {
            Build::for_setup(
                primary,
                &settings.model_storage,
                &paths.config,
                &paths.state,
            )
        };
        let old = linux_provision::sparse_installed_fixture(&environments);
        assert_eq!(setup_build(), Build::B13085);
        let previous = measure_on(&plan, 65_536);
        let companion = "muse-glimmer-1-5-standard";
        let directory = settings
            .model_storage
            .destination(&paths.config, companion)
            .unwrap();
        llama_weights::sparse_verified_fixture(&paths.config, companion, &directory);
        assert_eq!(setup_build(), Build::B13805);
        let gpus = plan.read_gpus_now();
        assert_eq!(plan.verified_inputs().unwrap().0, old);
        assert!(plan.others(&paths.state, &gpus, None).is_empty());
        let offline = || {
            settings
                .chat_model_catalog_on(&paths, &gpus.host)
                .unwrap()
                .models
        };
        assert_eq!(offline().len(), 1);

        let current = linux_provision::sparse_build_fixture(&environments, setup_build());
        plan.build = Build::for_state(&paths.state, primary);
        assert_eq!(plan.build, Build::B13805);
        assert_eq!(plan.verified_inputs().unwrap().0, current);
        assert!(matches!(
            next_receipt(&plan), ReceiptLookup::Stale { receipt, .. } if receipt == previous
        ));
        assert_eq!(plan.resolve(&paths.state).measured, None);
        let target =
            CapacityTarget::for_runtime_on(&settings, &paths, &gpus.host, &gpus.facts()).unwrap();
        assert_eq!(plan.capacity_target(plan.tier).unwrap(), target);
        assert!(
            target
                .profile
                .backend_revision
                .starts_with(Build::B13805.revision())
        );
        let others = plan.others(&paths.state, &gpus, None);
        assert_eq!(others.len(), 1);
        assert_eq!(others[0].id(), companion);
        assert_eq!(others[0].plan.verified_inputs().unwrap().0, current);
        assert!(
            others[0]
                .target
                .profile
                .backend_revision
                .starts_with(Build::B13805.revision())
        );
        assert_eq!(offline().len(), 2);
    }

    #[test]
    fn each_new_linux_tier_stages_its_own_weights_projector_and_capacity_profile() {
        use crate::capacity::host::gpu::tests::{FIRST, SECOND};
        use linux_provision::Build;
        use quip_models::catalog::{MODEL_CATALOG, MUSE_FAMILY, NANO_FAMILY, linux_setup_tier};

        for entry in MODEL_CATALOG
            .iter()
            .filter(|e| matches!(e.family, MUSE_FAMILY | NANO_FAMILY))
        {
            let root = tempfile::tempdir().unwrap();
            let (plan, _) = fixture_plan(
                root.path(),
                ManagedLlamaSettings {
                    model: entry.id.into(),
                    ..Default::default()
                },
            );
            let plan = on_gpus(plan, &[FIRST, SECOND]);
            let environments = plan.state_dir.join(ENVIRONMENTS);
            linux_provision::sparse_installed_fixture(&environments);
            assert_eq!(plan.build, Build::B13805);
            assert!(plan.verified_inputs().is_err());
            let expected = linux_provision::sparse_build_fixture(&environments, plan.build);
            let (server, weights) = plan.verified_inputs().unwrap();
            assert_eq!(server, expected);
            assert_eq!(weights.tier.id, linux_setup_tier(entry).id);
            let gpus = plan.read_gpus_now();
            let target = plan.capacity_target(weights.tier).unwrap();
            let config = plan.launch_config(
                (server.executable(), server.library_directory()),
                &weights,
                &plan.resolve(&plan.state_dir),
                private(private(root.path().join("lease")).join("generation")),
                gpus.reading,
            );
            let files = weights.tier.files;
            assert_eq!(config.weights, weights.directory.join(files.weights));
            assert_eq!(
                config.projector,
                Some(weights.directory.join(files.projector.unwrap()))
            );
            assert_eq!(config.backend, plan.build.environment_identity());
            let (preset, visible, digest) = config.staged_on_gpus().unwrap();
            assert_eq!(visible, format!("{FIRST},{SECOND}"));
            assert!(preset.contains("device = CUDA0,CUDA1\nsplit-mode = layer\ntensor-split = "));
            assert!(preset.contains(&format!(
                "[{}]\nmodel = weights/{}\n",
                entry.id, files.weights
            )));
            assert!(preset.contains("mmproj = projector.gguf\n"));
            assert!(preset.contains("spec-type = none\n"));
            let (_, named) = target
                .profile
                .backend_revision
                .split_once(" preset:")
                .unwrap();
            assert_eq!(&named[..8], &digest.strip_prefix("sha256:").unwrap()[..8]);
        }
    }

    #[test]
    fn the_engine_plan_and_the_installation_name_the_verified_tier() {
        let root = tempfile::tempdir().unwrap();
        let (plan, _) = two_gpu_plan(root.path(), two_rtx_4090s());
        let settings = &plan.settings;
        // The launch reads the inventory and populates the cache that
        // the installation uses to identify the same GPU set.
        let reading = plan.read_gpus_now();
        let host = &reading.host;
        assert_eq!(reading.facts().known().unwrap().used.len(), 2);
        let config_dir = plan.config_dir.clone();
        let catalog = plan.catalog;
        let weights = settings
            .model_storage
            .destination(&config_dir, catalog.id)
            .unwrap();
        let verified = plan.verified_weights().unwrap();
        assert_eq!(verified.directory, weights.canonicalize().unwrap());
        assert_eq!(verified.tier, GgufTier::setup(catalog));
        let paths = RuntimePaths {
            remote: false,
            launch: Default::default(),
            state: plan.state_dir.clone(),
            config: config_dir,
        };
        let installed = CapacityTarget::for_installation_on(
            settings,
            &paths.config,
            host,
            &GpuFacts::cached_for(settings, &paths.state, host),
        )
        .unwrap();
        assert_eq!(
            plan.capacity_target(verified.tier).as_ref(),
            Some(&installed)
        );
        assert_eq!(
            installed,
            CapacityTarget::llama(&plan.managed, verified.tier, host, false, &reading.facts())
                .unwrap()
        );

        // Changed weights fail verification, and the plan refuses them.
        std::fs::OpenOptions::new()
            .write(true)
            .open(weights.join(verified.tier.files.projector.unwrap()))
            .unwrap()
            .set_len(1)
            .unwrap();
        assert!(plan.verified_weights().is_err());
    }

    /// Each launch stages the `ctx-size` and `predict` of the receipt saved
    /// before it, so a new measurement applies at the next engine start
    /// without a daemon restart.
    #[test]
    fn each_launch_stages_the_context_and_output_of_the_latest_receipt() {
        let root = tempfile::tempdir().unwrap();
        let runtime = private(root.path().join("runtime"));
        let executable = runtime.join("llama-server");
        std::fs::write(&executable, []).unwrap();
        let mut launches = 0;
        let mut stage = |plan: &ManagedLlamaPlan| {
            // Each staging takes its own lease directory, so a lease that a
            // parallel test's fork still holds cannot refuse the next one.
            launches += 1;
            let lease = private(root.path().join(format!("launch-{launches}")));
            let work = private(lease.join("generation-1"));
            let capacity = plan.resolve(&plan.state_dir);
            let preset = plan
                .launch_config(
                    (&executable, &runtime),
                    &plan.verified_weights().unwrap(),
                    &capacity,
                    work,
                    None,
                )
                .staged_preset();
            preset
                .lines()
                .filter(|line| line.starts_with("ctx-size") || line.starts_with("predict"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let (plan, _) = fixture_plan(
            &private(root.path().join("automatic")),
            ManagedLlamaSettings::default(),
        );

        // Without a receipt, the shipped default context.
        assert_eq!(stage(&plan), "ctx-size = 131072\npredict = 16384");
        measure(&plan, 184_320);
        assert_eq!(stage(&plan), "ctx-size = 184320\npredict = 23040");
        measure(&plan, 524_288);
        assert_eq!(stage(&plan), "ctx-size = 524288\npredict = 32768");

        // An output pin wins over the derived limit.
        let pinned = ManagedLlamaSettings {
            output_tokens: Some(1_024),
            ..ManagedLlamaSettings::default()
        };
        let (plan, _) = fixture_plan(&private(root.path().join("pinned")), pinned);
        measure(&plan, 184_320);
        assert_eq!(stage(&plan), "ctx-size = 184320\npredict = 1024");
    }

    /// Production routers, probe routers and the probe's sampler load on
    /// the GPU one reading sorts with the GPU options of the saved
    /// settings, so a GPU setup accepted with `--allow-unqualified-gpu` is
    /// the one each of them uses.
    #[tokio::test]
    async fn routers_and_the_probe_load_on_the_gpu_the_settings_allow() {
        use crate::capacity::host::gpu::tests::{FIRST, FakeGpus, device};
        let root = tempfile::tempdir().unwrap();
        let runtime = private(root.path().join("runtime"));
        let executable = runtime.join("llama-server");
        std::fs::write(&executable, []).unwrap();
        for allow_unqualified_gpu in [false, true] {
            let managed = ManagedLlamaSettings {
                allow_unqualified_gpu,
                ..ManagedLlamaSettings::default()
            };
            let name = format!("allow-{allow_unqualified_gpu}");
            let (plan, _) = fixture_plan(&private(root.path().join(&name)), managed);
            let plan = plan.with_inventory(Arc::new(FakeGpus {
                devices: vec![device(
                    FIRST,
                    "NVIDIA RTX 6000 Ada Generation",
                    "8.9",
                    49_140,
                    "595.91.07",
                )],
                ..FakeGpus::default()
            }));
            let used = |reading: Option<Arc<DetectedGpus>>| {
                reading.unwrap().selection.launched().first().map(|gpu| {
                    assert!(gpu.unqualified);
                    gpu.device.uuid.clone()
                })
            };
            let expected = allow_unqualified_gpu.then(|| FIRST.to_owned());
            let work = private(root.path().join(format!("{name}-generation")));
            let config = plan.launch_config(
                (&executable, &runtime),
                &plan.verified_weights().unwrap(),
                &plan.resolve(&plan.state_dir),
                work,
                plan.read_gpus().await.reading,
            );
            assert_eq!(used(config.gpu_reading), expected);
            let (_, probed) = plan.probe_target().await.unwrap();
            assert_eq!(used(probed.reading), expected);
        }
    }

    /// Each launch reads `capacity.gpus` from the settings file, so
    /// production routers and the probe's GPU follow a saved change without
    /// a daemon restart. A file that cannot be read keeps the choice read
    /// last.
    #[tokio::test]
    async fn each_launch_reads_the_saved_gpu_choice_and_keeps_the_last_one_it_could_read() {
        const FIRST: &str = "GPU-e97ced9a-8975-3c69-2ee4-b5506c58b591";
        const SECOND: &str = "GPU-f3a81c52-1d2e-4f7a-9c11-2e5d6f708192";
        let root = tempfile::tempdir().unwrap();
        let runtime = private(root.path().join("runtime"));
        let executable = runtime.join("llama-server");
        std::fs::write(&executable, []).unwrap();
        let (plan, settings) = fixture_plan(
            &private(root.path().join("plan")),
            ManagedLlamaSettings::default(),
        );
        let config_dir = private(root.path().join("config with spaces"));
        let store = SettingsStore::open(&config_dir).unwrap();
        store.initialize(settings).unwrap();
        let plan = plan.with_gpu_choice(GpuChoiceReader::new(Some(store.clone()), GpuChoice::All));
        let launched = |plan: &ManagedLlamaPlan, name: &str| {
            plan.launch_config(
                (&executable, &runtime),
                &plan.verified_weights().unwrap(),
                &plan.resolve(&plan.state_dir),
                private(root.path().join(name)),
                plan.read_gpus_now().reading,
            )
            .gpu_reading
            .unwrap()
            .choice
            .clone()
        };
        assert_eq!(launched(&plan, "first"), GpuChoice::All);

        let save = |value: Option<&str>| {
            let current = store.load().unwrap();
            store.set(&current.stamp, "capacity.gpus", value).unwrap();
        };
        save(Some(&format!("[\"{SECOND}\"]")));
        let second = GpuChoice::Listed(vec![SECOND.into()]);
        assert_eq!(launched(&plan, "second"), second);
        let (_, probed) = plan.probe_target().await.unwrap();
        assert_eq!(probed.reading.unwrap().choice, second);

        // A hand edit the settings refuse keeps the choice read last.
        let file = config_dir.join("settings.toml");
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, text.replace(SECOND, "GPU-0b3c")).unwrap();
        assert_eq!(launched(&plan, "invalid"), second);
        std::fs::write(&file, text.replace(SECOND, FIRST)).unwrap();
        assert_eq!(
            launched(&plan, "fixed"),
            GpuChoice::Listed(vec![FIRST.into()])
        );
        std::fs::remove_file(&file).unwrap();
        assert_eq!(
            launched(&plan, "missing"),
            GpuChoice::Listed(vec![FIRST.into()])
        );
    }

    /// Every GPU of two RTX 4090s splits the model 20 and 22 layer slots
    /// across both, in CUDA order, and the capacity profile names the
    /// preset the launch stages, so a receipt measured with it applies to
    /// it. One chosen GPU stages today's preset.
    #[tokio::test]
    async fn every_gpu_of_two_stages_the_split_the_capacity_profile_names() {
        use crate::capacity::host::gpu::tests::{FIRST, SECOND, indexed};
        let root = tempfile::tempdir().unwrap();
        let runtime = private(root.path().join("runtime"));
        let executable = runtime.join("llama-server");
        std::fs::write(&executable, []).unwrap();
        // A split has a fixed CUDA order even when GPU 1 would win
        // a tie between two independent one-card candidates.
        let mut inventory = two_rtx_4090s();
        inventory.details = Some(vec![indexed(FIRST, 0), indexed(SECOND, 1)]);
        let (plan, store) = two_gpu_plan(root.path(), inventory);
        let staged = |name: &str| {
            let gpus = plan.read_gpus_now();
            let target = plan
                .capacity_target_on(plan.tier, &gpus.host, &gpus.facts())
                .unwrap();
            // Each staging takes its own lease directory.
            let lease = private(root.path().join(name));
            let config = plan.launch_config(
                (&executable, &runtime),
                &plan.verified_weights().unwrap(),
                &plan.resolve(&plan.state_dir),
                private(lease.join("generation-1")),
                gpus.reading,
            );
            let (preset, visible, digest) = config.staged_on_gpus().unwrap();
            let (_, named) = target
                .profile
                .backend_revision
                .split_once(" preset:")
                .unwrap();
            assert_eq!(&named[..8], &digest.strip_prefix("sha256:").unwrap()[..8]);
            (preset, visible)
        };
        let (preset, visible) = staged("both");
        assert_eq!(visible, format!("{FIRST},{SECOND}"));
        assert!(
            preset.ends_with(
                "device = CUDA0,CUDA1\nsplit-mode = layer\ntensor-split = 20,22\n\
                 n-gpu-layers = all\nfit = off\noverride-tensor = ^quip-no-match$=CUDA0\n"
            ),
            "{preset}"
        );
        choose(&store, Some(&format!("[\"{SECOND}\"]")));
        let (preset, visible) = staged("second");
        assert_eq!(visible, SECOND);
        choose(
            &store,
            Some(&format!(r#"{{ "{FIRST}" = 1, "{SECOND}" = 100 }}"#)),
        );
        let (subset, retained) = staged("subset");
        assert_eq!(retained, visible);
        assert_eq!(subset, preset);
        assert!(
            preset.ends_with("device = CUDA0\nn-gpu-layers = all\nfit = off\n"),
            "{preset}"
        );
    }

    /// A two-GPU host whose legacy GPU is `FIRST`, with the settings in
    /// `store` and the GPU inventory `inventory`.
    fn two_gpu_host() -> HostFacts {
        use crate::capacity::host::{
            LinuxFacts, PlatformFacts,
            gpu::tests::{FIRST, SECOND},
            linux::KernelGpu,
        };
        HostFacts {
            os: "linux".into(),
            arch: "x86_64".into(),
            platform: PlatformFacts::Linux(LinuxFacts {
                memory_total_kib: Some(65_520_244),
                cpu: None,
                gpus: [FIRST, SECOND]
                    .into_iter()
                    .map(|uuid| KernelGpu {
                        model: "NVIDIA GeForce RTX 4090".into(),
                        uuid: Some(uuid.into()),
                    })
                    .collect(),
                driver: Some("595.91.07".into()),
            }),
        }
    }

    fn two_gpu_plan(
        root: &Path,
        inventory: crate::capacity::host::gpu::tests::FakeGpus,
    ) -> (ManagedLlamaPlan, SettingsStore) {
        let (plan, settings) =
            fixture_plan(&private(root.join("plan")), ManagedLlamaSettings::default());
        let store = SettingsStore::open(private(root.join("config"))).unwrap();
        store.initialize(settings).unwrap();
        let host = two_gpu_host();
        let plan = plan
            .with_host(Arc::new(move || host.clone()))
            .with_inventory(Arc::new(inventory))
            .with_gpu_choice(GpuChoiceReader::new(Some(store.clone()), GpuChoice::All));
        (plan, store)
    }

    /// Two RTX 4090s, as `nvidia-smi` lists them.
    fn two_rtx_4090s() -> crate::capacity::host::gpu::tests::FakeGpus {
        use crate::capacity::host::gpu::tests::{FIRST, FakeGpus, SECOND, device};
        let rtx_4090 = |uuid| device(uuid, "NVIDIA GeForce RTX 4090", "8.9", 24_564, "595.91.07");
        FakeGpus {
            devices: vec![rtx_4090(FIRST), rtx_4090(SECOND)],
            details: Some(Vec::new()),
            ..FakeGpus::default()
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    impl ManagedLlamaPlan {
        pub(in crate::engine) fn with_worker_launch(mut self, launch: WorkerLaunch) -> Self {
            self.launch = Some(launch);
            self
        }

        pub(in crate::engine) fn with_cold_pair(self) -> Self {
            use crate::capacity::host::{
                PlatformFacts,
                gpu::{
                    GpuFreeMemory,
                    tests::{FIRST, SECOND, indexed},
                },
            };
            let mut inventory = two_rtx_4090s();
            inventory.details = Some(vec![indexed(FIRST, 0), indexed(SECOND, 1)]);
            inventory.free = [FIRST, SECOND]
                .into_iter()
                .map(|uuid| GpuFreeMemory {
                    uuid: uuid.into(),
                    free_mib: Some(24_564),
                })
                .collect();
            let mut host = two_gpu_host();
            let PlatformFacts::Linux(linux) = &mut host.platform else {
                unreachable!()
            };
            linux.cpu = Some("fixture cpu".into());
            self.with_host(Arc::new(move || host.clone()))
                .with_inventory(Arc::new(inventory))
        }

        /// Verified primary and a single-slot companion on the same fake router.
        pub(in crate::engine) fn pair_for_controller(
            root: &Path,
            other: &str,
            launch: WorkerLaunch,
        ) -> (Self, RuntimePaths, crate::capacity::CapacityReceipt) {
            use crate::capacity::{
                elastic::{
                    Layout,
                    pair_check::{Launch, tests::install_fixture},
                },
                host::PlatformFacts,
            };
            let (plan, _) = two_gpu_plan(root, two_rtx_4090s());
            let mut host = (plan.host)();
            let PlatformFacts::Linux(linux) = &mut host.platform else {
                unreachable!()
            };
            linux.cpu = Some("fixture cpu".into());
            let mut plan = plan.with_host(Arc::new(move || host.clone()));
            let paths = RuntimePaths::new(&plan.state_dir, &plan.config_dir).unwrap();
            linux_provision::sparse_installed_fixture(&paths.state.join(ENVIRONMENTS));
            let directory = plan
                .settings
                .model_storage
                .destination(&paths.config, other)
                .unwrap();
            llama_weights::sparse_verified_fixture(&paths.config, other, &directory);
            let receipt = measure_on(&plan, 262_144);
            let gpus = plan.read_gpus_now();
            let (capacity, _, resolution) = plan.resolve_launch(&plan.state_dir, plan.tier, &gpus);
            let (target, earlier) = resolution.unwrap();
            let review = Launch::new(
                &gpus.host,
                gpus.reading.as_deref().unwrap(),
                &target,
                &earlier,
                LinuxLayout::new(2, Layout::Fixed, KvCache::F16).unwrap(),
                plan.launch_limits(&capacity).1,
            )
            .unwrap();
            plan.reviewed_pair = Some(install_fixture(&plan.state_dir, review));
            plan.launch = Some(launch);
            (plan, paths, receipt)
        }
    }

    /// Save `value` as `capacity.gpus` in `store`.
    fn choose(store: &SettingsStore, value: Option<&str>) {
        let current = store.load().unwrap();
        store.set(&current.stamp, "capacity.gpus", value).unwrap();
    }

    #[tokio::test]
    async fn a_running_probe_reads_saved_gpu_changes_without_the_dispatch_watcher() {
        use crate::capacity::host::gpu::tests::{FIRST, SECOND};
        let root = tempfile::tempdir().unwrap();
        let (plan, store) = two_gpu_plan(root.path(), two_rtx_4090s());
        let check = plan.probe_choice_check(plan.read_gpus().await.reading.as_deref());
        assert!(check());
        choose(&store, Some(&format!(r#"["{FIRST}"]"#)));
        assert!(!check());
        let one = plan.probe_choice_check(plan.read_gpus().await.reading.as_deref());
        assert!(one());
        choose(
            &store,
            Some(&format!(r#"{{ "{FIRST}" = 100, "{SECOND}" = 90 }}"#)),
        );
        let pair = plan.probe_choice_check(plan.read_gpus().await.reading.as_deref());
        assert!(pair());
        choose(
            &store,
            Some(&format!(r#"{{ "{FIRST}" = 100, "{SECOND}" = 75 }}"#)),
        );
        assert!(!pair());
    }

    #[tokio::test]
    async fn changing_one_cards_budget_invalidates_the_previous_profile() {
        use crate::capacity::host::gpu::tests::{FIRST, SECOND};
        let root = tempfile::tempdir().unwrap();
        let (plan, _) = two_gpu_plan(root.path(), two_rtx_4090s());
        let mut revisions = std::collections::BTreeSet::new();
        for percent in [100, 95, 60] {
            let choice =
                GpuChoice::budgets([(FIRST.to_owned(), 100), (SECOND.to_owned(), percent)].into());
            let reading = plan.read_choice(choice.clone()).await;
            let facts = reading.facts();
            let set = facts.known().unwrap();
            assert_eq!(set.memory_total_mib, vec![Some(24_564); 2]);
            assert_eq!(set.limits.is_some(), percent < 100);
            assert_eq!(reading.capped(None), percent < 100);
            let cached =
                GpuSetFacts::cached(&plan.state_dir, &reading.host, plan.gpu_options(), &choice);
            assert_eq!(cached, facts);
            let target = plan
                .capacity_target_on(plan.tier, &reading.host, &facts)
                .unwrap();
            assert!(revisions.insert(target.profile.backend_revision));
        }
    }

    #[tokio::test]
    async fn a_skipped_budget_keeps_its_policy_but_uses_the_single_card_receipt() {
        use crate::capacity::{
            ReceiptLookup,
            host::gpu::tests::{FIRST, SECOND},
        };
        for (kept, skipped) in [(FIRST, SECOND), (SECOND, FIRST)] {
            let root = tempfile::tempdir().unwrap();
            let (plan, store) = two_gpu_plan(root.path(), two_rtx_4090s());
            let select = |id: &str| choose(&store, Some(&format!(r#"["{id}"]"#)));
            select(kept);
            let singleton = plan.read_gpus().await.facts();
            let measured = measure_on(&plan, 131_072);
            let edit = format!(r#"{{ "{kept}" = 100, "{skipped}" = 1 }}"#);
            choose(&store, Some(&edit));
            let (target, launch) = plan.probe_target().await.unwrap();
            let raw = plan.saved_choice();
            let reading = launch.reading.as_deref().unwrap();
            assert_eq!(reading.choice, raw);
            assert_eq!(reading.facts().used, [kept]);
            assert_eq!(launch.facts(), singleton);
            assert!(launch.capped(None));
            assert_eq!(target.profile, measured.profile);
            assert_eq!(next_receipt(&plan), ReceiptLookup::Matched(measured));
            assert_eq!(
                GpuSetFacts::cached(&plan.state_dir, &launch.host, plan.gpu_options(), &raw),
                singleton
            );
            assert_eq!(plan.cached_choice(&raw).unwrap().facts(), reading.facts());

            let mut snapshot = LaunchedGpus::selected(reading);
            snapshot.limit = Some(131_072);
            assert_eq!(snapshot.launch_choice(), raw);
            let pinned = plan.read_choice(snapshot.launch_choice()).await;
            assert!(pinned.capped(None));
            assert_eq!(pinned.facts(), singleton);
            assert!(pinned.capped(Some(&snapshot)));
            let budgets = plan.gpu_budgets(Some(&snapshot));
            assert_eq!(budgets.len(), 2);
            assert!(
                budgets
                    .iter()
                    .any(|row| row.percent == 1 && row.launched_percent.is_none())
            );
            assert!(
                budgets
                    .iter()
                    .any(|row| row.percent == 100 && row.launched_percent == Some(100))
            );

            select(skipped);
            assert!(!matches!(next_receipt(&plan), ReceiptLookup::Matched(_)));
            choose(&store, None);
            assert!(!matches!(next_receipt(&plan), ReceiptLookup::Matched(_)));
        }
    }

    #[tokio::test]
    async fn a_skipped_budget_prevents_partial_probes_before_or_after_a_save() {
        use crate::capacity::host::gpu::tests::{FIRST, SECOND};
        let root = tempfile::tempdir().unwrap();
        let (plan, store) = two_gpu_plan(root.path(), two_rtx_4090s());
        let paths = RuntimePaths::new(&plan.state_dir, &plan.config_dir).unwrap();
        let probe = plan.begin_probe(&paths, "run-skipped").await.unwrap();
        let unrestricted = format!(r#"["{FIRST}"]"#);
        let limited = format!(r#"{{ "{FIRST}" = 100, "{SECOND}" = 1 }}"#);
        for (before, after) in [(&unrestricted, &limited), (&limited, &unrestricted)] {
            choose(&store, Some(before));
            let reading = plan.read_gpus().await.reading;
            assert_eq!(reading.as_ref().unwrap().facts().used, [FIRST]);
            choose(&store, Some(after));
            let result = plan
                .start_probe_with(&probe, 131_072, true, reading, |_, _| async {
                    panic!("staged a partial probe under a saved limit")
                })
                .await;
            assert!(
                matches!(result, Err(ProbeStartError::Runtime(error)) if error.to_string().contains("Partial offload probes"))
            );
        }
        probe.finish().unwrap();
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[tokio::test]
    async fn an_ordinary_restore_cannot_drop_a_skipped_limit_to_enable_partial_offload() {
        use crate::capacity::host::gpu::tests::{FIRST, SECOND};
        let root = tempfile::tempdir().unwrap();
        let (mut plan, store) = two_gpu_plan(root.path(), two_rtx_4090s());
        let paths = RuntimePaths::new(&plan.state_dir, &plan.config_dir).unwrap();
        linux_provision::sparse_installed_fixture(&paths.state.join(ENVIRONMENTS));
        let edit = format!(r#"{{ "{FIRST}" = 100, "{SECOND}" = 1 }}"#);
        choose(&store, Some(&edit));
        let gpus = plan.read_gpus().await;
        let mut snapshot = LaunchedGpus::selected(gpus.reading.as_deref().unwrap());
        snapshot.limit = Some(131_072);
        assert_eq!(snapshot.used, [FIRST]);
        // A later edit may lift the limit while rollback pins the old placement.
        choose(&store, Some(&format!(r#"["{FIRST}"]"#)));
        for full in [true, false] {
            plan.settings.capacity.allow_partial_offload = !full;
            let Err(error) = plan
                .start_with(&paths, full, Some(&snapshot), None, |_, _, _, _| async {
                    panic!("started a capped offload")
                })
                .await
            else {
                panic!("accepted a capped offload")
            };
            assert!(error.to_string().contains("Partial offload"), "{error}");
        }
    }

    /// The daemon keys a receipt by the GPUs it reads with `nvidia-smi` at
    /// that moment, never by the inventory cache: before any launch has
    /// written the cache, a probe of a GPU other than the legacy one
    /// measures and keys the GPU its routers load on, so choosing the
    /// legacy GPU, or every GPU, which splits the model across both, finds
    /// no receipt. Either of the two 4090s can be the one-card pick, so
    /// each has its own token.
    #[tokio::test]
    async fn the_daemon_keys_receipts_by_the_gpus_it_reads_not_the_cache() {
        use crate::capacity::host::gpu::tests::{FIRST, SECOND};
        let root = tempfile::tempdir().unwrap();
        let (plan, store) = two_gpu_plan(root.path(), two_rtx_4090s());
        choose(&store, Some(&format!("[\"{FIRST}\"]")));
        let legacy = plan.capacity_target(plan.tier).unwrap().profile;
        let (base, first) = legacy.backend_revision.rsplit_once(" gpus:").unwrap();
        assert!(first.starts_with("1-"));
        // The read wrote the cache; remove it, as on a fresh state or one
        // whose cache could not be written.
        let cache = plan.state_dir.join("capacity/gpus.json");
        std::fs::remove_file(&cache).unwrap();

        choose(&store, Some(&format!("[\"{SECOND}\"]")));
        let (target, gpus) = plan.probe_target().await.unwrap();
        assert_eq!(
            target.profile.backend_revision,
            format!("{base} gpus:1-152447ce")
        );
        let reading = gpus.reading.unwrap();
        assert_eq!(reading.selection.launched()[0].device.uuid, SECOND);
        assert!(cache.is_file());
        // The probe's receipt.
        crate::capacity::write_receipt(
            &plan.state_dir,
            &crate::capacity::CapacityReceipt::new(target.profile, 184_320, 1, "fixture probe"),
        )
        .unwrap();
        assert_eq!(plan.next_capacity(&plan.state_dir).await.limit, 184_320);

        // Every GPU splits the model across both, whose measurement this
        // is not, with a preset of its own.
        std::fs::remove_file(&cache).unwrap();
        choose(&store, None);
        let (target, gpus) = plan.probe_target().await.unwrap();
        assert_eq!(gpus.reading.unwrap().selection.launched().len(), 2);
        let (prefix, _) = legacy.backend_revision.rsplit_once(" preset:").unwrap();
        let split = target.profile.backend_revision;
        assert!(split.starts_with(&format!("{prefix} preset:")), "{split}");
        assert!(split.ends_with(" gpus:2-01d2998b"), "{split}");
        assert!(!split.contains(&legacy.backend_revision), "{split}");
        assert_eq!(plan.next_capacity(&plan.state_dir).await.limit, 262_144);
        // Nor is it the legacy GPU's.
        choose(&store, Some(&format!("[\"{FIRST}\"]")));
        let (target, _) = plan.probe_target().await.unwrap();
        assert_eq!(target.profile, legacy);
        assert_eq!(plan.next_capacity(&plan.state_dir).await.limit, 131_072);
    }

    /// When `nvidia-smi` cannot list the GPUs of a host that lists several,
    /// the set is unknown: no receipt applies, not even the legacy GPU's,
    /// and the router gets no reading, so it fails to launch rather than
    /// reading the GPUs again and loading where the receipt was not
    /// measured. A probe then refuses to start.
    #[tokio::test]
    async fn an_unreadable_inventory_applies_no_receipt_and_launches_nothing() {
        use crate::capacity::host::gpu::tests::FakeGpus;
        let root = tempfile::tempdir().unwrap();
        let (plan, _) = two_gpu_plan(root.path(), two_rtx_4090s());
        measure(&plan, 184_320);
        assert_eq!(plan.next_capacity(&plan.state_dir).await.limit, 184_320);

        let plan = plan.with_inventory(Arc::new(FakeGpus {
            devices_error: Some(std::io::ErrorKind::TimedOut),
            ..two_rtx_4090s()
        }));
        let gpus = plan.read_gpus().await;
        assert!(gpus.reading.is_none());
        assert_eq!(gpus.facts(), GpuFacts::Unknown);
        assert_eq!(plan.next_capacity(&plan.state_dir).await.limit, 32_768);
        let (target, _) = plan.probe_target().await.unwrap();
        assert_eq!(target.gpus, GpuFacts::Unknown);
        assert_eq!(
            target.lookup(&plan.state_dir),
            crate::capacity::ReceiptLookup::Missing
        );
    }

    // 2026-12-09T00:00:00Z
    const MEASURED_AT: u64 = 1_796_774_400_000;

    /// `plan` on a host whose driver and kernel module list `uuids` as RTX
    /// 4090s, in that order.
    fn on_gpus(plan: ManagedLlamaPlan, uuids: &[&str]) -> ManagedLlamaPlan {
        use crate::capacity::host::{
            LinuxFacts, PlatformFacts,
            gpu::tests::{FakeGpus, device, indexed},
            linux::KernelGpu,
        };
        let inventory = FakeGpus {
            devices: uuids
                .iter()
                .map(|uuid| device(uuid, "NVIDIA GeForce RTX 4090", "8.9", 24_564, "595.91.07"))
                .collect(),
            details: Some(
                uuids
                    .iter()
                    .zip(0..)
                    .map(|(uuid, index)| indexed(uuid, index))
                    .collect(),
            ),
            ..FakeGpus::default()
        };
        let host = HostFacts {
            os: "linux".into(),
            arch: "x86_64".into(),
            platform: PlatformFacts::Linux(LinuxFacts {
                memory_total_kib: Some(65_520_244),
                cpu: None,
                gpus: uuids
                    .iter()
                    .map(|uuid| KernelGpu {
                        model: "NVIDIA GeForce RTX 4090".into(),
                        uuid: Some((*uuid).into()),
                    })
                    .collect(),
                driver: Some("595.91.07".into()),
            }),
        };
        plan.with_host(Arc::new(move || host.clone()))
            .with_inventory(Arc::new(inventory))
    }

    /// A probe's receipt and report of `tokens` on the plan's host and
    /// GPUs, recorded as an earlier measurement as a probe records it.
    fn measure_on(plan: &ManagedLlamaPlan, tokens: u64) -> crate::capacity::CapacityReceipt {
        use crate::capacity::{
            CapacityReceipt,
            validations::{record_validation, tests::report},
            write_receipt, write_report,
        };
        let gpus = plan.read_gpus_now();
        let facts = gpus.host.fingerprint_facts();
        let target = plan
            .capacity_target_on(plan.tier, &gpus.host, &gpus.facts())
            .unwrap();
        let receipt = CapacityReceipt::new(target.profile, tokens, MEASURED_AT, "fixture probe");
        write_report(&plan.state_dir, &report(&receipt, &facts)).unwrap();
        write_receipt(&plan.state_dir, &receipt).unwrap();
        let used = gpus.facts().known().map(|set| set.used.clone());
        record_validation(
            &plan.state_dir,
            &facts,
            &receipt,
            &facts,
            used.as_deref(),
            true,
        )
        .unwrap();
        receipt
    }

    /// The receipt the plan's next launch would find for its profile.
    fn next_receipt(plan: &ManagedLlamaPlan) -> crate::capacity::ReceiptLookup {
        let gpus = plan.read_gpus_now();
        let profile = plan
            .capacity_target_on(plan.tier, &gpus.host, &gpus.facts())
            .unwrap()
            .profile;
        crate::capacity::read_receipt(&plan.state_dir, &profile)
    }

    /// The method of the receipt that matches the plan's next launch.
    fn current_method(plan: &ManagedLlamaPlan) -> String {
        match next_receipt(plan) {
            crate::capacity::ReceiptLookup::Matched(receipt) => receipt.method,
            other => panic!("{other:?}"),
        }
    }

    /// Adding a GPU to a host with a one-GPU measurement keeps its
    /// context: while both are checked the measurement is a provisional
    /// floor across them, which writes no receipt, and with the new GPU
    /// unchecked it carries over. Unchecking a GPU and checking it again
    /// then restores each measurement without a probe. Only the host that
    /// lists two GPUs names them in the applied record and the summary.
    #[test]
    fn a_launch_restores_carries_over_or_floors_earlier_measurements() {
        use crate::capacity::{
            ReceiptLookup, SubsetFloor,
            host::gpu::tests::{FIRST, SECOND},
            read_receipt,
            validations::{Stored, read_validations},
        };
        let launch = |plan: &ManagedLlamaPlan| {
            let gpus = plan.read_gpus_now();
            let (capacity, applied, staged) =
                plan.resolve_launch(&plan.state_dir, plan.tier, &gpus);
            let (target, earlier) = staged.unwrap();
            validations::apply(
                &plan.state_dir,
                &target,
                &gpus.host.fingerprint_facts(),
                &earlier,
            );
            (capacity, applied.unwrap())
        };
        let root = tempfile::tempdir().unwrap();
        let (plan, store) = two_gpu_plan(root.path(), two_rtx_4090s());
        let state = plan.state_dir.clone();
        let validations = state.join("capacity/llama.cpp-qwen4-abliterated.validations.json");
        let labels = ["GPU 0 (GPU-00000001…)", "GPU 1 (GPU-00000002…)"];

        // One GPU, measured: nothing names it, and nothing else is written.
        let plan = on_gpus(plan, &[FIRST]);
        let single = measure_on(&plan, 327_680);
        let (capacity, applied) = launch(&plan);
        assert_eq!(capacity.limit, 327_680);
        assert!(capacity.gpu_labels.is_empty());
        assert!(applied.gpus.is_empty());
        assert!(
            serde_json::to_value(&applied)
                .unwrap()
                .get("gpus")
                .is_none()
        );
        assert!(!validations.exists());

        // The second card, both checked: a floor, and the receipt stays.
        let plan = on_gpus(plan, &[FIRST, SECOND]);
        let (capacity, applied) = launch(&plan);
        assert_eq!(capacity.limit, 327_680);
        assert_eq!(
            capacity.floor,
            Some(SubsetFloor {
                tokens: 327_680,
                measured_at_ms: MEASURED_AT,
                gpus: 1
            })
        );
        assert_eq!(
            capacity.cause(),
            "measured on 2026-12-09 on 1 GPU; provisional across 2 GPUs until a probe measures \
             them"
        );
        assert_eq!(
            (applied.reason.clone(), applied.receipt_digest),
            (capacity.reason(), None)
        );
        assert_eq!(capacity.gpu_labels, labels);
        assert_eq!(applied.gpus, [FIRST, SECOND]);
        assert_eq!(
            read_receipt(&state, &single.profile),
            ReceiptLookup::Matched(single.clone())
        );
        let Stored::Read(entries) = read_validations(&state, "llama.cpp", "qwen4-abliterated")
        else {
            panic!("no validations");
        };
        assert_eq!(entries[0].receipt(), single);

        // The new card unchecked: the measurement carries over, which the
        // daemon's resolution without a launch shows but does not write.
        choose(&store, Some(&format!("[\"{FIRST}\"]")));
        assert_eq!(plan.resolve(&state).limit, 327_680);
        assert_eq!(
            read_receipt(&state, &single.profile),
            ReceiptLookup::Matched(single.clone())
        );
        let (capacity, applied) = launch(&plan);
        assert_eq!(capacity.limit, 327_680);
        assert_eq!(capacity.cause(), "measured on 2026-12-09");
        assert!(applied.receipt_digest.is_some());
        assert_eq!(
            (capacity.gpu_labels, applied.gpus),
            (vec![labels[0].to_owned()], vec![FIRST.to_owned()])
        );
        assert_eq!(
            current_method(&plan),
            "fixture probe (carried over from the measurement of 2026-12-09; the host now lists \
             more GPUs)"
        );

        // Checked again: the floor, until a probe measures both.
        choose(&store, None);
        assert_eq!(
            launch(&plan).0.floor.map(|floor| floor.tokens),
            Some(327_680)
        );
        measure_on(&plan, 765_952);
        let (capacity, _) = launch(&plan);
        assert_eq!(capacity.limit, 765_952);
        assert_eq!(capacity.cause(), "measured on 2026-12-09 across 2 GPUs");

        // Unchecked and checked again: each is restored without a probe.
        choose(&store, Some(&format!("[\"{FIRST}\"]")));
        assert_eq!(launch(&plan).0.limit, 327_680);
        assert_eq!(
            current_method(&plan),
            "fixture probe (restored from the measurement of 2026-12-09)"
        );
        choose(&store, None);
        let (capacity, applied) = launch(&plan);
        assert_eq!((capacity.limit, capacity.floor), (765_952, None));
        assert!(applied.receipt_digest.is_some());
        assert_eq!(
            current_method(&plan),
            "fixture probe (restored from the measurement of 2026-12-09)"
        );
    }

    /// Start the engine through the path every production start takes and
    /// return the context its router was staged with. The router itself
    /// never starts: the launch fails once it has its configuration.
    async fn staged_start(plan: &ManagedLlamaPlan, paths: &RuntimePaths) -> u32 {
        let mut staged = None;
        let started = plan
            .start_with(paths, false, None, None, |config, _, _, _| {
                staged = Some(config.context_tokens);
                async { Err(LlamaError::Invalid("the test starts no router")) }
            })
            .await;
        assert!(started.is_err());
        staged.expect("the launch had its configuration")
    }

    /// A failed launch cannot replace the last known good receipt and
    /// resolving the next start's capacity writes nothing. Adding a GPU to
    /// a host measured on one stages the stale receipt its floor comes
    /// from, unchecking the new GPU stages the carried-over receipt, and
    /// after a probe of both, unchecking and checking again restores each
    /// receipt without a probe. The router is staged with each context.
    #[tokio::test]
    async fn a_failed_start_keeps_the_receipt_it_would_restore_or_carry_over() {
        use crate::capacity::{
            host::gpu::tests::{FIRST, SECOND},
            receipt_path,
        };
        let root = tempfile::tempdir().unwrap();
        let (plan, store) = two_gpu_plan(root.path(), two_rtx_4090s());
        linux_provision::sparse_installed_fixture(&plan.state_dir.join(ENVIRONMENTS));
        let paths = RuntimePaths::new(plan.state_dir.clone(), plan.config_dir.clone()).unwrap();
        let state = plan.state_dir.clone();
        let validations = state.join("capacity/llama.cpp-qwen4-abliterated.validations.json");
        // The receipt and validations files, which resolving the next
        // start's capacity leaves as they are.
        let records = |plan: &ManagedLlamaPlan| {
            let gpus = plan.read_gpus_now();
            let profile = plan
                .capacity_target_on(plan.tier, &gpus.host, &gpus.facts())
                .unwrap()
                .profile;
            [receipt_path(&state, &profile), validations.clone()]
                .map(|path| std::fs::read(path).ok())
        };
        let resolves_without_writing = async |plan: &ManagedLlamaPlan, tokens| {
            let before = records(plan);
            assert_eq!(plan.next_capacity(&state).await.limit, u64::from(tokens));
            assert_eq!(records(plan), before);
        };

        let checked = async |plan: &ManagedLlamaPlan, tokens| {
            resolves_without_writing(plan, tokens).await;
            let before = records(plan);
            assert_eq!(staged_start(plan, &paths).await, tokens);
            assert_eq!(records(plan), before);
        };
        let plan = on_gpus(plan, &[FIRST]);
        measure_on(&plan, 184_320);
        checked(&plan, 184_320).await;
        let plan = on_gpus(plan, &[FIRST, SECOND]);
        checked(&plan, 262_144).await;
        choose(&store, Some(&format!("[\"{FIRST}\"]")));
        checked(&plan, 184_320).await;
        measure_on(&plan, 184_320);
        choose(&store, None);
        measure_on(&plan, 765_952);
        choose(&store, Some(&format!("[\"{FIRST}\"]")));
        checked(&plan, 184_320).await;
        choose(&store, None);
        checked(&plan, 765_952).await;
    }

    /// Save a measurement of `tokens` for `plan`'s profile on this host.
    fn measure(plan: &ManagedLlamaPlan, tokens: u64) {
        let profile = plan.capacity_target(plan.tier).unwrap().profile;
        crate::capacity::write_receipt(
            &plan.state_dir,
            &crate::capacity::CapacityReceipt::new(profile, tokens, 1, "fixture probe"),
        )
        .unwrap();
    }

    /// A start stages the router's `ctx-size` and routes chats with the
    /// limit of one resolution: the shipped default without a measurement,
    /// and a receipt saved since the last start at the next one. A start
    /// that routed chats with another limit would let them overflow the
    /// router's context instead of compacting.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn each_start_routes_chats_with_the_context_its_router_stages() {
        use crate::{engine::controller::EngineRoutes, execution::GenerationCapacity};
        let root = tempfile::tempdir().unwrap();
        let (plan, _) = fixture_plan(
            &private(root.path().join("plan")),
            ManagedLlamaSettings::default(),
        );
        linux_provision::sparse_installed_fixture(&plan.state_dir.join(ENVIRONMENTS));
        let paths = RuntimePaths::new(plan.state_dir.clone(), plan.config_dir.clone()).unwrap();
        let mut starts = 0;
        let mut start = async || {
            starts += 1;
            let runtime = private(root.path().join(format!("router-{starts}")));
            let (mut config, mut engine) = plan
                .start_with(&paths, false, None, None, |config, _, _, _| {
                    super::super::llama::tests::linux::launch_fixture_router(config, runtime)
                })
                .await
                .unwrap();
            // Earlier generations are pruned once the router is healthy.
            let generations: Vec<_> = std::fs::read_dir(paths.state.join("managed-llama"))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| {
                    path.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("generation-")
                })
                .collect();
            assert_eq!(generations.len(), 1, "{generations:?}");
            let preset = std::fs::read_to_string(generations[0].join("models.ini")).unwrap();
            let staged = preset
                .lines()
                .filter(|line| line.starts_with("ctx-size") || line.starts_with("predict"))
                .collect::<Vec<_>>()
                .join("\n");
            let capacity = std::sync::Arc::new(GenerationCapacity::new(&config));
            // The route's residency reads the model as unloaded once the
            // router's idle release has unloaded it.
            let inference = config.managed_inference.take().unwrap();
            assert_eq!(
                inference.idle(),
                Some(std::time::Duration::from_secs(u64::from(
                    plan.managed.idle_timeout_seconds
                )))
            );
            let routes = EngineRoutes::launched(inference, capacity.clone());
            let route = routes
                .route_model(
                    quip_types::SessionId::new(),
                    None,
                    false,
                    plan.catalog.id,
                    None,
                )
                .await
                .unwrap();
            engine.stop(false).await.unwrap();
            (
                staged,
                capacity.capacity.limit,
                route.context_limit,
                route.context_tokens,
            )
        };

        // A probe directory a crash left goes at the next start.
        let stale = paths.state.join("managed-llama/probe-crashed/generation-1");
        std::os::unix::fs::DirBuilderExt::mode(std::fs::DirBuilder::new().recursive(true), 0o700)
            .create(&stale)
            .unwrap();
        assert_eq!(
            start().await,
            (
                "ctx-size = 131072\npredict = 16384".into(),
                131_072,
                Some(131_072),
                Some(131_072)
            )
        );
        assert!(!stale.parent().unwrap().exists());
        measure(&plan, 184_320);
        assert_eq!(
            start().await,
            (
                "ctx-size = 184320\npredict = 23040".into(),
                184_320,
                Some(184_320),
                Some(184_320)
            )
        );
    }

    /// While the engine is inhibited, chats, `/model` and the display
    /// profile show the capacity its next start would stage.
    #[tokio::test]
    async fn an_inhibited_engine_shows_the_capacity_its_next_start_resolves() {
        use super::super::controller::{EngineController, EnginePlan, INHIBITED, INTENT_FILE};
        let root = tempfile::tempdir().unwrap();
        let (plan, _) = fixture_plan(
            &private(root.path().join("plan")),
            ManagedLlamaSettings::default(),
        );
        measure(&plan, 184_320);
        let paths = RuntimePaths::new(plan.state_dir.clone(), plan.config_dir.clone()).unwrap();
        Directory::open(&paths.state)
            .unwrap()
            .unwrap()
            .write(INTENT_FILE, INHIBITED, || Ok(()))
            .unwrap();
        let (controller, config) =
            EngineController::initialize(&paths, Some(EnginePlan::Llama(plan)), None)
                .await
                .unwrap();
        assert!(!controller.has_process());
        let config = config.unwrap();
        assert_eq!(config.capacity.limit, 184_320);
        let routes = config.engine_routes.unwrap();
        assert!(!routes.is_available());
        let capacity = routes.capacity();
        assert_eq!(
            (
                capacity.capacity.limit,
                capacity.choices.effective(None),
                capacity.display.context_tokens
            ),
            (184_320, 184_320, 184_320)
        );
    }

    /// A saved GPU choice none of whose GPUs the host lists, as after a GPU
    /// was removed, keeps the engine from starting but not the daemon: it
    /// serves with production stopped, as after a failed relaunch. A launch
    /// that fails while the choice is usable still fails the start.
    #[tokio::test]
    async fn an_unusable_gpu_choice_starts_the_daemon_with_the_engine_stopped() {
        use super::super::controller::{EngineController, EnginePlan};
        const GONE: &str = "GPU-0b3c56a1-0000-4000-8000-000000000000";
        let root = tempfile::tempdir().unwrap();
        let (plan, _) = two_gpu_plan(root.path(), two_rtx_4090s());
        let paths = RuntimePaths::new(plan.state_dir.clone(), plan.config_dir.clone()).unwrap();
        // Without a provisioned environment every launch fails.
        let error = EngineController::initialize(&paths, Some(EnginePlan::Llama(plan)), None)
            .await
            .err()
            .expect("a launch without an environment fails");
        assert!(error.to_string().contains("CUDA environment"), "{error}");

        let (plan, store) = two_gpu_plan(&private(root.path().join("gone")), two_rtx_4090s());
        choose(&store, Some(&format!("[\"{GONE}\"]")));
        let paths = RuntimePaths::new(plan.state_dir.clone(), plan.config_dir.clone()).unwrap();
        let (controller, config) =
            EngineController::initialize(&paths, Some(EnginePlan::Llama(plan)), None)
                .await
                .unwrap();
        assert!(!controller.has_process());
        let routes = config.unwrap().engine_routes.unwrap();
        assert!(!routes.is_available());
    }

    #[tokio::test]
    async fn a_probe_never_measures_a_replacement_tier_under_an_old_profile() {
        let root = tempfile::tempdir().unwrap();
        let (mut plan, _) = two_gpu_plan(root.path(), two_rtx_4090s());
        linux_provision::sparse_installed_fixture(&plan.state_dir.join(ENVIRONMENTS));
        let paths = RuntimePaths::new(plan.state_dir.clone(), plan.config_dir.clone()).unwrap();
        let replace = |plan: &ManagedLlamaPlan, tier| {
            let old = plan.verified_weights().unwrap();
            std::fs::remove_file(old.directory.join(old.tier.files.weights)).unwrap();
            std::fs::remove_file(old.directory.join(old.tier.files.projector.unwrap())).unwrap();
            llama_weights::sparse_tier_fixture(
                &paths.config,
                plan.catalog.id,
                &old.directory,
                tier,
            );
        };
        measure(&plan, 184_320);
        let original = plan.probe_target().await.unwrap().0;
        let receipt = crate::capacity::receipt_path(&paths.state, &original.profile);
        let before = std::fs::read(&receipt).unwrap();
        replace(&plan, "Q4_K_M");
        assert!(plan.probe_target().await.is_none());
        assert!(plan.weight_files().is_none());

        // Ordinary launch and its preview both re-read the installed tier.
        let endpoint = EndpointConfig::new("http://127.0.0.1:1/v1/chat/completions").unwrap();
        let next = plan
            .next_execution(endpoint, &paths.state, None)
            .await
            .unwrap();
        assert!(next.capacity.measured.is_none());
        assert_eq!(next.capacity.limit, 262_144);
        assert_eq!(
            u64::from(staged_start(&plan, &paths).await),
            next.capacity.limit
        );

        // Simulate fresh preflight. Check what the probe would launch
        // without starting a router, then replace the files between steps.
        let current = plan.verified_weights().unwrap();
        plan.tier = current.tier;
        let (target, gpus) = plan.probe_target().await.unwrap();
        assert!(target.profile.weights.ends_with(":Q4_K_M"));
        let probe = plan.begin_probe(&paths, "run-tier-change").await.unwrap();
        let mut staged = false;
        let first = plan
            .start_probe_with(&probe, 131_072, false, gpus.reading.clone(), |config, _| {
                let files = current.tier.files;
                assert_eq!(config.weights, current.directory.join(files.weights));
                assert_eq!(
                    config.projector,
                    files.projector.map(|path| current.directory.join(path))
                );
                assert_eq!(config.layer_layout, files.weights_bytes.layer_layout);
                assert_eq!(
                    config.placement,
                    WeightPlacement::full_offload(files.weights_bytes, files.projector_bytes)
                );
                staged = true;
                async { Err(LlamaError::Invalid("the test starts no router")) }
            })
            .await;
        assert!(first.is_err() && staged);
        replace(&plan, "Q3_K_M");
        let second = plan
            .start_probe_with(&probe, 65_536, false, gpus.reading, |_, _| async {
                panic!("staged weights for another profile")
            })
            .await;
        assert!(
            matches!(second, Err(ProbeStartError::Runtime(error)) if error.to_string().contains("weights tier changed"))
        );
        probe.finish().unwrap();
        assert_eq!(std::fs::read(receipt).unwrap(), before);
    }

    /// A probe router start that the GPUs or the system memory refused
    /// keeps the refusal, which the probe defers on, while any other
    /// failure to start stays an error of the runtime.
    #[tokio::test]
    async fn a_refused_probe_router_start_keeps_its_refusal() {
        use crate::capacity::probe::GpuRefusal;
        let root = tempfile::tempdir().unwrap();
        let (plan, _) = fixture_plan(
            &private(root.path().join("plan")),
            ManagedLlamaSettings::default(),
        );
        linux_provision::sparse_installed_fixture(&plan.state_dir.join(ENVIRONMENTS));
        let paths = RuntimePaths::new(plan.state_dir.clone(), plan.config_dir.clone()).unwrap();
        let probe = plan.begin_probe(&paths, "run-refused").await.unwrap();
        let refusal = GpuRefusal::HostMemory {
            available_mib: 17_920,
            need_kib: 19 * 1024 * 1024,
        };
        let refused = plan
            .start_probe_with(&probe, 765_952, false, None, |_, _| {
                let refusal = refusal.clone();
                async move { Err(LlamaError::GpuRefused(refusal)) }
            })
            .await;
        match refused {
            Err(ProbeStartError::Refused(kept)) => assert_eq!(kept, refusal),
            other => panic!("{:?}", other.err()),
        }
        let failed = plan
            .start_probe_with(&probe, 765_952, false, None, |_, _| async {
                Err(LlamaError::StartupTimeout)
            })
            .await;
        assert!(
            matches!(failed, Err(ProbeStartError::Runtime(_))),
            "{:?}",
            failed.err()
        );
        probe.finish().unwrap();
    }

    /// A probe router starts in the probe's directory under the engine
    /// lease, with the production preset at the candidate context, the
    /// memory margin and nice 19, and the probe's directory goes when the
    /// probe ends.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_probe_router_runs_in_the_probe_directory_at_nice_19_with_production_keys() {
        use super::super::llama::tests::linux::{
            launch_fixture_probe_router, launch_fixture_router,
        };
        let root = tempfile::tempdir().unwrap();
        let (plan, _) = fixture_plan(
            &private(root.path().join("plan")),
            ManagedLlamaSettings::default(),
        );
        linux_provision::sparse_installed_fixture(&plan.state_dir.join(ENVIRONMENTS));
        let paths = RuntimePaths::new(plan.state_dir.clone(), plan.config_dir.clone()).unwrap();
        let probe = plan.begin_probe(&paths, "run-9").await.unwrap();
        let runtime = private(root.path().join("probe router"));
        let mut router = plan
            .start_probe_with(&probe, 65_536, false, None, |config, preset| {
                launch_fixture_probe_router(config, preset, runtime)
            })
            .await
            .unwrap();

        let generations: Vec<_> = std::fs::read_dir(probe.directory())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        let [generation] = generations.as_slice() else {
            panic!("one probe generation: {generations:?}");
        };
        let preset = std::fs::read_to_string(generation.join("models.ini")).unwrap();
        assert!(
            preset.contains("ctx-size = 65536\npredict = 8192\n"),
            "{preset}"
        );
        assert!(preset.contains("device = CUDA0\nn-gpu-layers = all\nfit = off\n"));
        assert!(preset.contains("sleep-idle-seconds = -1\n"));
        let arguments = std::fs::read_to_string(generation.join("router-args")).unwrap();
        assert!(
            arguments.contains("--models-memory-margin\n1024\n"),
            "{arguments}"
        );
        assert!(arguments.contains("--no-models-autoload\n"));
        // The router started at the test runner's priority. Under
        // `nice -n 19` it inherits 19 and the check below cannot fail.
        let runner = rustix::process::getpriority_process(None).unwrap();
        if runner >= super::llama::PROBE_NICE {
            eprintln!(
                "the tests run at nice {runner}, so the probe router's nice 19 is inherited and \
                 this check cannot see the change"
            );
        }
        let group = rustix::process::Pid::from_raw(router.pid() as i32).unwrap();
        assert_eq!(
            rustix::process::getpriority_pgrp(Some(group)).unwrap(),
            super::llama::PROBE_NICE
        );

        // Neither a second probe router nor production can start beside the
        // probe router.
        let second = private(root.path().join("second probe router"));
        assert!(
            plan.start_probe_with(&probe, 32_768, false, None, |config, preset| {
                launch_fixture_probe_router(config, preset, second)
            })
            .await
            .is_err()
        );
        assert_eq!(std::fs::read_dir(probe.directory()).unwrap().count(), 1);
        let production = private(root.path().join("production router"));
        assert!(
            plan.start_with(&paths, false, None, None, |config, _, _, _| {
                launch_fixture_router(config, production)
            })
            .await
            .is_err()
        );
        // Once it has stopped, the next probe router starts.
        router.stop().await.unwrap();
        let next = private(root.path().join("next probe router"));
        let mut router = plan
            .start_probe_with(&probe, 32_768, false, None, |config, preset| {
                launch_fixture_probe_router(config, preset, next)
            })
            .await
            .unwrap();
        assert_eq!(std::fs::read_dir(probe.directory()).unwrap().count(), 2);
        router.stop().await.unwrap();
        let directory = probe.directory().to_owned();
        probe.finish().unwrap();
        assert!(!directory.exists());
    }

    /// A probe router's placement keys follow the probe request's
    /// `allow_partial_offload`, never the saved setting: the search for the
    /// ceiling always loads with full offload, and only the partial-offload
    /// step lets llama.cpp fit the model.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_probe_router_s_placement_keys_follow_the_request_not_the_setting() {
        use super::super::llama::tests::linux::launch_fixture_probe_router;
        let root = tempfile::tempdir().unwrap();
        let (mut plan, _) = fixture_plan(
            &private(root.path().join("plan")),
            ManagedLlamaSettings::default(),
        );
        linux_provision::sparse_installed_fixture(&plan.state_dir.join(ENVIRONMENTS));
        let paths = RuntimePaths::new(plan.state_dir.clone(), plan.config_dir.clone()).unwrap();
        for setting in [true, false] {
            plan.settings.capacity.allow_partial_offload = setting;
            let probe = plan
                .begin_probe(&paths, &format!("run-{setting}"))
                .await
                .unwrap();
            let generations = || -> std::collections::BTreeSet<PathBuf> {
                std::fs::read_dir(probe.directory())
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .collect()
            };
            let mut presets = Vec::new();
            for (context, partial) in [(184_320, false), (262_144, true), (1_048_576, true)] {
                let before = generations();
                let runtime = private(root.path().join(format!("router {setting} {context}")));
                let mut router = plan
                    .start_probe_with(&probe, context, partial, None, |config, preset| {
                        launch_fixture_probe_router(config, preset, runtime)
                    })
                    .await
                    .unwrap();
                router.stop().await.unwrap();
                let added: Vec<_> = generations().difference(&before).cloned().collect();
                let [generation] = added.as_slice() else {
                    panic!("one new probe generation: {added:?}");
                };
                presets.push(std::fs::read_to_string(generation.join("models.ini")).unwrap());
            }
            let [search, spill, trial] = presets.as_slice() else {
                unreachable!("three probe routers")
            };
            assert!(
                search.contains("device = CUDA0\nn-gpu-layers = all\nfit = off\n")
                    && !search.contains("fit-target"),
                "setting {setting}: {search}"
            );
            assert!(
                spill.contains("device = CUDA0\nfit-target = 1024\n")
                    && !spill.contains("fit = off"),
                "setting {setting}: {spill}"
            );
            assert!(
                trial.contains("ctx-size = 1048576\npredict = 32768\n")
                    && trial.contains("device = CUDA0\nfit-target = 1280\nfit-ctx = 1048576\n"),
                "setting {setting}: {trial}"
            );
            probe.finish().unwrap();
        }
    }

    /// An RTX 4090 host with NVIDIA driver `driver`.
    fn rtx_4090_host(driver: &str) -> HostFacts {
        use crate::capacity::host::{LinuxFacts, PlatformFacts, linux::KernelGpu};
        HostFacts {
            os: "linux".into(),
            arch: "x86_64".into(),
            platform: PlatformFacts::Linux(LinuxFacts {
                memory_total_kib: Some(65_536 * 1024),
                cpu: Some("AMD Ryzen 9 7950X 16-Core Processor".into()),
                gpus: vec![KernelGpu {
                    model: "NVIDIA GeForce RTX 4090".into(),
                    uuid: Some(crate::capacity::host::gpu::tests::FIRST.into()),
                }],
                driver: Some(driver.into()),
            }),
        }
    }

    /// Each launch reads the host facts when it starts. A driver change
    /// while the daemon runs makes the receipt measured before it stale at
    /// the next engine start, as `quip doctor` reports it, and a receipt
    /// measured on the changed host applies at the one after.
    #[test]
    fn each_launch_resolves_its_receipt_on_the_host_facts_read_when_it_starts() {
        let root = tempfile::tempdir().unwrap();
        let (mut plan, _) = fixture_plan(
            &private(root.path().join("host")),
            ManagedLlamaSettings::default(),
        );
        let facts = std::sync::Arc::new(std::sync::Mutex::new(rtx_4090_host("595.91.07")));
        let reader = facts.clone();
        plan.host = std::sync::Arc::new(move || reader.lock().unwrap().clone());
        measure(&plan, 184_320);
        assert_eq!(plan.resolve(&plan.state_dir).limit, 184_320);

        *facts.lock().unwrap() = rtx_4090_host("600.12.01");
        let capacity = plan.resolve(&plan.state_dir);
        assert_eq!(capacity.limit, 131_072);
        assert_eq!(
            capacity.cause(),
            "conservative automatic limit; the saved measurement is for another host or profile \
             (host changed)"
        );

        measure(&plan, 180_224);
        assert_eq!(plan.resolve(&plan.state_dir).limit, 180_224);
    }

    /// A client without a daemon lists the managed model from the settings
    /// with the limits the next launch gives it, receipt included.
    #[test]
    fn the_settings_catalog_matches_the_managed_execution() {
        use crate::execution::GenerationCapacity;
        let root = tempfile::tempdir().unwrap();
        let managed = ManagedLlamaSettings {
            context_tokens: Some(65_536),
            output_tokens: Some(4_096),
            ..ManagedLlamaSettings::default()
        };
        let (plan, settings) = fixture_plan(&private(root.path().join("plan")), managed);
        let plan = plan.with_host(Arc::new(|| rtx_4090_host("595.91.07")));
        let endpoint = EndpointConfig::new("http://127.0.0.1:9/v1").unwrap();
        for receipt in [None, Some(24_576)] {
            if let Some(tokens) = receipt {
                measure(&plan, tokens);
            }
            let mut execution = plan.execution(endpoint.clone()).unwrap();
            execution.capacity = plan.resolve(&plan.state_dir);
            let generation = GenerationCapacity::new(&execution);
            let paths = crate::RuntimePaths::new(&plan.state_dir, root.path()).unwrap();
            let listed = settings
                .chat_model_catalog_on(&paths, &(plan.host)())
                .unwrap();
            assert_eq!(listed.models, generation.models.to_vec());
            let [model] = &listed.models[..] else {
                panic!("one managed model");
            };
            assert_eq!(model.provider, "llama.cpp");
            assert_eq!(
                (model.context_tokens, model.output_tokens),
                // The output limit is an eighth of the window, below 4,096
                // only once the receipt lowers it.
                (
                    receipt.unwrap_or(65_536),
                    receipt.map_or(4_096, |tokens| tokens / 8) as u32
                )
            );
        }
    }

    /// Follow two verified installations from their distinct capacity
    /// receipts through staging, publication and dispatch. A later launch
    /// restricted to the primary must omit the second installation.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_managed_inventory_launch_routes_each_verified_model_at_its_own_limit() {
        use crate::capacity::host::gpu::tests::FIRST;
        Box::pin(inventory_dispatch(
            &[FIRST],
            ["Q3_K_M"; 2],
            "qwen4-standard",
        ))
        .await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cascade_and_qwen_route_through_the_same_managed_inventory() {
        use crate::capacity::host::gpu::tests::{FIRST, SECOND};
        Box::pin(inventory_dispatch(
            &[FIRST, SECOND],
            ["Q3_K_M"; 2],
            quip_models::catalog::CASCADE_ID,
        ))
        .await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn split_dispatch_keeps_mixed_tiers_and_their_receipts_separate_in_both_orders() {
        use crate::capacity::host::gpu::tests::{FIRST, SECOND};
        for tiers in [["Q3_K_M", "Q4_K_M"], ["Q4_K_M", "Q3_K_M"]] {
            Box::pin(inventory_dispatch(
                &[FIRST, SECOND],
                tiers,
                "qwen4-standard",
            ))
            .await;
        }
    }

    #[cfg(target_os = "linux")]
    async fn inventory_dispatch(gpus: &[&str], tiers: [&str; 2], companion: &str) {
        use crate::{
            capacity::ReceiptLookup,
            engine::{controller::EngineRoutes, llama::tests::linux},
            execution::GenerationCapacity,
        };
        use std::{fs, time::Duration};

        const PRIMARY: &str = "qwen4-abliterated";
        let root = tempfile::tempdir().unwrap();
        let (plan, settings) = fixture_plan(
            root.path(),
            ManagedLlamaSettings {
                idle_timeout_seconds: 0,
                ..Default::default()
            },
        );
        let mut plan = on_gpus(plan, gpus);
        let paths = RuntimePaths::new(&plan.state_dir, &plan.config_dir).unwrap();
        linux_provision::sparse_installed_fixture(&paths.state.join(ENVIRONMENTS));
        if plan.tier.id != tiers[0] {
            let previous = measure_on(&plan, 32_768);
            let old = plan.verified_weights().unwrap();
            fs::remove_file(old.directory.join(old.tier.files.weights)).unwrap();
            fs::remove_file(old.directory.join(old.tier.files.projector.unwrap())).unwrap();
            llama_weights::sparse_tier_fixture(&paths.config, PRIMARY, &old.directory, tiers[0]);
            plan.tier = plan.verified_weights().unwrap().tier;
            assert!(
                matches!(next_receipt(&plan), ReceiptLookup::Stale { receipt, .. } if receipt == previous)
            );
        }
        let directory = settings
            .model_storage
            .destination(&paths.config, companion)
            .unwrap();
        llama_weights::sparse_tier_fixture(&paths.config, companion, &directory, tiers[1]);
        let other = plan.replacing(PRIMARY, Some(companion)).unwrap().unwrap();
        assert_eq!([plan.tier.id, other.tier.id], tiers);
        let receipts = [measure_on(&plan, 65_536), measure_on(&other, 131_072)];
        let primary_only = [PRIMARY.to_owned()];
        for only in [None, Some(primary_only.as_slice())] {
            let expected = if only.is_some() {
                &receipts[..1]
            } else {
                &receipts[..]
            };
            let runtime = private(root.path().join(format!("runtime-{}", expected.len())));
            let mut work = PathBuf::new();
            let (mut config, mut engine) = plan
                .start_with(
                    &paths,
                    false,
                    None,
                    only,
                    |first, others, stores, worker| {
                        assert_eq!(worker, LinuxLayout::default());
                        for (config, tier) in std::iter::once(&first)
                            .chain(&others)
                            .zip([plan.tier, other.tier])
                        {
                            let files = tier.files;
                            assert_eq!(config.layer_layout, files.weights_bytes.layer_layout);
                            assert_eq!(
                                config.placement,
                                WeightPlacement::full_offload(
                                    files.weights_bytes,
                                    files.projector_bytes
                                )
                            );
                        }
                        work = first.working_directory.clone();
                        linux::launch_fixture_inventory(first, others, stores, runtime)
                    },
                )
                .await
                .unwrap();
            let preset = fs::read_to_string(work.join("models.ini")).unwrap();
            let launched = config.launched.as_ref().unwrap();
            assert_eq!(launched.model, PRIMARY);
            assert_eq!(launched.context_tokens, receipts[0].context_tokens);
            assert_eq!(launched.receipt_digest, Some(receipts[0].digest()));
            assert_eq!(launched.models.len(), expected.len() - 1);
            assert_eq!(engine.stores.len(), expected.len());
            assert_eq!(engine.profiles.len(), expected.len());
            let capacity = Arc::new(GenerationCapacity::new(&config));
            let routes =
                EngineRoutes::launched(config.managed_inference.take().unwrap(), capacity.clone());
            assert!(routes.is_available());
            assert_eq!(routes.resident(), None);
            let rows = routes.local_models();
            assert_eq!(rows.len(), expected.len());
            let session = quip_types::SessionId::new();
            for ((row, receipt), tier) in rows.iter().zip(expected).zip([plan.tier, other.tier]) {
                let id = receipt.profile.model.as_str();
                assert!(receipt.profile.weights.ends_with(&format!(":{}", tier.id)));
                assert!(row.name.contains(tier.id), "{}", row.name);
                let tokens = receipt.context_tokens;
                assert_eq!(row.id, id);
                assert_eq!(
                    row.local.unwrap().receipt,
                    quip_types::LocalReceipt::Measured
                );
                assert_eq!(row.context_tokens, tokens);
                assert!(engine.stores.contains_key(id));
                assert_eq!(
                    engine.profiles[id],
                    (Some(receipt.profile.digest()), tokens)
                );
                assert_eq!(capacity.of(id).0.limit, tokens);
                let section = preset
                    .split_once(&format!("[{id}]\n"))
                    .unwrap()
                    .1
                    .split('[')
                    .next()
                    .unwrap();
                assert!(section.contains(&format!(
                    "ctx-size = {tokens}\npredict = {}\n",
                    row.output_tokens
                )));
                assert!(section.contains(tier.files.weights));
                assert_eq!(
                    section.contains("mmproj = "),
                    tier.files.projector.is_some()
                );
                if gpus.len() == 2 && only.is_none() {
                    assert!(section.contains("device = CUDA0,CUDA1\n"));
                    linux::stage_split_report(&work, section, tier.files.weights_bytes, tokens);
                }
                let route = routes
                    .route_model(session, None, false, id, None)
                    .await
                    .unwrap();
                assert_eq!(route.provider.model(), id);
                assert_eq!(route.context_limit, Some(tokens));
                assert_eq!(route.context_tokens, Some(tokens));
                if only.is_none() {
                    let gate = route.gate.as_ref().unwrap();
                    let _lease = gate.acquire().unwrap();
                    tokio::time::timeout(Duration::from_secs(15), gate.check_dispatch())
                        .await
                        .expect("fixture dispatch did not settle")
                        .unwrap();
                    assert_eq!(routes.resident().as_deref(), Some(id));
                    linux::request(&engine, id).await;
                    let trace = fs::read_to_string(work.join("transitions")).unwrap();
                    assert_eq!(trace.lines().last().unwrap(), format!("load {id}"));
                    assert_eq!(engine.status().await.unwrap().unwrap().loaded_models, 1);
                }
            }
            if only.is_some() {
                assert!(!preset.contains(companion));
                assert!(engine.gate_for(companion).is_err());
                assert!(
                    routes
                        .route_model(session, None, false, companion, None)
                        .await
                        .is_none()
                );
            } else {
                let secondary = &launched.models[0];
                assert_eq!(secondary.model, companion);
                assert_eq!(secondary.receipt_digest, Some(receipts[1].digest()));
                assert_eq!(secondary.context_tokens, receipts[1].context_tokens);
                engine.release_for_removal(companion).await.unwrap();
                assert_eq!(
                    fs::read_to_string(work.join("transitions")).unwrap(),
                    format!(
                        "load {PRIMARY}\nunload {PRIMARY}\nconfirmed {PRIMARY}\n\
                         load {companion}\nunload {companion}\nconfirmed {companion}\n"
                    )
                );
            }
            engine.stop(false).await.unwrap();
            for (model, receipt) in [&plan, &other].into_iter().zip(&receipts) {
                assert_eq!(next_receipt(model), ReceiptLookup::Matched(receipt.clone()));
            }
        }
    }
}
