//! Bind the provisioned server and the verified GGUF pair to daemon execution.
use super::{
    generations::{self, ProbeGenerations},
    linux_provision,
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
        health::HealthMonitor,
        host::{
            Eligibility, EligibilityOptions, GpuChoice, GpuFacts, GpuInventory, GpuSetFacts,
            HostFacts, NvidiaSmi, ReadHostFacts,
        },
        plan::OverheadEstimate,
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

/// The provisioned CUDA environments, under the state directory.
const ENVIRONMENTS: &str = "llama-environments";

/// Reads `[capacity] gpus` at each launch, so a saved change applies at the
/// next engine launch without a daemon restart. A settings file that cannot
/// be read, or holds an invalid value, keeps the last choice read and logs
/// why; one that is missing keeps it quietly.
pub(crate) struct GpuChoiceReader {
    store: Option<SettingsStore>,
    last: Mutex<GpuChoice>,
}

impl GpuChoiceReader {
    /// A reader of the settings in `store`, which starts from `initial`, the
    /// choice the daemon started with.
    fn new(store: Option<SettingsStore>, initial: GpuChoice) -> Self {
        Self {
            store,
            last: Mutex::new(initial),
        }
    }

    /// The saved choice, or the last one read when the file cannot be read.
    /// While the file is unchanged this costs a few metadata calls.
    pub(crate) fn read(&self) -> GpuChoice {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(store) = &self.store {
            match store.load_cached() {
                Ok(snapshot) => *last = snapshot.settings.capacity.gpus.clone(),
                Err(SettingsError::Missing) => {}
                Err(error) => eprintln!(
                    "quip: capacity.gpus could not be read ({error}); the engine keeps the \
                     previous GPU choice."
                ),
            }
        }
        last.clone()
    }
}

pub struct ManagedLlamaPlan {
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
    gpu_choice: Arc<GpuChoiceReader>,
    /// The GPU inventory each launch reads to key its capacity receipt by
    /// the GPUs it uses, which also refreshes the inventory cache.
    inventory: Arc<dyn GpuInventory>,
    /// Starts production routers in place of [`LlamaEngine::start`], which
    /// needs the GPU.
    #[cfg(test)]
    launch: Option<RouterLaunch>,
}

/// How a test starts a production router from its staged configuration.
#[cfg(test)]
pub(crate) type RouterLaunch = std::sync::Arc<
    dyn Fn(
            LlamaConfig,
        )
            -> std::pin::Pin<Box<dyn Future<Output = Result<LlamaEngine, LlamaError>> + Send>>
        + Send
        + Sync,
>;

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
        let host = check_candidate_host(managed.gpu_options(), &settings.capacity.gpus)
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
            gpu_choice: Arc::new(GpuChoiceReader::new(
                SettingsStore::open(&paths.config).ok(),
                settings.capacity.gpus.clone(),
            )),
            inventory: Arc::new(NvidiaSmi::system()),
            #[cfg(test)]
            launch: None,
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
        let environment = linux_provision::installed(&self.state_dir.join(ENVIRONMENTS))
            .map_err(|error| SettingsError::ManagedLlama(error.to_string()))?
            .ok_or(SettingsError::Invalid(
                "the pinned CUDA environment is missing; run quip setup --linux-candidate",
            ))?;
        Ok((environment, self.verified_weights()?))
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
    /// this host as it is now, with the GPUs the inventory cache gives for
    /// the saved choice.
    #[cfg(test)]
    pub(crate) fn capacity_target(&self, tier: GgufTier) -> Option<CapacityTarget> {
        let host = (self.host)();
        let gpus = self.cached_gpus(&host);
        self.capacity_target_on(tier, &host, &gpus)
    }

    /// [`Self::capacity_target`] on a host with the facts `host`, whose
    /// launch uses `gpus`.
    fn capacity_target_on(
        &self,
        tier: GgufTier,
        host: &HostFacts,
        gpus: &GpuFacts,
    ) -> Option<CapacityTarget> {
        CapacityTarget::llama(
            &self.managed,
            tier,
            host,
            self.settings.capacity.allow_partial_offload,
            gpus,
        )
    }

    /// The GPUs a launch with the saved choice uses, from the inventory
    /// cache the last launch refreshed, without running `nvidia-smi`.
    fn cached_gpus(&self, host: &HostFacts) -> GpuFacts {
        GpuSetFacts::cached(
            &self.state_dir,
            host,
            self.gpu_options(),
            &self.gpu_choice.read(),
        )
    }

    /// The GPUs a launch with `choice` uses, read now with `nvidia-smi`,
    /// which refreshes the inventory cache. When the inventory cannot be
    /// read the launch fails anyway, so the set is unknown.
    async fn detected_gpus(&self, host: &HostFacts, choice: &GpuChoice) -> GpuFacts {
        let (state, host, inventory, options, choice) = (
            self.state_dir.clone(),
            host.clone(),
            self.inventory.clone(),
            self.gpu_options(),
            choice.clone(),
        );
        tokio::task::spawn_blocking(move || {
            GpuSetFacts::detect(&state, &host, &*inventory, options, &choice)
        })
        .await
        .ok()
        .and_then(Result::ok)
        .map_or(GpuFacts::Unknown, |detected| {
            GpuFacts::Known(detected.facts())
        })
    }

    /// The profile a capacity probe measures, with the weights verified at
    /// preflight, and the host facts behind its fingerprint, from one
    /// reading of the host. Its GPUs come from the inventory cache, which
    /// the last launch refreshed.
    pub(crate) fn probe_target(&self) -> Option<(CapacityTarget, HostFacts)> {
        let facts = (self.host)();
        let gpus = self.cached_gpus(&facts);
        let target = self.capacity_target_on(self.tier, &facts, &gpus)?;
        Some((target, facts))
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

    /// The GPU a probe router loads on, chosen with the options and the
    /// saved GPU choice the production routers use: its UUID and whether it
    /// is a qualified model.
    pub(crate) async fn probe_gpu(&self) -> Result<(String, bool), LlamaError> {
        self.probe_gpu_with(llama::probe_gpu).await
    }

    /// [`Self::probe_gpu`], with `select` choosing the GPU for the options
    /// and the choice.
    async fn probe_gpu_with<Selected>(
        &self,
        select: impl FnOnce(EligibilityOptions, GpuChoice) -> Selected,
    ) -> Result<(String, bool), LlamaError>
    where
        Selected: Future<Output = Result<(String, bool), LlamaError>>,
    {
        select(self.gpu_options(), self.gpu_choice.read()).await
    }

    /// The weights and projector files a probe load reads.
    pub(crate) fn weight_files(&self) -> Option<[PathBuf; 2]> {
        let weights = self.verified_weights().ok()?;
        let files = weights.tier.files;
        Some([
            weights.directory.join(files.weights),
            weights.directory.join(files.projector),
        ])
    }

    /// The capacity a launch with the weights verified at preflight
    /// resolves from the receipts saved under `state`.
    pub(crate) fn resolve(&self, state: &Path) -> ContextCapacity {
        self.resolve_tier(state, self.tier)
    }

    fn resolve_tier(&self, state: &Path, tier: GgufTier) -> ContextCapacity {
        let host = (self.host)();
        let gpus = self.cached_gpus(&host);
        self.resolve_launch(state, tier, &host, &gpus).0
    }

    /// [`Self::resolve_tier`] for a launch on `host` that uses `gpus`, with
    /// the record of applying it from one reading of the receipt. A router
    /// runs one instance.
    fn resolve_launch(
        &self,
        state: &Path,
        tier: GgufTier,
        host: &HostFacts,
        gpus: &GpuFacts,
    ) -> (ContextCapacity, Option<AppliedCapacity>) {
        let Some(target) = self.capacity_target_on(tier, host, gpus) else {
            return (
                ContextCapacity::configured(u64::from(self.managed.configured_context_tokens())),
                None,
            );
        };
        let lookup = target.lookup(state);
        let capacity = target.resolve_lookup(lookup.clone());
        let applied = AppliedCapacity::new(&target.profile, &lookup, &capacity, 1, crate::now_ms());
        (capacity, Some(applied))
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
    /// with `capacity` on the GPUs `gpu_choice` allows.
    fn launch_config(
        &self,
        (executable, library_directory): (&Path, &Path),
        weights: &VerifiedWeights,
        capacity: &ContextCapacity,
        work: PathBuf,
        gpu_choice: GpuChoice,
    ) -> LlamaConfig {
        let files = weights.tier.files;
        let (context_tokens, output_tokens) = self.launch_limits(capacity);
        LlamaConfig {
            executable: executable.to_owned(),
            library_directory: library_directory.to_owned(),
            weights: weights.directory.join(files.weights),
            projector: weights.directory.join(files.projector),
            model_id: self.catalog.id.to_owned(),
            context_tokens,
            output_tokens,
            idle_timeout_seconds: self.managed.idle_timeout_seconds,
            placement: WeightPlacement::full_offload(files.weights_bytes, files.projector_bytes),
            overhead: OverheadEstimate::find(
                self.catalog.linux_candidate.gguf_architecture,
                self.catalog.linux_candidate.backend_source_revision,
            ),
            backend: linux_provision::environment_identity(),
            working_directory: work,
            gpu: self.gpu_options(),
            gpu_choice,
            allow_partial_offload: self.settings.capacity.allow_partial_offload,
            health: self.health.clone(),
        }
    }

    /// Stage and start a generation with the capacity resolved now. Its
    /// configuration's `capacity` is that resolution.
    pub(crate) async fn start(
        &self,
        paths: &RuntimePaths,
    ) -> RuntimeResult<(ExecutionConfig, LlamaEngine)> {
        #[cfg(test)]
        if let Some(launch) = self.launch.clone() {
            return self.start_with(paths, move |config| launch(config)).await;
        }
        self.start_with(paths, LlamaEngine::start).await
    }

    /// [`Self::start`], with `launch` starting the router from its staged
    /// configuration. One resolution sets both the router's `ctx-size` and
    /// the limit the generation's chats are routed with.
    async fn start_with<Started>(
        &self,
        paths: &RuntimePaths,
        launch: impl FnOnce(LlamaConfig) -> Started,
    ) -> RuntimeResult<(ExecutionConfig, LlamaEngine)>
    where
        Started: Future<Output = Result<LlamaEngine, LlamaError>>,
    {
        if paths.state != self.state_dir || paths.config != self.config_dir {
            return Err(super::state_error(
                "managed llama.cpp preflight belongs to a different state or config directory",
            ));
        }
        let (environment, weights) = self.verified_inputs().map_err(super::state_error)?;
        let lease_dir = paths.state.join("managed-llama");
        let work = lease_dir.join(format!("generation-{}", quip_types::CommandId::new()));
        Directory::create(&work).map_err(super::state_error)?;
        // The capacity profile follows the verified tier, as the launched
        // files do, and the GPUs the engine picks for the choice read now.
        let choice = self.gpu_choice.read();
        let host = (self.host)();
        let gpus = self.detected_gpus(&host, &choice).await;
        let (capacity, launched) = self.resolve_launch(&paths.state, weights.tier, &host, &gpus);
        let engine = launch(self.launch_config(
            (environment.executable(), environment.library_directory()),
            &weights,
            &capacity,
            work.clone(),
            choice,
        ))
        .await
        .map_err(super::state_error)?;
        // The healthy router holds the lease, so no earlier router can still
        // use an earlier generation, and no probe can be running.
        generations::prune_previous(&lease_dir, &work, 0, "llama.cpp");
        generations::remove_leftover_probes(&lease_dir, "llama.cpp");
        let mut config = self.execution(engine.endpoint_config().map_err(super::state_error)?)?;
        config.capacity = capacity;
        config.launched = launched;
        config.managed_inference = Some(ManagedInference::single(
            config.provider.clone(),
            engine.gate(),
        ));
        Ok((config, engine))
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
    /// full-offload ceiling with part of the model on the CPU.
    pub async fn start_probe(
        &self,
        probe: &ProbeGenerations,
        context_tokens: u32,
        partial_offload: bool,
    ) -> RuntimeResult<ProbeRouter> {
        self.start_probe_with(probe, context_tokens, partial_offload, ProbeRouter::start)
            .await
    }

    /// [`Self::start_probe`], with `launch` starting the router.
    async fn start_probe_with<Started>(
        &self,
        probe: &ProbeGenerations,
        context_tokens: u32,
        partial_offload: bool,
        launch: impl FnOnce(LlamaConfig, ProbePreset) -> Started,
    ) -> RuntimeResult<ProbeRouter>
    where
        Started: Future<Output = Result<ProbeRouter, LlamaError>>,
    {
        // The preset takes the probe's engine claim first, so nothing is
        // staged while an earlier probe router has not stopped.
        let preset = ProbePreset::new(probe).map_err(super::state_error)?;
        let (environment, weights) = self.verified_inputs().map_err(super::state_error)?;
        let work = probe.next_generation();
        Directory::create(&work).map_err(super::state_error)?;
        let mut config = self.launch_config(
            (environment.executable(), environment.library_directory()),
            &weights,
            &ContextCapacity::configured(u64::from(context_tokens)),
            work,
            self.gpu_choice.read(),
        );
        config.idle_timeout_seconds = 0;
        // The probe judges its own loads; production's health is not its.
        config.allow_partial_offload = partial_offload;
        config.health = None;
        launch(config, preset).await.map_err(super::state_error)
    }

    /// The execution profile without a generation. Its compaction policy is
    /// the model's limit and the largest output a launch can stage, the
    /// backend's maximum; each route carries the ceiling of the generation
    /// it reaches.
    pub(crate) fn execution(&self, endpoint: EndpointConfig) -> RuntimeResult<ExecutionConfig> {
        let mut config = ExecutionConfig::for_backend(
            endpoint,
            BackendModels::llama(&self.managed, self.catalog),
            self.exec_helper.clone(),
        )?;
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

/// Check the RTX 4090 qualification profile before downloads. The eligible
/// outcome carries the notices for the caller to show; the error lists every
/// unmet requirement with the required and found values.
pub fn check_candidate_host(
    options: EligibilityOptions,
    choice: &GpuChoice,
) -> std::io::Result<Eligibility> {
    candidate_host(options, choice)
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
            inventory: Arc::new(crate::capacity::host::gpu::tests::FakeGpus::default()),
            launch: None,
        };
        (plan, settings)
    }

    /// Start production routers with `launch`.
    #[cfg(target_os = "linux")]
    pub(crate) fn with_launch(mut self, launch: RouterLaunch) -> Self {
        self.launch = Some(launch);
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

#[cfg(test)]
mod tests {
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
    fn the_engine_plan_and_the_installation_name_the_verified_tier() {
        let root = tempfile::tempdir().unwrap();
        let managed = ManagedLlamaSettings::default();
        let (plan, settings) = fixture_plan(root.path(), managed.clone());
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
            state: plan.state_dir.clone(),
            config: config_dir,
        };
        let installed = CapacityTarget::for_installation(&settings, &paths).unwrap();
        assert_eq!(
            plan.capacity_target(verified.tier).as_ref(),
            Some(&installed)
        );
        assert_eq!(
            installed,
            CapacityTarget::llama(
                &managed,
                verified.tier,
                &HostFacts::detect(),
                false,
                &GpuFacts::default(),
            )
            .unwrap()
        );

        // Changed weights fail verification, and the plan refuses them.
        std::fs::OpenOptions::new()
            .write(true)
            .open(weights.join(verified.tier.files.projector))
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
                    GpuChoice::All,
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
        assert_eq!(stage(&plan), "ctx-size = 32768\npredict = 4096");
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

    /// Production routers, probe routers and the probe's GPU choice use the
    /// GPU options of the saved settings, so a GPU setup accepted with
    /// `--allow-unqualified-gpu` is the one each of them selects.
    #[tokio::test]
    async fn routers_and_the_probe_select_the_gpu_the_settings_allow() {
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
            let work = private(root.path().join(format!("{name}-generation")));
            let config = plan.launch_config(
                (&executable, &runtime),
                &plan.verified_weights().unwrap(),
                &plan.resolve(&plan.state_dir),
                work,
                GpuChoice::All,
            );
            assert_eq!(config.gpu.allow_unqualified_gpu, allow_unqualified_gpu);
            let (_, qualified) = plan
                .probe_gpu_with(|options, _| async move {
                    Ok(("GPU-1".to_owned(), !options.allow_unqualified_gpu))
                })
                .await
                .unwrap();
            assert_eq!(qualified, !allow_unqualified_gpu);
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
                plan.gpu_choice.read(),
            )
            .gpu_choice
        };
        assert_eq!(launched(&plan, "first"), GpuChoice::All);

        let save = |value: Option<&str>| {
            let current = store.load().unwrap();
            store.set(&current.stamp, "capacity.gpus", value).unwrap();
        };
        save(Some(&format!("[\"{SECOND}\"]")));
        let second = GpuChoice::Listed(vec![SECOND.into()]);
        assert_eq!(launched(&plan, "second"), second);
        let (probed, _) = plan
            .probe_gpu_with(|_, choice| async move { Ok((format!("{choice:?}"), true)) })
            .await
            .unwrap();
        assert_eq!(probed, format!("{second:?}"));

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

    /// A launch keys its capacity receipt by the GPUs it uses, read with
    /// `nvidia-smi`, which refreshes the inventory cache, so the daemon's
    /// later lookups, the probe's target among them, name the same profile
    /// without running it. The legacy GPU alone adds no set token, so
    /// receipts measured before the setting stay current.
    #[tokio::test]
    async fn a_launch_keys_its_receipt_by_the_gpus_it_uses_and_refreshes_the_cache() {
        use crate::capacity::host::{
            LinuxFacts, PlatformFacts,
            gpu::tests::{FIRST, FakeGpus, SECOND, device},
            linux::KernelGpu,
        };
        let root = tempfile::tempdir().unwrap();
        let (plan, settings) = fixture_plan(
            &private(root.path().join("plan")),
            ManagedLlamaSettings::default(),
        );
        let config_dir = private(root.path().join("config"));
        let store = SettingsStore::open(&config_dir).unwrap();
        store.initialize(settings).unwrap();
        let host = HostFacts {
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
        };
        let rtx_4090 = |uuid| device(uuid, "NVIDIA GeForce RTX 4090", "8.9", 24_564, "595.91.07");
        let plan = plan
            .with_host(Arc::new(move || host.clone()))
            .with_inventory(Arc::new(FakeGpus {
                devices: vec![rtx_4090(FIRST), rtx_4090(SECOND)],
                details: Some(Vec::new()),
                ..FakeGpus::default()
            }))
            .with_gpu_choice(GpuChoiceReader::new(Some(store.clone()), GpuChoice::All));
        let legacy = plan.capacity_target(plan.tier).unwrap().profile;
        assert!(!legacy.backend_revision.contains("gpus:"));

        let current = store.load().unwrap();
        store
            .set(
                &current.stamp,
                "capacity.gpus",
                Some(&format!("[\"{SECOND}\"]")),
            )
            .unwrap();
        // Before any launch the cache is missing, so the set is unknown.
        assert_eq!(plan.cached_gpus(&(plan.host)()), GpuFacts::Unknown);
        let choice = plan.gpu_choice.read();
        let gpus = plan.detected_gpus(&(plan.host)(), &choice).await;
        assert_eq!(gpus.token().as_deref(), Some("gpus:1-152447ce"));
        let launched = plan
            .capacity_target_on(plan.tier, &(plan.host)(), &gpus)
            .unwrap()
            .profile;
        assert_eq!(
            launched.backend_revision,
            format!("{} gpus:1-152447ce", legacy.backend_revision)
        );
        assert_eq!(plan.capacity_target(plan.tier).unwrap().profile, launched);
        assert_eq!(plan.probe_target().unwrap().0.profile, launched);
        measure(&plan, 184_320);
        assert_eq!(plan.resolve(&plan.state_dir).limit, 184_320);

        // Choosing every GPU again uses the legacy one alone: the receipt
        // measured on the other GPU no longer applies.
        let current = store.load().unwrap();
        store.set(&current.stamp, "capacity.gpus", None).unwrap();
        assert_eq!(plan.capacity_target(plan.tier).unwrap().profile, legacy);
        assert_eq!(plan.resolve(&plan.state_dir).limit, 32_768);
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
                .start_with(&paths, |config| {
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
            let routes =
                EngineRoutes::launched(config.managed_inference.take().unwrap(), capacity.clone());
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
                "ctx-size = 32768\npredict = 4096".into(),
                32_768,
                Some(32_768),
                Some(32_768)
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
            .start_probe_with(&probe, 65_536, false, |config, preset| {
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
            plan.start_probe_with(&probe, 32_768, false, |config, preset| {
                launch_fixture_probe_router(config, preset, second)
            })
            .await
            .is_err()
        );
        assert_eq!(std::fs::read_dir(probe.directory()).unwrap().count(), 1);
        let production = private(root.path().join("production router"));
        assert!(
            plan.start_with(&paths, |config| launch_fixture_router(config, production))
                .await
                .is_err()
        );
        // Once it has stopped, the next probe router starts.
        router.stop().await.unwrap();
        let next = private(root.path().join("next probe router"));
        let mut router = plan
            .start_probe_with(&probe, 32_768, false, |config, preset| {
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
            for (context, partial) in [(184_320, false), (262_144, true)] {
                let before = generations();
                let runtime = private(root.path().join(format!("router {setting} {context}")));
                let mut router = plan
                    .start_probe_with(&probe, context, partial, |config, preset| {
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
            let [search, spill] = presets.as_slice() else {
                unreachable!("two probe routers")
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
                    uuid: Some("GPU-0b3c56a1-8d2e-4f7a-9c11-2e5d6f708192".into()),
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
        assert_eq!(capacity.limit, 32_768);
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
        let endpoint = EndpointConfig::new("http://127.0.0.1:9/v1").unwrap();
        for receipt in [None, Some(24_576)] {
            if let Some(tokens) = receipt {
                measure(&plan, tokens);
            }
            let mut execution = plan.execution(endpoint.clone()).unwrap();
            execution.capacity = plan.resolve(&plan.state_dir);
            let generation = GenerationCapacity::new(&execution);
            let listed = settings.chat_model_catalog(&plan.state_dir).unwrap();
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
}
