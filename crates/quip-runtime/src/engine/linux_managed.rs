//! Bind the provisioned server and the verified GGUF pair to daemon execution.
use super::{
    generations, linux_provision,
    llama::{LlamaConfig, LlamaEngine, WeightPlacement},
    llama_weights::{self, GgufTier, VerifiedWeights},
    omlx::ManagedInference,
};
use crate::{
    ExecutionConfig, Result as RuntimeResult, RuntimePaths,
    capacity::{
        host::{Eligibility, EligibilityOptions, HostFacts, NvidiaSmi},
        plan::OverheadEstimate,
    },
    settings::{
        ExecutionSettings, ManagedLlamaSettings, Settings, SettingsError, SettingsResult,
        filesystem::Directory,
    },
};
use quip_models::{
    EndpointConfig,
    catalog::{CatalogEntry, catalog_entry},
};
use std::path::{Path, PathBuf};

/// The provisioned CUDA environments, under the state directory.
const ENVIRONMENTS: &str = "llama-environments";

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
}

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
        let host = check_candidate_host()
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

    pub(crate) async fn start(
        &self,
        paths: &RuntimePaths,
    ) -> RuntimeResult<(ExecutionConfig, LlamaEngine)> {
        if paths.state != self.state_dir || paths.config != self.config_dir {
            return Err(super::state_error(
                "managed llama.cpp preflight belongs to a different state or config directory",
            ));
        }
        let (environment, weights) = self.verified_inputs().map_err(super::state_error)?;
        let lease_dir = paths.state.join("managed-llama");
        let work = lease_dir.join(format!("generation-{}", quip_types::CommandId::new()));
        Directory::create(&work).map_err(super::state_error)?;
        // The launched files and the capacity profile both follow the
        // verified tier.
        let tier = weights.tier;
        let files = tier.files;
        let engine = LlamaEngine::start(LlamaConfig {
            executable: environment.executable().to_owned(),
            library_directory: environment.library_directory().to_owned(),
            weights: weights.directory.join(files.weights),
            projector: weights.directory.join(files.projector),
            model_id: self.catalog.id.to_owned(),
            context_tokens: self.managed.configured_context_tokens(),
            output_tokens: self
                .managed
                .output_tokens_for(self.managed.configured_context_tokens()),
            idle_timeout_seconds: self.managed.idle_timeout_seconds,
            placement: WeightPlacement::full_offload(files.weights_bytes, files.projector_bytes),
            overhead: OverheadEstimate::find(
                self.catalog.linux_candidate.gguf_architecture,
                self.catalog.linux_candidate.backend_source_revision,
            ),
            backend: linux_provision::environment_identity(),
            working_directory: work.clone(),
        })
        .await
        .map_err(super::state_error)?;
        // The healthy router holds the lease, so no earlier router can still
        // use an earlier generation.
        generations::prune_previous(&lease_dir, &work, 0, "llama.cpp");
        let mut config =
            self.execution_with(engine.endpoint_config().map_err(super::state_error)?, tier)?;
        config.managed_inference = Some(ManagedInference::single(
            config.provider.clone(),
            engine.gate(),
        ));
        Ok((config, engine))
    }

    pub(crate) fn execution(&self, endpoint: EndpointConfig) -> RuntimeResult<ExecutionConfig> {
        self.execution_with(endpoint, self.tier)
    }

    /// `tier` is the verified weights' quantization tier.
    fn execution_with(
        &self,
        endpoint: EndpointConfig,
        tier: GgufTier,
    ) -> RuntimeResult<ExecutionConfig> {
        let mut config = ExecutionConfig::llama_with_endpoint(
            endpoint,
            self.catalog.id,
            self.exec_helper.clone(),
            u64::from(self.managed.configured_context_tokens()),
            self.managed
                .output_tokens_for(self.managed.configured_context_tokens()),
        )?;
        config.configure_chat_models("llama.cpp", [self.catalog.id]);
        config.capacity_target = crate::capacity::CapacityTarget::llama(&self.managed, tier);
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
/// 60 GiB of system RAM and a qualified GPU, with every unmet requirement and
/// every notice, such as a GPU that drives a display.
pub fn candidate_host() -> Eligibility {
    Eligibility::llama(
        &HostFacts::detect(),
        &NvidiaSmi::system(),
        EligibilityOptions::default(),
    )
}

/// Check the RTX 4090 qualification profile before downloads. The eligible
/// outcome carries the notices for the caller to show; the error lists every
/// unmet requirement with the required and found values.
pub fn check_candidate_host() -> std::io::Result<Eligibility> {
    candidate_host()
        .into_result()
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::Unsupported, error))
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

    #[test]
    fn the_engine_plan_and_the_installation_name_the_verified_tier() {
        let root = tempfile::tempdir().unwrap();
        let private = |name: &str| {
            let path = root.path().join(name);
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .unwrap();
            path.canonicalize().unwrap()
        };
        let (config_dir, state_dir) = (private("config"), private("state with spaces"));
        let managed = ManagedLlamaSettings::default();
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
        let plan = ManagedLlamaPlan {
            settings: settings.clone(),
            managed: managed.clone(),
            catalog,
            config_dir: config_dir.clone(),
            state_dir,
            exec_helper: "/fixture/quip-exec".into(),
            tier: GgufTier::setup(catalog),
            host_notices: Vec::new(),
        };
        let verified = plan.verified_weights().unwrap();
        assert_eq!(verified.directory, weights.canonicalize().unwrap());
        assert_eq!(verified.tier, GgufTier::setup(catalog));
        let endpoint = EndpointConfig::new("http://127.0.0.1:9/v1/chat/completions").unwrap();
        let execution = plan.execution_with(endpoint, verified.tier).unwrap();
        let installed = CapacityTarget::for_installation(&settings, &config_dir).unwrap();
        assert_eq!(execution.capacity_target.as_ref(), Some(&installed));
        assert_eq!(
            installed,
            CapacityTarget::llama(&managed, verified.tier).unwrap()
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
}
