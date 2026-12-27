//! Only an explicit diagnostic may replace the ordinary one-slot launch.

use super::*;
use crate::{
    SettingsStamp, SettingsStore,
    capacity::{elastic::KvCache, plan::MINIMUM_CONTEXT},
    engine::{ManagedLlamaPlan, ProbeGenerations, linux_managed::OverlapBinding},
};

const CHANGED: &str =
    "The model, GPU allocation or saved settings changed during the overlap diagnostic.";

pub(in crate::engine::controller::probe) struct Overlap {
    stamp: SettingsStamp,
    binding: OverlapBinding,
}

impl Overlap {
    pub(in crate::engine::controller::probe) fn bind(
        llama: &ManagedLlamaPlan,
        paths: &RuntimePaths,
        target: &CapacityTarget,
        reading: &DetectedGpus,
    ) -> Result<Self, String> {
        let snapshot = SettingsStore::open(&paths.config)
            .and_then(|store| store.load())
            .map_err(|_| CHANGED)?;
        if !llama.matches_overlap_settings(&snapshot.settings)
            || snapshot.settings.effective_gpus() != reading.choice
            || target.profile.instances != 1
        {
            return Err(CHANGED.into());
        }
        let binding = llama.overlap_binding(target, reading)?;
        Ok(Self {
            stamp: snapshot.stamp,
            binding,
        })
    }

    /// Recheck the whole binding while production can still serve requests.
    pub(in crate::engine::controller::probe) async fn before_stop(
        &self,
        plan: &EnginePlan,
        paths: &RuntimePaths,
    ) -> Result<(), super::super::ProductionError> {
        if let EnginePlan::Llama(llama) = plan
            && self.refresh(llama, paths).await.is_some()
        {
            return Ok(());
        }
        Err(super::super::ProductionError::Busy(CHANGED.into()))
    }

    /// No suspension between this last settings read and route revocation.
    pub(in crate::engine::controller::probe) fn check_settings(
        &self,
        paths: &RuntimePaths,
    ) -> Result<(), super::super::ProductionError> {
        if !SettingsStore::open(&paths.config)
            .and_then(|store| store.load())
            .is_ok_and(|current| current.stamp == self.stamp)
        {
            return Err(super::super::ProductionError::Busy(CHANGED.into()));
        }
        Ok(())
    }

    /// Re-read the hardware after the drain and again after checked shutdown.
    /// Free memory is sampled separately. Compare identities and budgets here.
    async fn refresh(
        &self,
        plan: &ManagedLlamaPlan,
        paths: &RuntimePaths,
    ) -> Option<Arc<DetectedGpus>> {
        let (target, inventory) = plan.probe_target().await?;
        let gpus = inventory.reading?;
        if self.binding != plan.overlap_binding(&target, &gpus).ok()?
            || !super::super::matches_saved_gpus(
                paths,
                &self.stamp,
                &target.profile.model,
                Some(&gpus),
            )
        {
            return None;
        }
        Some(gpus)
    }

    pub(super) async fn start(
        &self,
        plan: &ManagedLlamaPlan,
        probe: &ProbeGenerations,
        paths: &RuntimePaths,
        spec: EngineSpec,
    ) -> Result<llama::ProbeRouter, ProbeStartError> {
        if spec.context_tokens != MINIMUM_CONTEXT
            || spec.instances != 1
            || spec.mac_rows.is_some()
            || spec.kv_cache != KvCache::F16
            || spec.ple_ssd_offload
            || spec.partial_offload
        {
            return Err(crate::engine::state_error("Invalid overlap worker configuration.").into());
        }
        let gpus = self
            .refresh(plan, paths)
            .await
            .ok_or_else(|| crate::engine::state_error(CHANGED))?;
        plan.spawn_overlap(probe, &self.binding, gpus).await
    }

    pub(super) async fn measure(
        &self,
        linux: &mut LinuxMeasurement<LlamaProbeEngines, LinuxSampler>,
        context: &mut MeasureContext<'_>,
    ) -> Measured {
        let run = linux.engines_mut().run_id.clone();
        let result = linux
            .measure_overlap(context, self.binding.target(&run))
            .await;
        if matches!(result, Measured::Overlap(_)) {
            let engines = linux.engines_mut();
            let EnginePlan::Llama(plan) = &*engines.plan else {
                return Measured::Failed(CHANGED.into());
            };
            if self.refresh(plan, &engines.paths).await.is_none() {
                return Measured::Failed(CHANGED.into());
            }
        }
        result
    }
}

impl DaemonMeasurement {
    pub(in crate::engine::controller::probe) async fn overlap(
        plan: Arc<EnginePlan>,
        paths: &RuntimePaths,
        run_id: &str,
        target: &CapacityTarget,
        gpus: Option<Arc<DetectedGpus>>,
    ) -> Result<Self, String> {
        let (EnginePlan::Llama(llama), Some(reading)) = (&*plan, gpus.as_deref()) else {
            return Err(
                "The overlap diagnostic needs managed llama.cpp on two qualified Linux GPUs."
                    .into(),
            );
        };
        let check = Overlap::bind(llama, paths, target, reading)?;
        // Reuse the verified model, sampler, limits, prediction and ownership
        // of an ordinary probe. Never give it an ordinary measurement mode.
        let mut measurement = Self::new(
            plan,
            paths,
            run_id,
            target,
            &CapacityProbeRequest::default(),
            gpus,
            None,
        )
        .await?;
        let Self::Linux(linux) = &mut measurement else {
            return Err(CHANGED.into());
        };
        linux.engines_mut().overlap = Some(Arc::new(check));
        Ok(measurement)
    }
}
