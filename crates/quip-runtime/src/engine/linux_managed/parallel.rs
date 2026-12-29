//! Size a single shared cache across the selected cards. A chat's
//! automatic window can be smaller than the usable cache.
use super::recovery::Retry;
use super::*;
use crate::capacity::{host::gpu::GpuFreeMemory, plan::fit_shared};

#[derive(Debug, Eq, PartialEq)]
pub(super) struct Candidate {
    pub layout: LinuxLayout,
    pub retry: Option<Retry>,
    pub primary_digest: String,
    pub ordinary_digest: String,
    #[cfg(test)]
    pub review: Option<crate::capacity::elastic::pair_check::Reviewed>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Growth {
    free_mib: Vec<u64>,
    host_kib: u64,
}

impl Growth {
    fn next(config: &LlamaConfig, current: LinuxLayout, ceiling: LinuxLayout) -> Option<Self> {
        if current.sequences() != ceiling.sequences()
            || current.usable_pool()? >= ceiling.usable_pool()?
        {
            return None;
        }
        let size = u64::from(current.shared_pool()?) + crate::capacity::plan::GRANULARITY;
        let next =
            LinuxLayout::shared(current.sequences(), current.kv_cache, size.try_into().ok()?)
                .ok()?;
        let (_, free_mib, extra) = config.shared_fit(next).ok()?;
        Some(Self {
            free_mib,
            host_kib: llama::MINIMUM_POOL_RAM_KIB + extra.div_ceil(1024),
        })
    }

    fn fits(&self, reading: &DetectedGpus, inventory: &dyn GpuInventory) -> Option<bool> {
        let free = available(reading, &inventory.free_memory().ok()?)?;
        Some(
            self.free_mib.len() == free.len()
                && self
                    .free_mib
                    .iter()
                    .zip(free)
                    .all(|(need, have)| *need <= have)
                && inventory.available_ram_kib()? >= self.host_kib,
        )
    }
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
    /// Keep the ordinary chat's output budget, but let the shared worker
    /// accept the higher budget of an explicit window. Both the staged
    /// digest and the launched preset must include this same predict cap.
    pub(super) fn shared_output(&self, config: &mut LlamaConfig, capacity: &ContextCapacity) {
        if capacity.can_grow_shared() {
            let limit = self
                .managed
                .output_tokens
                .unwrap_or(ManagedLlamaSettings::MAX_DERIVED_OUTPUT_TOKENS);
            config.output_tokens = config.output_tokens.max(
                limit
                    .min(ManagedLlamaSettings::MAX_DERIVED_OUTPUT_TOKENS)
                    .min(config.context_tokens.saturating_sub(1)),
            );
        }
    }

