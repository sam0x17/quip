//! Daemon-side adapters for managed inference processes.

mod linux_managed;
pub mod linux_provision;
pub mod llama;
pub mod llama_weights;
pub mod omlx;
mod verified_model;

use crate::{Result, RuntimeError};
pub use linux_managed::{ManagedLlamaPlan, check_candidate_host};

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
                .map_err(state_error),
            Self::Llama(engine) => engine
                .prepare_stop()
                .await
                .map(EngineShutdownPermit::Llama)
                .map_err(state_error),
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
