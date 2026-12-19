//! Daemon-side adapters for managed inference processes.

mod controller;
mod generations;
mod linux_managed;
pub mod linux_provision;
pub mod llama;
pub mod llama_weights;
pub mod omlx;
pub mod pool;
mod residency;
pub(crate) mod transitions;
mod verified_model;
pub(crate) use verified_model::{is_unpinned_entry, removal as weight_removal};

use crate::{Result, RuntimeError, execution::protocol};
#[cfg(test)]
pub(crate) use controller::ProbeScript;
pub(crate) use controller::{
    EngineControl, EngineController, EnginePlan, EngineRequest, EngineRoutes, PROBE_CANCEL_BOUND,
    ProbeEnd, ProbeHandle, ProbeStop, SwapCheck, SwapEnd,
};
pub use controller::{EngineIntent, INVALID_ENGINE_INTENT, read_engine_intent};
pub use generations::{ProbeEngineClaim, ProbeGenerations};
pub use linux_managed::{
    ManagedLlamaPlan, ProbeStartError, candidate_host, check_candidate_host, runs_managed_llama,
};
use quip_types::{EngineActivity, ErrorCode};

pub(crate) enum EngineShutdownPermit {
    Omlx(omlx::OmlxShutdownPermit),
    Llama(llama::LlamaShutdownPermit),
}

pub(crate) enum ManagedEngine {
    Omlx(Box<omlx::OmlxEngine>),
    Llama(Box<llama::LlamaEngine>),
}

impl ManagedEngine {
    pub(crate) async fn wait_for_exit(&mut self) -> Result<()> {
        match self {
            Self::Omlx(engine) => engine.wait_for_exit().await.map_err(state_error),
            Self::Llama(engine) => engine.wait_for_exit().await.map_err(state_error),
        }
    }

    pub(crate) async fn prepare_stop(&mut self) -> Result<EngineShutdownPermit> {
        match self {
            Self::Omlx(engine) => engine
                .prepare_stop()
                .await
                .map(EngineShutdownPermit::Omlx)
                .map_err(|error| match error {
                    omlx::OmlxError::Busy => protocol(ErrorCode::Busy, error.to_string()).into(),
                    error => state_error(error),
                }),
            Self::Llama(engine) => engine
                .prepare_stop()
                .await
                .map(EngineShutdownPermit::Llama)
                .map_err(|error| match error {
                    llama::LlamaError::Busy => protocol(ErrorCode::Busy, error.to_string()).into(),
                    error => state_error(error),
                }),
        }
    }

    pub(crate) async fn stop_prepared(&mut self, permit: EngineShutdownPermit) -> Result<()> {
        match (self, permit) {
            (Self::Omlx(engine), EngineShutdownPermit::Omlx(permit)) => {
                engine.stop_prepared(permit).await.map_err(state_error)
            }
            (Self::Llama(engine), EngineShutdownPermit::Llama(permit)) => {
                engine.stop_prepared(permit).await.map_err(state_error)
            }
            _ => Err(state_error("shutdown permit belongs to another backend")),
        }
    }

    pub(crate) async fn status(&mut self) -> Result<Option<(u32, EngineActivity)>> {
        match self {
            Self::Omlx(engine) => Ok(engine.status().await.map_err(state_error)?.map(|status| {
                (
                    status.pid,
                    EngineActivity {
                        loaded_models: status.loaded_models,
                        loading_models: status.loading_models,
                        sleeping_models: 0,
                        active_requests: status.active_requests,
                        queued_requests: status.queued_requests,
                    },
                )
            })),
            Self::Llama(engine) => {
                let pid = engine.pid();
                Ok(engine
                    .status()
                    .await
                    .map_err(state_error)?
                    .map(|status| (pid, status)))
            }
        }
    }

    /// Why a dispatch is waiting for the GPU, while one is.
    pub(crate) fn gpu_wait(&self) -> Option<String> {
        match self {
            Self::Omlx(_) => None,
            Self::Llama(engine) => engine.gpu_wait(),
        }
    }

    pub(crate) async fn force_stop(&mut self) -> Result<()> {
        match self {
            Self::Omlx(engine) => engine.stop(true).await.map_err(state_error),
            Self::Llama(engine) => engine.stop_owned().await.map_err(state_error),
        }
    }

    pub(crate) async fn stop(&mut self, force: bool) -> Result<()> {
        match self {
            Self::Omlx(engine) => engine.stop(force).await.map_err(state_error),
            Self::Llama(engine) => engine.stop(force).await.map_err(state_error),
        }
    }
}

fn state_error(error: impl std::fmt::Display) -> RuntimeError {
    RuntimeError::State(error.to_string())
}
