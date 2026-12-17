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
}

impl GroupLease {
    pub(in crate::engine) async fn acquire(directory: &Path) -> Result<Self, LlamaError> {
        let directory = directory.canonicalize()?;
        let file = settled_engine_lease(&directory).await?;
        Ok(Self { directory, file })
    }

    pub(in crate::engine::llama) async fn launch(
        &self,
        config: LlamaConfig,
        device: GpuSet,
        store: Serving,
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
        let stores = BTreeMap::from([(config.model_id.clone(), store)]);
        LlamaEngine::launch_with_lease(
            config,
            Some(device),
            Vec::new(),
            stores,
            layout,
            Some(launch),
        )
        .await
    }
}
