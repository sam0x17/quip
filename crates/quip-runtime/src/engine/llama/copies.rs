//! Independent routers share one engine lock, one model lease and one
//! serialized VRAM history. A load remains local to the selected router.
use super::*;
use crate::engine::weight_removal::Serving;
use std::collections::BTreeSet;

pub(in crate::engine) struct GroupLease {
    directory: PathBuf,
    file: File,
    writes: vram::Writers,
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
        let writes = vram::WriteOrder::new(file.try_clone()?);
        Ok(Self {
            directory,
            file,
            writes,
        })
    }

    pub(super) async fn start(
        &self,
        mut config: LlamaConfig,
        device: GpuSet,
        store: &Serving,
        layout: LinuxLayout,
        failed: &mut Option<Box<LlamaEngine>>,
    ) -> Result<LlamaEngine, LlamaError> {
        self.check(&config.production_lease_directory()?)?;
        let launch = Launch::Production {
            lease_directory: self.directory.clone(),
            lease: self.file.try_clone()?,
        };
        config.weights = config.weights.canonicalize()?;
        config.projector = config
            .projector
            .as_ref()
            .map(fs::canonicalize)
            .transpose()?;
        let directory = config
            .weights
            .parent()
            .ok_or(LlamaError::Invalid("missing model directory"))?;
        if config
            .projector
            .as_ref()
            .is_some_and(|path| path.parent() != Some(directory))
            || !store.holds_directory(directory)?
        {
            return Err(LlamaError::Invalid(
                "independent worker files must share a model directory",
            ));
        }
        let stores = BTreeMap::from([(config.model_id.clone(), store.clone())]);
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

impl LlamaEngine {
    /// Each router starts unloaded and inherits the very same file locks.
    /// Wait for every launch even on failure, then reap the whole rejected
    /// generation before another placement may acquire those locks.
    pub(in crate::engine) async fn start_copies(
        configs: Vec<LlamaConfig>,
    ) -> Result<Self, LlamaError> {
        Self::start_copies_with(configs, |config| {
            GpuSet::launched_on(config.gpu_reading.as_deref())
        })
        .await
    }

    pub(super) async fn start_copies_with(
        configs: Vec<LlamaConfig>,
        resolve: impl Fn(&LlamaConfig) -> Result<GpuSet, LlamaError>,
    ) -> Result<Self, LlamaError> {
        if !(2..=crate::capacity::host::choice::MAX_CHOSEN_GPUS).contains(&configs.len()) {
            return Err(LlamaError::Invalid(
                "invalid independent llama.cpp worker count",
            ));
        }
        let first = &configs[0];
        let directory = first.production_lease_directory()?;
        let store = Serving::acquire(
            first
                .weights
                .parent()
                .ok_or(LlamaError::Invalid("missing model directory"))?,
        )?;
        let mut used = BTreeSet::new();
        let mut paths = BTreeSet::new();
        let mut devices = Vec::with_capacity(configs.len());
        for config in &configs {
            let device = resolve(config)?;
            if config.model_id != first.model_id
                || config.weights != first.weights
                || config.projector != first.projector
                || config.executable != first.executable
                || config.library_directory != first.library_directory
                || config.backend != first.backend
                || config.kv_cache != KvCache::F16
                || u64::from(config.context_tokens) > config.model_limit
                || config.allow_partial_offload
                || config.production_lease_directory()? != directory
                || !paths.insert(config.working_directory.canonicalize()?)
                || device
                    .gpus
                    .iter()
                    .any(|gpu| !gpu.qualified || !used.insert(gpu.uuid.to_ascii_lowercase()))
            {
                return Err(LlamaError::Invalid(
                    "inconsistent independent llama.cpp workers",
                ));
            }
            devices.push(device);
        }
        let lease = Arc::new(GroupLease::acquire(&directory).await?);
        let mut launches = tokio::task::JoinSet::new();
        for (index, (config, device)) in configs.into_iter().zip(devices).enumerate() {
            let lease = lease.clone();
            let store = store.clone();
            launches.spawn(async move {
                let mut failed = None;
                let result = lease
                    .start(config, device, &store, LinuxLayout::default(), &mut failed)
                    .await;
                (index, result, failed)
            });
        }
        let mut started = BTreeMap::new();
        let mut error = None;
        while let Some(outcome) = launches.join_next().await {
            match outcome {
                Ok((index, Ok(engine), _)) => {
                    started.insert(index, engine);
                }
                Ok((index, Err(reason), failed)) => {
                    if let Some(engine) = failed {
                        started.insert(index, *engine);
                    }
                    error.get_or_insert(reason);
                }
                Err(failure) => {
                    error.get_or_insert(LlamaError::Io(io::Error::other(failure)));
                }
            }
        }
        let ready = || {
            lease.check(&directory)?;
            for engine in started.values() {
                if !(engine.gate.owned)() {
                    return Err(LlamaError::ListenerUnverified);
                }
            }
            Ok(())
        };
        if let Some(reason) = error.or_else(|| ready().err()) {
            let mut stopped = Ok(());
            for engine in started.values_mut() {
                stopped = stopped.and(engine.stop_owned().await);
            }
            stopped?;
            return Err(reason);
        }
        let mut routers = started.into_values();
        let mut engine = routers.next().ok_or(LlamaError::StartupExit)?;
        engine.peers = routers.collect();
        engine.copy_lease = Some(lease);
        Ok(engine)
    }

    // Child::wait is cancellation-safe. The server polls this future alongside
    // user commands, and an already reaped child remains ready on the next poll.
    pub(super) async fn wait_for_copy_exit(&mut self) -> Result<(), LlamaError> {
        let (index, exit) = {
            let mut waits = std::iter::once(&mut self.child)
                .chain(self.peers.iter_mut().map(|router| &mut router.child))
                .map(|child| Box::pin(child.wait()))
                .collect::<Vec<_>>();
            std::future::poll_fn(|cx| {
                for (index, wait) in waits.iter_mut().enumerate() {
                    if let std::task::Poll::Ready(result) = wait.as_mut().poll(cx) {
                        return std::task::Poll::Ready((index, result));
                    }
                }
                std::task::Poll::Pending
            })
            .await
        };
        // The controller replaces the whole placement. Make the old gates
        // unavailable, but let an already running answer on a peer finish.
        for router in self.copies() {
            router.close_gates();
        }
        for (other, router) in self.copies().enumerate() {
            if index != other && router.gate.loader.wait_status().is_none() {
                drop(router.gate.transition.write().await);
            }
        }
        self.stop_owned().await?;
        exit?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
