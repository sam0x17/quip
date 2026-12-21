//! Only the resident model may load. Switching waits for the previous
//! worker to exit before admitting dispatch to the next one.

use super::{LlamaEngine, LlamaError, LlamaGate, idle::Release};
use crate::engine::residency::{Residency, Unload, UnloadError, UnloadFuture};
use quip_agent::executor::InferenceGate;
use std::{
    collections::BTreeMap,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

impl LlamaEngine {
    pub(in crate::engine) fn gate_for(
        &self,
        id: &str,
    ) -> Result<Arc<dyn InferenceGate>, LlamaError> {
        let gate = self.gates.get(id).ok_or(LlamaError::InvalidStatus)?;
        Ok(gate.clone())
    }

    pub(in crate::engine) fn residency(&self, idle: Option<Duration>) -> Arc<Residency> {
        Residency::new(Arc::new(Workers(self.gates.clone())), idle)
    }

    /// Removal already excludes new routes to this model. A model
    /// installed after launch has no worker in the current generation.
    pub(in crate::engine) async fn release_for_removal(
        &self,
        model: &str,
    ) -> Result<(), LlamaError> {
        for gate in self.copies().filter_map(|router| router.gates.get(model)) {
            gate.release().await?;
        }
        Ok(())
    }
}

impl LlamaGate {
    async fn release(&self) -> Result<(), LlamaError> {
        // A waiter on the next worker already holds a read guard. Only
        // shutdown requires an exclusive guard over the entire router.
        let _guard = self.transition.try_read().map_err(|_| LlamaError::Busy)?;
        if !self.accepting.load(Ordering::Acquire) {
            return Err(LlamaError::ListenerUnverified);
        }
        match self.activity.release(&self.loader.router).await? {
            Release::Unloaded => Ok(()),
            Release::Busy => Err(LlamaError::Busy),
        }
    }
}

struct Workers(BTreeMap<String, Arc<LlamaGate>>);

impl Unload for Workers {
    fn unload<'a>(&'a self, model: &'a str) -> UnloadFuture<'a> {
        Box::pin(async move {
            let gate = self.0.get(model).ok_or_else(|| {
                UnloadError::Failed("The previous model is missing from the router.".into())
            })?;
            gate.release().await.map_err(|error| match error {
                LlamaError::Busy => UnloadError::Pending(error.to_string()),
                _ => UnloadError::Failed(error.to_string()),
            })
        })
    }
}
