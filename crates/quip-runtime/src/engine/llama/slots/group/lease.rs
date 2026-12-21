//! A controller holds one lock across replacements. Each child inherits
//! a duplicate of the same open file description. Neither a restart nor
//! a failed launch releases the protection held by a surviving peer.
use crate::{
    capacity::elastic::{KvCache, Layout},
    engine::{
        llama::{
            GpuSet, Launch, LinuxLayout, LlamaConfig, LlamaEngine, LlamaError, settled_engine_lease,
        },
        weight_removal::Serving,
    },
};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

pub(in crate::engine) struct GroupLease {
    directory: PathBuf,
    file: File,
    writes: super::super::super::vram::Writers,
}

pub(in crate::engine) struct LaunchFailure {
    error: LlamaError,
    pub(super) engine: Option<Box<LlamaEngine>>,
}

impl std::fmt::Debug for LaunchFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchFailure")
            .field("error", &self.error)
            .field("started", &self.engine.is_some())
            .finish()
    }
}

impl From<LlamaError> for LaunchFailure {
    fn from(error: LlamaError) -> Self {
        Self {
            error,
            engine: None,
        }
    }
}

impl LaunchFailure {
    pub(in crate::engine::llama) fn started(error: LlamaError, engine: LlamaEngine) -> Self {
        Self {
            error,
            engine: Some(Box::new(engine)),
        }
    }
}

impl GroupLease {
    pub(in crate::engine) fn check(&self, directory: &Path) -> Result<(), LlamaError> {
        let held = self.file.metadata()?;
        let current = fs::symlink_metadata(self.directory.join("engine.lock"))?;
        if !current.is_file()
            || (held.dev(), held.ino()) != (current.dev(), current.ino())
            || directory.canonicalize()? != self.directory
        {
            return Err(LlamaError::Invalid(
                "engine lease changed during worker launch",
            ));
        }
        Ok(())
    }

    pub(in crate::engine) async fn acquire(directory: &Path) -> Result<Self, LlamaError> {
        let directory = directory.canonicalize()?;
        let file = settled_engine_lease(&directory).await?;
        let writes = super::super::super::vram::WriteOrder::new(file.try_clone()?);
        Ok(Self {
            directory,
            file,
            writes,
        })
    }

    pub(in crate::engine::llama) async fn launch(
        &self,
        config: LlamaConfig,
        device: GpuSet,
    ) -> Result<LlamaEngine, LaunchFailure> {
        let mut failed = None;
        self.start(config, device, &mut failed)
            .await
            .map_err(|error| LaunchFailure {
                error,
                engine: failed,
            })
    }

    async fn start(
        &self,
        mut config: LlamaConfig,
        device: GpuSet,
        failed: &mut Option<Box<LlamaEngine>>,
    ) -> Result<LlamaEngine, LlamaError> {
        self.check(&config.production_lease_directory()?)?;
        let launch = Launch::Production {
            lease_directory: self.directory.clone(),
            lease: self.file.try_clone()?,
        };
        let layout = LinuxLayout::new(1, Layout::Fixed, KvCache::F16)
            .map_err(|_| LlamaError::Invalid("invalid independent worker layout"))?;
        // Staging resolves both files. Acquire the lock on the same
        // directory and pass the resolved files through to staging.
        config.weights = config.weights.canonicalize()?;
        config.projector = config
            .projector
            .as_ref()
            .map(std::fs::canonicalize)
            .transpose()?;
        let directory = config
            .weights
            .parent()
            .ok_or(LlamaError::Invalid("missing model directory"))?;
        if config
            .projector
            .as_ref()
            .is_some_and(|path| path.parent() != Some(directory))
        {
            return Err(LlamaError::Invalid(
                "independent worker files must share a model directory",
            ));
        }
        let store = Serving::acquire(directory)?;
        if config.weights.canonicalize()? != config.weights
            || config
                .projector
                .as_ref()
                .map(std::fs::canonicalize)
                .transpose()?
                != config.projector
            || !store.holds_directory(directory)?
        {
            return Err(LlamaError::Invalid(
                "model directory changed during worker launch",
            ));
        }
        let stores = BTreeMap::from([(config.model_id.clone(), store)]);
        let engine = LlamaEngine::launch_with_lease(
            config,
            Some(device),
            Vec::new(),
            stores,
            layout,
            Some((launch, failed)),
        )
        .await?;
        engine.gate.loader.share_writes(&self.writes);
        Ok(engine)
    }
}
