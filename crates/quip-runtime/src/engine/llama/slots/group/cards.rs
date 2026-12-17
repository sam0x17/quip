//! Bind independent fixed workers to individual cards. The full host
//! reading and the selection for a particular member have different uses.
//! Never give a member the full set as a fallback.
use crate::{
    capacity::{
        elastic::{KvCache, Layout, ROOT_WINDOW},
        host::{DetectedGpus, GpuChoice, LLAMA_GPU, gpu::valid_uuid},
    },
    engine::{
        llama::{self, GpuLayout, GpuSet, LinuxLayout, LlamaError},
        llama_weights::GgufTier,
    },
};
use std::sync::Arc;

/// The initial two-card qualification requires full device details.
/// Keep the selected cards, driver, budgets and indexes stable throughout
/// this generation. A replacement can get a fresh reading in any order.
pub(in crate::engine) struct Cards {
    reviewed: DetectedGpus,
    order: [String; 2],
}

fn current(reading: &DetectedGpus, choice: &GpuChoice) -> bool {
    let Some(details) = reading.details.as_deref() else {
        return false;
    };
    let selected =
        LLAMA_GPU.select_all(&reading.devices, Some(details), Default::default(), choice);
    let [a, b] = selected.launched() else {
        return false;
    };
    let index = |i: usize| selected.used[i].details.as_ref().and_then(|d| d.index);
    &reading.choice == choice
        && choice.validate().is_ok()
        && reading.devices.len() == 2
        && details.len() == 2
        && selected == reading.selection
        && selected.missing.is_empty()
        && index(0).is_some()
        && index(1).is_some()
        && index(0) != index(1)
        && !a.device.uuid.eq_ignore_ascii_case(&b.device.uuid)
        && a.device.driver.as_deref().is_some_and(|s| !s.is_empty())
        && a.device.driver == b.device.driver
        && selected.launched().iter().all(|gpu| {
            let id = &gpu.device.uuid;
            !gpu.unqualified
                && valid_uuid(id)
                && choice.includes(id)
                && gpu.device.name == "NVIDIA GeForce RTX 4090"
                && gpu.device.compute_capability.as_deref() == Some("8.9")
                && gpu.device.memory_total_mib == Some(24_564)
        })
}

impl Cards {
    pub(in crate::engine) fn new(
        reading: &DetectedGpus,
        choice: &GpuChoice,
        groups: &[Vec<String>],
    ) -> Result<Self, LlamaError> {
        let [left, right] = groups else {
            return Err(LlamaError::GpuUnavailable);
        };
        let ([a], [b]) = (left.as_slice(), right.as_slice()) else {
            return Err(LlamaError::GpuUnavailable);
        };
        if !current(reading, choice)
            || a.eq_ignore_ascii_case(b)
            || ![a, b].into_iter().all(|id| {
                reading
                    .selection
                    .launched()
                    .iter()
                    .any(|gpu| &gpu.device.uuid == id)
            })
        {
            return Err(LlamaError::GpuUnavailable);
        }
        Ok(Self {
            reviewed: reading.clone(),
            order: [a.clone(), b.clone()],
        })
    }

    pub(in crate::engine) fn member(
        &self,
        fresh: &DetectedGpus,
        index: usize,
    ) -> Result<Arc<DetectedGpus>, LlamaError> {
        let id = self.order.get(index).ok_or(LlamaError::GpuUnavailable)?;
        if !current(fresh, &self.reviewed.choice)
            || fresh.selection != self.reviewed.selection
            || !fresh.choice.includes(id)
        {
            return Err(LlamaError::GpuUnavailable);
        }
        let choice = fresh.choice.restricted_to(std::slice::from_ref(id));
        let selection = LLAMA_GPU.select_all(
            &fresh.devices,
            fresh.details.as_deref(),
            Default::default(),
            &choice,
        );
        if !matches!(selection.launched(),[gpu] if &gpu.device.uuid==id && !gpu.unqualified)
            || !selection.missing.is_empty()
            || choice.percent(id) != self.reviewed.choice.percent(id)
        {
            return Err(LlamaError::GpuUnavailable);
        }
        Ok(Arc::new(DetectedGpus {
            choice,
            selection,
            ..fresh.clone()
        }))
    }

    /// No GPU queries until a reader is called. Derive the driver and
    /// CUDA device from the same selection as the launch configuration.
    pub(in crate::engine::llama) fn device(
        &self,
        fresh: &DetectedGpus,
        index: usize,
    ) -> Result<(Arc<DetectedGpus>, GpuSet), LlamaError> {
        let member = self.member(fresh, index)?;
        let set = GpuSet::launched_on(Some(&member))?;
        Ok((member, set))
    }

    /// The key only identifies the preset. Simultaneous measurements,
    /// eligibility and the model lease must be checked separately.
    pub(in crate::engine) fn preset_keys(&self, output: u32) -> Option<[String; 2]> {
        const MODEL: &str = "qwen4-abliterated";
        let catalog = quip_models::catalog::catalog_entry(MODEL)?;
        let tier = GgufTier::setup(catalog);
        let window = u32::try_from(ROOT_WINDOW).ok()?;
        if tier.id != "Q3_K_M" || output == 0 || output >= window {
            return None;
        }
        let worker = LinuxLayout::new(1, Layout::Fixed, KvCache::F16).ok()?;
        let key = |index| {
            let card = self.member(&self.reviewed, index).ok()?;
            let facts = card.facts();
            let layout = GpuLayout::for_tier(catalog, tier.files, &facts.split_devices()?).ok()?;
            let driver = card
                .selection
                .launched()
                .first()?
                .device
                .driver
                .as_deref()?;
            llama::reviewed_primary_digest(
                MODEL,
                tier.files,
                &layout,
                worker,
                (window, output),
                &facts.used,
                driver,
            )
        };
        Some([key(0)?, key(1)?])
    }
}
