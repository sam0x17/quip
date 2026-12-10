//! Bind the provisioned server and the verified GGUF pair to daemon execution.
use super::{
    linux_provision,
    llama::{LlamaConfig, LlamaEngine},
    llama_weights,
    omlx::ManagedInference,
};
use crate::{
    ExecutionConfig, Result as RuntimeResult, RuntimePaths,
    execution::BackendModels,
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
        let plan = Self {
            settings: settings.clone(),
            managed: managed.clone(),
            catalog,
            config_dir,
            state_dir,
            exec_helper,
        };
        plan.verified_inputs()?;
        Ok(Some(plan))
    }

    fn verified_inputs(&self) -> SettingsResult<(linux_provision::LinuxEnvironment, PathBuf)> {
        let environment = linux_provision::installed(&self.state_dir.join("llama-environments"))
            .map_err(|error| SettingsError::ManagedLlama(error.to_string()))?
            .ok_or(SettingsError::Invalid(
                "the pinned CUDA environment is missing; run quip setup --linux-candidate",
            ))?;
        let location = self
            .settings
            .model_storage
            .destination(&self.config_dir, self.catalog.id)?;
        let weights =
            llama_weights::verified_model_path(&self.config_dir, self.catalog.id, &location)
                .map_err(|error| SettingsError::ManagedLlama(error.to_string()))?;
        Ok((environment, weights))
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
        let work = paths
            .state
            .join("managed-llama")
            .join(format!("generation-{}", quip_types::CommandId::new()));
        Directory::create(&work).map_err(super::state_error)?;
        let files = linux_model_files(self.catalog);
        let engine = LlamaEngine::start(LlamaConfig {
            executable: environment.executable().to_owned(),
            library_directory: environment.library_directory().to_owned(),
            weights: weights.join(files.weights),
            projector: weights.join(files.projector),
            model_id: self.catalog.id.to_owned(),
            context_tokens: self.managed.context_tokens,
            output_tokens: self.managed.output_tokens,
            idle_timeout_seconds: self.managed.idle_timeout_seconds,
            working_directory: work,
        })
        .await
        .map_err(super::state_error)?;
        let mut config = self.execution(engine.endpoint_config().map_err(super::state_error)?)?;
        config.managed_inference = Some(ManagedInference::single(
            config.provider.clone(),
            engine.gate(),
        ));
        Ok((config, engine))
    }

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capacity::{CapacityReceipt, CapacityTarget, write_receipt};

    /// A client without a daemon lists the managed model from the settings
    /// with the limits the daemon would give it, receipt included.
    #[test]
    fn the_settings_catalog_matches_the_managed_execution() {
        let state = tempfile::tempdir().unwrap();
        let managed = ManagedLlamaSettings {
            context_tokens: 65_536,
            output_tokens: 4_096,
            ..ManagedLlamaSettings::default()
        };
        let settings = Settings {
            execution: ExecutionSettings::ManagedLlamaCpp(managed.clone()),
            ..Settings::default()
        };
        let plan = ManagedLlamaPlan {
            settings: settings.clone(),
            managed: managed.clone(),
            catalog: catalog_entry(&managed.model).unwrap(),
            config_dir: state.path().into(),
            state_dir: state.path().into(),
            exec_helper: std::env::current_exe().unwrap(),
        };
        let endpoint = EndpointConfig::new("http://127.0.0.1:9/v1").unwrap();
        for receipt in [None, Some(24_576)] {
            if let Some(tokens) = receipt {
                let target = CapacityTarget::llama(&managed).unwrap();
                let receipt =
                    CapacityReceipt::new(target.profile, tokens, 1_796_774_400_000, "fixture");
                write_receipt(state.path(), &receipt).unwrap();
            }
            let mut execution = plan.execution(endpoint.clone()).unwrap();
            execution.apply_capacity_receipt(state.path());
            let listed = settings.chat_model_catalog(state.path()).unwrap();
            assert_eq!(listed, execution.chat_model_catalog());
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
