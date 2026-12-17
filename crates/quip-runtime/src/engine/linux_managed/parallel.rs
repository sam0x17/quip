//! Size a single shared cache across the selected cards. A chat's
//! advertised context is independent of the physical size of the cache.
use super::*;
use crate::capacity::{host::gpu::GpuFreeMemory, plan::fit_shared};

#[derive(Debug, Eq, PartialEq)]
pub(super) struct Candidate {
    pub layout: LinuxLayout,
    /// Additional slots fit the configured limits once other work releases memory.
    pub constrained: bool,
    pub primary_digest: String,
    pub ordinary_digest: String,
    #[cfg(test)]
    pub review: Option<crate::capacity::elastic::pair_check::Reviewed>,
}

// Match by stable UUID, never by row number. Free memory is a snapshot.
// The worker checks again before load and at dispatch.
fn available(reading: &DetectedGpus, free: &[GpuFreeMemory]) -> Option<Vec<u64>> {
    reading
        .selection
        .launched()
        .iter()
        .map(|gpu| {
            let device = &gpu.device;
            let mut rows = free
                .iter()
                .filter(|r| r.uuid.eq_ignore_ascii_case(&device.uuid));
            let mib = rows.next()?.free_mib?;
            (rows.next().is_none() && mib <= device.memory_total_mib?).then_some(mib)
        })
        .collect()
}

impl ManagedLlamaPlan {
    pub(super) async fn parallel(
        &self,
        gpus: &LaunchGpus,
        tier: GgufTier,
        config: LlamaConfig,
        _resolution: &(CapacityTarget, validations::Earlier),
        staged: Option<LinuxLayout>,
    ) -> Option<Candidate> {
        let reading = gpus.reading.as_deref()?;
        let cards = reading.selection.launched();
        if cards.is_empty() || cards.iter().any(|g| g.unqualified) {
            return None;
        }
        let limits = (config.context_tokens, config.output_tokens);
        #[cfg(test)]
        if let Some(expected) = self.reviewed_pair.as_deref() {
            let review = crate::capacity::elastic::pair_check::verified_worker(
                &self.state_dir,
                expected,
                &gpus.host,
                reading,
                &_resolution.0,
                &_resolution.1,
                limits,
            )?;
            return Some(Candidate {
                constrained: false,
                layout: review.layout,
                primary_digest: review.primary_digest.clone(),
                ordinary_digest: review.ordinary_digest.clone(),
                review: Some(review),
            });
        }
        let layout = llama::GpuLayout::for_tier(
            self.catalog,
            tier.files,
            &gpus.facts().known()?.split_devices()?,
        )
        .ok()?;
        let driver = cards.first()?.device.driver.as_deref()?;
        if cards
            .iter()
            .any(|g| g.device.driver.as_deref() != Some(driver))
        {
            return None;
        }
        let ids = cards
            .iter()
            .map(|g| g.device.uuid.clone())
            .collect::<Vec<_>>();
        let ordinary_digest = llama::reviewed_primary_digest(
            self.catalog.id,
            tier.files,
            &layout,
            LinuxLayout::default(),
            limits,
            &ids,
            driver,
        )?;
        let window = u64::from(config.context_tokens);
        let maximum = config.model_limit;
        let ceiling = layout.packing(config.placement, gpus.facts().known()?, window, maximum)?;
        let inventory = self.inventory.clone();
        let live = tokio::task::spawn_blocking(move || {
            let free = available(
                config.gpu_reading.as_deref()?,
                &inventory.free_memory().ok()?,
            )?;
            let host = inventory.available_ram_kib()?;
            fit_shared(window, maximum, |shape| {
                if shape.sequences() > ceiling || staged.is_some_and(|wanted| wanted != shape) {
                    return None;
                }
                let (key, needs, extra) = config.shared_fit(shape).ok()?;
                (needs.len() == free.len()
                    && needs.iter().zip(&free).all(|(need, have)| need <= have)
                    && host >= llama::MINIMUM_POOL_RAM_KIB + extra.div_ceil(1024))
                .then_some(key)
            })
        })
        .await
        .ok()?;
        // A temporary shortage must not permanently disable parallelism.
        // Keep the same inventory and window while serving one at a time.
        let (layout, primary_digest) =
            live.unwrap_or_else(|| (LinuxLayout::default(), ordinary_digest.clone()));
        Some(Candidate {
            layout,
            constrained: layout.sequences() < ceiling,
            primary_digest,
            ordinary_digest,
            #[cfg(test)]
            review: None,
        })
    }
}
