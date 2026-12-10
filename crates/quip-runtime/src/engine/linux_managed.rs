//! Bind the provisioned server and the verified GGUF pair to daemon execution.
use super::{
    generations, linux_provision,
    llama::{LlamaConfig, LlamaEngine, WeightPlacement},
    llama_weights,
    omlx::ManagedInference,
};
use crate::{
    ExecutionConfig, Result as RuntimeResult, RuntimePaths,
    settings::{
        ExecutionSettings, ManagedLlamaSettings, Settings, SettingsError, SettingsResult,
        filesystem::Directory,
    },
};
use quip_models::{
    EndpointConfig,
    catalog::{CatalogEntry, catalog_entry, linux_model_files},
};
use std::path::PathBuf;

pub struct ManagedLlamaPlan {
    settings: Settings,
    managed: ManagedLlamaSettings,
    catalog: &'static CatalogEntry,
    config_dir: PathBuf,
    state_dir: PathBuf,
    exec_helper: PathBuf,
    /// The quantization tier of the weights verified at preflight.
    tier: &'static str,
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
        check_candidate_host().map_err(|error| SettingsError::ManagedLlama(error.to_string()))?;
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
            tier: quip_models::catalog::LINUX_WEIGHTS_QUANTIZATION,
        };
        plan.tier = plan.verified_inputs()?.2;
        Ok(Some(plan))
    }

    /// The verified CUDA environment, the verified weights directory and the
    /// weights' quantization tier.
    fn verified_inputs(
        &self,
    ) -> SettingsResult<(linux_provision::LinuxEnvironment, PathBuf, &'static str)> {
        let environment = linux_provision::installed(&self.state_dir.join("llama-environments"))
            .map_err(|error| SettingsError::ManagedLlama(error.to_string()))?
            .ok_or(SettingsError::Invalid(
                "the pinned CUDA environment is missing; run quip setup --linux-candidate",
            ))?;
        let location = self
            .settings
            .model_storage
            .destination(&self.config_dir, self.catalog.id)?;
        let weights = llama_weights::verified_weights(&self.config_dir, self.catalog.id, &location)
            .map_err(|error| SettingsError::ManagedLlama(error.to_string()))?;
        Ok((environment, weights.directory, weights.tier))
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
        let (environment, weights, tier) = self.verified_inputs().map_err(super::state_error)?;
        let lease_dir = paths.state.join("managed-llama");
        let work = lease_dir.join(format!("generation-{}", quip_types::CommandId::new()));
        Directory::create(&work).map_err(super::state_error)?;
        let files = linux_model_files(self.catalog);
        let engine = LlamaEngine::start(LlamaConfig {
            executable: environment.executable().to_owned(),
            library_directory: environment.library_directory().to_owned(),
            weights: weights.join(files.weights),
            projector: weights.join(files.projector),
            model_id: self.catalog.id.to_owned(),
            context_tokens: self.managed.configured_context_tokens(),
            output_tokens: self.managed.configured_output_tokens(),
            idle_timeout_seconds: self.managed.idle_timeout_seconds,
            placement: WeightPlacement::full_offload(files.weights_bytes, files.projector_bytes),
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
        tier: &str,
    ) -> RuntimeResult<ExecutionConfig> {
        let mut config = ExecutionConfig::llama_with_endpoint(
            endpoint,
            self.catalog.id,
            self.exec_helper.clone(),
            u64::from(self.managed.configured_context_tokens()),
            self.managed.configured_output_tokens(),
        )?;
        config.configure_chat_models("llama.cpp", [self.catalog.id]);
        config.capacity_target = crate::capacity::CapacityTarget::llama(&self.managed, tier);
        config.max_active_runs = self.managed.max_active_runs;
        self.settings
            .apply_execution_preferences(&mut config, self.managed.replay_thinking);
        Ok(config)
    }
}

/// Only the RTX 4090 Ada candidate is covered by the current qualification setup.
pub fn check_candidate_host() -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return Err(Error::new(
            ErrorKind::Unsupported,
            "the managed CUDA candidate requires x86_64 Linux",
        ));
    }
    let info = std::fs::read_to_string("/proc/meminfo")?;
    let kib = info.lines().find_map(|line| {
        line.strip_prefix("MemTotal:")?
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()
    });
    if !kib.is_some_and(|kib| kib >= 60 * 1024 * 1024) {
        return Err(Error::new(
            ErrorKind::Unsupported,
            "the initial RTX 4090 qualification profile requires 60 GiB usable system RAM",
        ));
    }
    super::llama::probe_llama_host().map_err(Error::other)
}
