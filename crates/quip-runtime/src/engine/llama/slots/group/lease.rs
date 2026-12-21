//! Fixed-layout fixture for the independent worker study.
pub(in crate::engine) use crate::engine::llama::copies::GroupLease;
use crate::{
    capacity::elastic::{KvCache, Layout},
    engine::{
        llama::{GpuSet, LinuxLayout, LlamaConfig, LlamaEngine, LlamaError},
        weight_removal::Serving,
    },
};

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
    pub(in crate::engine::llama) async fn launch(
        &self,
        config: LlamaConfig,
        device: GpuSet,
    ) -> Result<LlamaEngine, LaunchFailure> {
        let layout = LinuxLayout::new(1, Layout::Fixed, KvCache::F16)
            .map_err(|_| LlamaError::Invalid("invalid independent worker layout"))?;
        let store = Serving::acquire(
            config
                .weights
                .parent()
                .ok_or(LlamaError::Invalid("missing model directory"))?,
        )
        .map_err(LlamaError::Io)?;
        let mut failed = None;
        self.start(config, device, &store, layout, &mut failed)
            .await
            .map_err(|error| LaunchFailure {
                error,
                engine: failed,
            })
    }
}