    pub(super) async fn parallel(
        &self,
        gpus: &LaunchGpus,
        tier: GgufTier,
        mut config: LlamaConfig,
        capacity: &ContextCapacity,
        _resolution: &(CapacityTarget, validations::Earlier),
        staged: Option<LinuxLayout>,
    ) -> Option<Candidate> {
        // The shared worker's memory and cache checks are specific to Qwen4.
        if self.build != linux_provision::Build::B13085
            || self.catalog.family != quip_models::catalog::QWEN4_FAMILY
        {
            return None;
        }
        let reading = gpus.reading.as_deref()?;
        let cards = reading.selection.launched();
        let driver = reading.selection.shared_driver()?;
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
                retry: None,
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
        let ceiling = llama::GpuLayout::packing(
            self.catalog,
            tier.files,
            gpus.facts().known()?,
            capacity,
            maximum,
        )?;
        self.shared_output(&mut config, capacity);
        let grow = capacity.can_grow_shared();
        let inventory = self.inventory.clone();
        let observed = tokio::task::spawn_blocking(move || {
            let free = available(
                config.gpu_reading.as_deref()?,
                &inventory.free_memory().ok()?,
            )?;
            let host = inventory.available_ram_kib()?;
            let price = |shape: LinuxLayout| {
                if shape.sequences() > ceiling.sequences() {
                    return None;
                }
                let (key, needs, extra) = config.shared_fit(shape).ok()?;
                (needs.len() == free.len()
                    && needs.iter().zip(&free).all(|(need, have)| need <= have)
                    && host >= llama::MINIMUM_POOL_RAM_KIB + extra.div_ceil(1024))
                .then_some(key)
            };
            // Revalidate the exact staged layout. Freeing memory during
            // startup must not replace it with a different, larger plan.
            let fitted = match staged {
                Some(shape) => price(shape).map(|key| (shape, key)),
                None => fit_shared(window, maximum, grow, price),
            };
            Some(fitted.map(|(shape, key)| (shape, key, Growth::next(&config, shape, ceiling))))
        })
        .await
        .ok()?;
        // Without telemetry, keep the ordinary launch on cards that
        // cannot even fit a second full window. A measured shortage
        // still participates in the normal retry policy.
        if observed.is_none()
            && ceiling.usable_pool()? < 2 * window.min(crate::capacity::elastic::ROOT_WINDOW)
        {
            return None;
        }
        let live = observed.flatten();
        // A temporary shortage must not permanently disable parallelism.
        // Keep the same inventory and window while serving one at a time.
        let (layout, primary_digest, growth) =
            live.unwrap_or_else(|| (LinuxLayout::default(), ordinary_digest.clone(), None));
        Some(Candidate {
            layout,
            retry: if layout.sequences() < ceiling.sequences() {
                Some(Retry::MoreSlots)
            } else {
                growth.map(|target| Retry::MoreCache {
                    target,
                    ready: false,
                })
            },
            primary_digest,
            ordinary_digest,
            #[cfg(test)]
            review: None,
        })
    }
}

impl LaunchedGpus {
    pub(in crate::engine) fn cache_check_due(&self, now: tokio::time::Instant) -> bool {
        matches!(self.recovery.as_deref(), Some(Recovery::Parallel {
            retry: Some(Retry::MoreCache { ready: false, .. }), since, backoff, ..
        }) if now >= *since + *backoff)
    }

    pub(in crate::engine) fn expanding_cache(&self) -> bool {
        matches!(
            self.recovery.as_deref(),
            Some(Recovery::Parallel {
                retry: Some(Retry::MoreCache { ready: true, .. }),
                ..
            })
        )
    }

    /// This check runs on a blocking thread. Keep the current router if
    /// the devices or their measured capacity no longer match its launch.
    pub(in crate::engine) fn can_expand_cache(&self, plan: &ManagedLlamaPlan) -> bool {
        let Some(Recovery::Parallel {
            retry: Some(Retry::MoreCache { target, .. }),
            ..
        }) = self.recovery.as_deref()
        else {
            return false;
        };
        let fresh = read_launch_gpus(
            &plan.state_dir,
            &plan.host,
            plan.inventory.as_ref(),
            plan.gpu_options(),
            &self.launch_choice(),
        );
        let Some(reading) = fresh.reading.as_deref() else {
            return false;
        };
        if reading.selection.shared_driver().is_none()
            || self.used != reading.facts().used
            || self.skipped_budget != reading.selection.skipped_budget(&reading.choice)
            || target.fits(reading, plan.inventory.as_ref()) != Some(true)
        {
            return false;
        }
        let (capacity, applied, resolution) =
            plan.resolve_launch(&plan.state_dir, plan.tier, &fresh);
        self.limit == Some(capacity.limit)
            && self.profile == resolution.map(|(target, _)| target.profile.digest())
            && self.check_measurement(applied.as_ref()).is_ok()
    }

    #[cfg(test)]
    pub(in crate::engine) fn expire_cache_check(&mut self) {
        if let Some(Recovery::Parallel {
            since,
            backoff,
            retry: Some(Retry::MoreCache { .. }),
            ..
        }) = self.recovery.as_deref_mut()
        {
            *since = tokio::time::Instant::now() - *backoff;
        }
    }

    pub(in crate::engine) fn cache_checked(&mut self, fits: bool) {
        if let Some(Recovery::Parallel {
            retry: Some(Retry::MoreCache { ready, .. }),
            since,
            ..
        }) = self.recovery.as_deref_mut()
        {
            *ready = fits;
            if !fits {
                *since = tokio::time::Instant::now();
            }
        }
    }
}
