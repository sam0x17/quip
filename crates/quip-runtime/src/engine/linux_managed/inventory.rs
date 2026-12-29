//! Resolve every additional model against the same GPU snapshot as the
//! primary. Its receipt, launch limits and store lock belong to it alone.

use super::*;
use crate::{capacity::AppliedModel, engine::weight_removal::Serving};
use quip_models::catalog::MODEL_CATALOG;
use std::collections::BTreeMap;

pub(super) type Stores = BTreeMap<String, Serving>;

pub(super) struct OtherModel {
    pub plan: ManagedLlamaPlan,
    pub weights: VerifiedWeights,
    pub lease: Serving,
    pub capacity: ContextCapacity,
    pub target: CapacityTarget,
    pub earlier: validations::Earlier,
}

impl OtherModel {
    pub fn id(&self) -> &'static str {
        self.plan.catalog.id
    }

    pub fn applied(&self) -> AppliedModel {
        AppliedModel::new(
            &self.target.profile,
            &self.earlier.lookup,
            &self.capacity,
            1,
        )
    }
}

impl ManagedLlamaPlan {
    fn verified_other(
        &self,
        entry: &'static CatalogEntry,
    ) -> Option<(Self, VerifiedWeights, Serving)> {
        // A router cannot spawn a different server per worker. Never
        // advertise an unsupported companion to an existing installation.
        if !self.build.supports(entry) {
            return None;
        }
        let mut plan = self.clone();
        plan.managed.model = entry.id.into();
        plan.settings.execution = ExecutionSettings::ManagedLlamaCpp(plan.managed.clone());
        plan.catalog = entry;
        #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
        {
            plan.reviewed_pair = None;
        }
        let lease = plan.lease_store().ok()?;
        let weights = plan.verified_weights().ok()?;
        plan.tier = weights.tier;
        Some((plan, weights, lease))
    }

    pub(super) fn others(
        &self,
        state: &Path,
        gpus: &LaunchGpus,
        only: Option<&[String]>,
    ) -> Vec<OtherModel> {
        MODEL_CATALOG
            .iter()
            .filter(|entry| {
                entry.id != self.catalog.id
                    && only.is_none_or(|ids| ids.iter().any(|id| id == entry.id))
            })
            .filter_map(|entry| {
                let (plan, weights, lease) = self.verified_other(entry)?;
                let (capacity, _, resolution) = plan.resolve_launch(state, weights.tier, gpus);
                let (target, earlier) = resolution?;
                Some(OtherModel {
                    plan,
                    weights,
                    lease,
                    capacity,
                    target,
                    earlier,
                })
            })
            .collect()
    }

    pub(in crate::engine) async fn next_execution(
        &self,
        endpoint: EndpointConfig,
        state: &Path,
        ordinary: Option<LaunchedGpus>,
    ) -> RuntimeResult<ExecutionConfig> {
        let gpus = match ordinary.and_then(|devices| devices.snapshot) {
            Some(snapshot) => snapshot,
            None => Arc::new(self.read_gpus().await),
        };
        let plan = self.clone();
        let state = state.to_owned();
        tokio::task::spawn_blocking(move || {
            // The next launch opens the verified weights again. A new
            // installation at the same location may use another tier.
            let weights = plan.verified_weights().map_err(super::super::state_error)?;
            let others = plan.others(&state, &gpus, None);
            let mut config = plan.execution_serving(endpoint, &others)?;
            config.capacity = plan.resolve_launch(&state, weights.tier, &gpus).0;
            Ok(config)
        })
        .await
        .map_err(super::super::state_error)?
    }

    pub(in crate::engine) fn model_storage(&self) -> &crate::settings::ModelStorage {
        &self.settings.model_storage
    }

    /// A settings change takes effect at the next turn. Removal of the
    /// original primary also changes which weights a restart requires.
    pub(in crate::engine) fn replacing(
        &self,
        removed: &str,
        default: Option<&str>,
    ) -> Result<Option<Self>, LlamaError> {
        if removed != self.catalog.id {
            return Ok(None);
        }
        let id = default
            .filter(|id| *id != removed)
            .ok_or(LlamaError::Invalid("Choose another default first."))?;
        let (plan, _, _) = catalog_entry(id)
            .and_then(|entry| self.verified_other(entry))
            .ok_or(LlamaError::Invalid(
                "The new default model is not ready. Verify it before removing this one.",
            ))?;
        Ok(Some(plan))
    }
}
