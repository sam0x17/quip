//! Bind the private two-slot probe before stopping the serving engine.

use super::*;
use crate::{
    capacity::{
        digest,
        elastic::Layout,
        host::{LLAMA_GPU, gpu::valid_uuid},
        plan::MINIMUM_CONTEXT,
        probe::overlap::{OUTPUT, Target},
    },
    engine::{llama::DiagnosticPreset, state_error},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::engine) struct OverlapBinding {
    launch: CapacityTarget,
    choice: GpuChoice,
    preset: DiagnosticPreset,
    allocation: String,
}

impl OverlapBinding {
    pub(in crate::engine) fn target<'a>(&'a self, run_id: &'a str) -> Target<'a> {
        Target {
            run_id,
            shape: self.preset.worker,
            backend_window: MINIMUM_CONTEXT,
            primary_digest: &self.preset.primary_digest,
            allocation_digest: &self.allocation,
        }
    }
}

impl ManagedLlamaPlan {
    /// An edit may have been saved before the controller acquired its
    /// snapshot but after this model was configured. Never measure stale
    /// context, output, storage or offload settings under the new stamp.
    pub(in crate::engine) fn matches_overlap_settings(&self, saved: &Settings) -> bool {
        matches!(&saved.execution, ExecutionSettings::ManagedLlamaCpp(model) if model == &self.managed)
            && self.settings.model_storage == saved.model_storage
            // The GPU choice is live. Check it against the current reading
            // and the saved effective limits, not the daemon's startup copy.
            && self.settings.capacity.allow_partial_offload == saved.capacity.allow_partial_offload
    }

    fn check_overlap_target(
        &self,
        target: &CapacityTarget,
        gpus: &DetectedGpus,
    ) -> Result<(), String> {
        let host = (self.host)();
        if gpus.choice != self.saved_choice()
            || self
                .capacity_target_on(self.tier, &host, &gpus.receipt_facts())
                .as_ref()
                != Some(target)
        {
            return Err("The managed model, host or GPU selection changed.".into());
        }
        if target.allow_partial_offload || target.configured < MINIMUM_CONTEXT {
            return Err(
                "The overlap probe requires full GPU offload and a 32,768-token window.".into(),
            );
        }
        if self.build != linux_provision::Build::B13085 {
            return Err("The overlap probe requires the Qwen4 b13085 server.".into());
        }
        if self.catalog.family != quip_models::catalog::QWEN4_FAMILY || self.tier.id != "Q3_K_M" {
            return Err("The overlap probe requires Qwen4 Q3_K_M weights.".into());
        }
        let selection = LLAMA_GPU.select_all(
            &gpus.devices,
            gpus.details.as_deref(),
            self.gpu_options(),
            &gpus.choice,
        );
        let cards = selection.launched();
        let linux = host.linux().ok_or("The overlap probe requires Linux.")?;
        if selection != gpus.selection
            || !selection.missing.is_empty()
            || selection.listed != gpus.devices.len()
            || cards.len() != 2
            || cards[0]
                .device
                .uuid
                .eq_ignore_ascii_case(&cards[1].device.uuid)
            || selection
                .shared_driver()
                .is_none_or(|driver| Some(driver) != linux.driver.as_deref())
            || cards.iter().any(|card| {
                let id = &card.device.uuid;
                !valid_uuid(id)
                    || !linux.gpus.iter().any(|gpu| {
                        gpu.model == card.device.name
                            && gpu
                                .uuid
                                .as_deref()
                                .is_some_and(|uuid| uuid.eq_ignore_ascii_case(id))
                    })
            })
        {
            return Err("The overlap probe needs two verified RTX 4090s on one driver.".into());
        }
        Ok(())
    }

    pub(in crate::engine) fn overlap_binding(
        &self,
        target: &CapacityTarget,
        gpus: &DetectedGpus,
    ) -> Result<OverlapBinding, String> {
        self.check_overlap_target(target, gpus)?;
        let (environment, weights) = self.verified_inputs().map_err(|error| error.to_string())?;
        if weights.tier != self.tier {
            return Err(
                "The installed weights tier changed. Restart Quip before probing again.".into(),
            );
        }
        let config = self.launch_config(
            (environment.executable(), environment.library_directory()),
            &weights,
            &ContextCapacity::configured(MINIMUM_CONTEXT),
            self.state_dir.join("managed-llama"),
            Some(Arc::new(gpus.clone())),
        );
        if u64::from(config.output_tokens) < OUTPUT {
            return Err(format!(
                "The overlap probe requires at least {OUTPUT} output tokens."
            ));
        }
        let worker = LinuxLayout::new(2, Layout::Fixed, KvCache::F16)?;
        let preset = config
            .diagnostic_preset(worker)
            .map_err(|error| error.to_string())?;
        // No saved plan can authorize this measurement. Include the exact
        // admission budget as well as the checked host and worker identities.
        let allocation = digest(&[
            "llama-probe-overlap-v1",
            &target.profile.digest(),
            &preset.primary_digest,
            &preset.budget_digest,
        ]);
        Ok(OverlapBinding {
            launch: target.clone(),
            choice: gpus.choice.clone(),
            preset,
            allocation,
        })
    }

    pub(in crate::engine) async fn spawn_overlap(
        &self,
        probe: &ProbeGenerations,
        binding: &OverlapBinding,
        gpus: Arc<DetectedGpus>,
    ) -> Result<ProbeRouter, ProbeStartError> {
        self.check_overlap_target(&binding.launch, &gpus)
            .map_err(state_error)?;
        if binding.choice != gpus.choice {
            return Err(state_error("The overlap probe allocation changed.").into());
        }
        let current = self.probe_choice_check(Some(&gpus));
        self.start_probe_with(
            probe,
            MINIMUM_CONTEXT as u32,
            false,
            Some(gpus),
            |config, mut preset| {
                preset.gpu_choice = Some(current);
                preset.diagnostic = Some(binding.preset.clone());
                ProbeRouter::spawn(config, preset)
            },
        )
        .await
    }
}
