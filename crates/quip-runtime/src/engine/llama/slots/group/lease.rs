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

impl GroupLease {
    pub(in crate::engine) async fn acquire(directory: &Path) -> Result<Self, LlamaError> {
        let directory = directory.canonicalize()?;
        let file = settled_engine_lease(&directory).await?;
        let writes = std::sync::Arc::new(tokio::sync::Mutex::new(file.try_clone()?));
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
        config: LlamaConfig,
        device: GpuSet,
        failed: &mut Option<Box<LlamaEngine>>,
    ) -> Result<LlamaEngine, LlamaError> {
        let held = self.file.metadata()?;
        let current = fs::symlink_metadata(self.directory.join("engine.lock"))?;
        if !current.is_file()
            || (held.dev(), held.ino()) != (current.dev(), current.ino())
            || config.production_lease_directory()? != self.directory
        {
            return Err(LlamaError::Invalid(
                "engine lease changed during worker launch",
            ));
        }
        let launch = Launch::Production {
            lease_directory: self.directory.clone(),
            lease: self.file.try_clone()?,
        };
        let layout = LinuxLayout::new(1, Layout::Fixed, KvCache::F16)
            .map_err(|_| LlamaError::Invalid("invalid independent worker layout"))?;
        // The inherited lock must cover this model's directory.
        let store = Serving::acquire(
            config
                .weights
                .parent()
                .ok_or(LlamaError::Invalid("missing model directory"))?,
        )?;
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
