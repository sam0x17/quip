//! A cold generation can give each concurrent request its own model.
//! Each group owns disjoint devices. Starting a router does not load its
//! weights. Only a dispatched request can do that, under the live GPU guard.
use super::{single::SingleFailure, *};
use crate::{
    capacity::{
        host::{LLAMA_GPU, choice::MAX_CHOSEN_GPUS, gpu::GpuFreeMemory},
        plan::{
            MIB,
            vram::{VramModel, free_for_limit, required_free_bytes},
        },
    },
    engine::{
        residency::{NoUnload, Residency},
        state_error,
    },
};
use std::time::Duration;

type Check = (CapacityTarget, validations::Earlier);

struct Copy {
    reading: Arc<DetectedGpus>,
    capacity: ContextCapacity,
    check: Check,
    digest: String,
    needs: Vec<u64>,
}

pub(in crate::engine) struct Copies {
    launch: LaunchGpus,
    original: Check,
    workers: Vec<Copy>,
}

impl LaunchedGpus {
    // Avoid queueing a swap for a window that plainly needs the entire
    // machine. This uses totals only. Admission always takes fresh readings.
    pub(in crate::engine) fn might_copy(&self, window: u64) -> bool {
        let Some(cost) = self.copy_cost.as_deref() else {
            return false;
        };
        let Some(reading) = self.snapshot.as_ref().and_then(|s| s.reading.as_ref()) else {
            return false;
        };
        let cards = reading
            .selection
            .launched()
            .iter()
            .filter(|gpu| !gpu.unqualified);
        let count = cards.clone().count();
        if !(2..=MAX_CHOSEN_GPUS).contains(&count)
            || !(1..quip_types::FULL_CONTEXT_TOKENS).contains(&window)
        {
            return false;
        }
        let single = required_free_bytes(cost, window);
        let singles = cards
            .filter(|card| {
                let device = &card.device;
                device.memory_total_mib.is_some_and(|mib| {
                    free_for_limit(
                        mib.saturating_mul(MIB),
                        self.choice.limit_mib(&device.uuid, Some(mib)),
                    ) >= single
                })
            })
            .count();
        singles + (count - singles) / 2 >= 2
    }
}

fn available(reading: &DetectedGpus, free: &[GpuFreeMemory], id: &str) -> Option<u64> {
    let total = reading
        .selection
        .launched()
        .iter()
        .find(|gpu| gpu.device.uuid == id)?
        .device
        .memory_total_mib?;
    let mut rows = free.iter().filter(|row| row.uuid.eq_ignore_ascii_case(id));
    let mib = rows.next()?.free_mib?;
    if mib == 0 || mib > total || rows.next().is_some() {
        return None;
    }
    Some(
        free_for_limit(
            mib.checked_mul(MIB)?,
            reading.choice.limit_mib(id, Some(total)),
        ) / MIB,
    )
}

impl Copy {
    fn fits(&self, free: &[GpuFreeMemory]) -> bool {
        let cards = self.reading.selection.launched();
        cards.len() == self.needs.len()
            && cards.iter().zip(&self.needs).all(|(card, need)| {
                available(&self.reading, free, &card.device.uuid).is_some_and(|have| have >= *need)
            })
    }
}

impl ManagedLlamaPlan {
    pub(super) fn copy_cost(&self) -> Option<VramModel> {
        // Single-router test launchers cannot start a group. Never fall
        // through to the system launcher from an injected inventory.
        #[cfg(test)]
        self.copy_runtime.as_ref()?;
        if self.build != linux_provision::Build::B13085
            || self.managed.max_active_runs < 2
            || self.settings.capacity.allow_partial_offload
        {
            return None;
        }
        let placement = WeightPlacement::full_offload(
            self.tier.files.weights_bytes,
            self.tier.files.projector_bytes,
        );
        Some(VramModel {
            weights_bytes: placement.gpu_bytes,
            projector_bytes: placement.projector_bytes,
            overhead: OverheadEstimate::find(
                self.catalog.linux_candidate.gguf_architecture,
                self.catalog.linux_candidate.backend_source_revision,
            )?,
        })
    }

    fn copy_on(
        &self,
        launch: &LaunchGpus,
        ids: &[String],
        window: u64,
        cost: &VramModel,
    ) -> Option<Copy> {
        let mut reading = launch.reading.as_deref()?.clone();
        reading.choice = reading.choice.restricted_to(ids);
        reading.selection = LLAMA_GPU.select_all(
            &reading.devices,
            reading.details.as_deref(),
            self.gpu_options(),
            &reading.choice,
        );
        let facts = reading.facts();
        if facts.used.len() != ids.len() || facts.used.iter().any(|id| !ids.contains(id)) {
            return None;
        }
        let layout =
            llama::GpuLayout::for_tier(self.catalog, self.tier.files, &facts.split_devices()?)
                .ok()?;
        let needs = if ids.len() == 1 {
            vec![required_free_bytes(cost, window).div_ceil(MIB)]
        } else {
            layout.split_forecast(cost, window)?
        };
        let reading = Arc::new(reading);
        let gpu = LaunchGpus {
            host: launch.host.clone(),
            reading: Some(reading.clone()),
        };
        let (mut capacity, _, check) = self.resolve_launch(&self.state_dir, self.tier, &gpu);
        // Independent copies cannot borrow spare capacity from a
        // shared cache. Preserve their measured per-copy bounds.
        if capacity.instances != 1
            || (capacity.limit < window
                && (capacity.measured.is_some() || !capacity.can_grow_shared()))
            || window > capacity.configured
            || capacity.model_limit.is_some_and(|max| window > max)
        {
            return None;
        }
        capacity.limit = window;
        let digest = llama::reviewed_primary_digest(
            self.catalog.id,
            self.tier.files,
            &layout,
            LinuxLayout::default(),
            self.launch_limits(&capacity),
            &facts.used,
            reading.selection.shared_driver()?,
        )?;
        Some(Copy {
            reading,
            capacity,
            check: check?,
            digest,
            needs,
        })
    }

    pub(in crate::engine) async fn copies_for(
        &self,
        ordinary: &LaunchedGpus,
        window: u64,
    ) -> Option<Copies> {
        if !ordinary.might_copy(window) || self.saved_choice() != ordinary.choice {
            return None;
        }
        let cost = ordinary.copy_cost.as_deref()?;
        let launch = self.read_choice(ordinary.choice.clone()).await;
        let reading = launch.reading.as_deref()?;
        let previous = ordinary.snapshot.as_ref()?;
        if previous.host != launch.host
            || reading.selection.launched() != previous.reading.as_ref()?.selection.launched()
            || !reading.selection.missing.is_empty()
            || reading.facts().used != ordinary.used
        {
            return None;
        }
        // An opted-in device can serve the ordinary layout without
        // qualifying for an independent copy. Check only the candidates.
        let qualified = reading
            .selection
            .launched()
            .iter()
            .filter(|gpu| !gpu.unqualified);
        let driver = qualified.clone().next()?.device.driver.as_deref()?;
        if qualified
            .clone()
            .any(|card| card.device.driver.as_deref() != Some(driver))
        {
            return None;
        }
        let (capacity, applied, check) = self.resolve_launch(&self.state_dir, self.tier, &launch);
        let original = check?;
        if ordinary.limit != Some(capacity.limit)
            || ordinary.profile.as_deref() != Some(&original.0.profile.digest())
            || ordinary.check_measurement(applied.as_ref()).is_err()
        {
            return None;
        }
        let free = single::unoccupied(self.inventory.clone()).await?;
        let mut cards = qualified
            .filter_map(|card| {
                let id = &card.device.uuid;
                let mib = available(reading, &free, id)?;
                Some((
                    mib,
                    card.details.as_ref().and_then(|info| info.index),
                    id.clone(),
                ))
            })
            .collect::<Vec<_>>();
        cards.sort_by(|a, b| b.cmp(a));
        let mut remaining: Vec<_> = cards.into_iter().map(|(_, _, id)| id).collect();
        let mut workers = Vec::new();
        // Prefer complete single-card copies, then grow disjoint groups
        // on the remaining cards until the per-device layer forecasts fit.
        let mut width = 1;
        while width <= remaining.len() && workers.len() < self.managed.max_active_runs {
            let mut found = None;
            for (start, ids) in remaining.windows(width).enumerate() {
                if let Some(worker) = self.copy_on(&launch, ids, window, cost)
                    && worker.fits(&free)
                {
                    found = Some((start, worker));
                    break;
                }
            }
            if let Some((start, worker)) = found {
                workers.push(worker);
                remaining.drain(start..start + width);
            } else {
                width += 1;
            }
        }
        (workers.len() >= 2).then_some(Copies {
            launch,
            original,
            workers,
        })
    }

    pub(in crate::engine) async fn launch_copies(
        &self,
        paths: &RuntimePaths,
        proposal: Copies,
    ) -> Result<(ExecutionConfig, LlamaEngine), SingleFailure> {
        let stale = || state_error("the independent GPU placement changed during startup");
        let original = proposal.launch.reading.as_deref().ok_or_else(stale)?;
        if paths.state != self.state_dir
            || paths.config != self.config_dir
            || self.saved_choice() != original.choice
        {
            return Err(SingleFailure::Unavailable);
        }
        crate::capacity::ReceiptGuard::before_launch(&paths.state).map_err(state_error)?;
        let lease = self.lease_store()?;
        let (env, weights) = self.verified_inputs().map_err(state_error)?;
        if weights.tier != self.tier
            || !lease
                .holds_directory(&weights.directory)
                .map_err(state_error)?
        {
            return Err(SingleFailure::Unavailable);
        }
        let directory = paths.state.join("managed-llama");
        let mut configs = Vec::new();
        let mut active = Vec::new();
        for worker in &proposal.workers {
            let path = directory.join(format!("generation-{}", quip_types::CommandId::new()));
            Directory::create(&path).map_err(state_error)?;
            let mut config = self.launch_config(
                (env.executable(), env.library_directory()),
                &weights,
                &worker.capacity,
                path.clone(),
                Some(worker.reading.clone()),
            );
            // A temporary placement never changes the ordinary measurement.
            config.health = None;
            configs.push(config);
            active.push(path);
        }
        #[cfg(test)]
        let launched = llama::tests::linux::launch_fixture_copies(
            configs,
            self.copy_runtime.clone().ok_or_else(stale)?,
        )
        .await;
        #[cfg(not(test))]
        let launched = LlamaEngine::start_copies(configs).await;
        let mut engine = match launched {
            Ok(engine) => engine,
            Err(
                error @ (LlamaError::ShutdownTimeout
                | LlamaError::PreviousEngineAlive
                | LlamaError::Io(_)),
            ) => return Err(SingleFailure::Cleanup(state_error(error))),
            Err(_) => return Err(SingleFailure::Unavailable),
        };
        let fresh = self.read_choice(original.choice.clone()).await;
        let free = single::unoccupied(self.inventory.clone()).await;
        let bind = || -> RuntimeResult<ExecutionConfig> {
            let reading = fresh.reading.as_deref().ok_or_else(stale)?;
            let free = free.as_deref().ok_or_else(stale)?;
            if self.saved_choice() != original.choice
                || fresh.host != proposal.launch.host
                || reading.selection.launched() != original.selection.launched()
                || !reading.selection.missing.is_empty()
                || engine.copies().count() != proposal.workers.len()
            {
                return Err(stale());
            }
            let mut checks = vec![proposal.original];
            let mut slots = Vec::new();
            for (router, worker) in engine.copies().zip(&proposal.workers) {
                if !worker.fits(free)
                    || !router.matches_primary(LinuxLayout::default(), &worker.digest)
                {
                    return Err(stale());
                }
                checks.push(worker.check.clone());
                let endpoint = router.endpoint_config().map_err(state_error)?;
                slots.push((
                    self.catalog.id,
                    self.execution(endpoint)?.provider,
                    router.gate(),
                ));
            }
            let _guard = publication::Pending {
                facts: fresh.host.fingerprint_facts(),
                measurements: checks,
                #[cfg(test)]
                review: None,
            }
            .check(&paths.state)
            .map_err(state_error)?;
            let mut config = self.execution(engine.endpoint_config().map_err(state_error)?)?;
            config.capacity = proposal.workers[0].capacity.clone();
            config.capacity.instances = slots.len() as u32;
            let idle = (self.managed.idle_timeout_seconds > 0)
                .then(|| Duration::from_secs(self.managed.idle_timeout_seconds.into()));
            config.managed_inference = Some(
                ManagedInference::serving(slots)
                    .with_residency(Residency::new(Arc::new(NoUnload), idle)),
            );
            Ok(config)
        };
        let config = match bind() {
            Ok(config) => config,
            Err(_) => {
                engine
                    .stop_owned()
                    .await
                    .map_err(|e| SingleFailure::Cleanup(state_error(e)))?;
                return Err(SingleFailure::Unavailable);
            }
        };
        let reader = self.gpu_choice.clone();
        let choice = original.choice.clone();
        let used: Vec<_> = proposal
            .workers
            .iter()
            .flat_map(|w| w.reading.facts().used)
            .collect();
        engine.guard_loads(Arc::new(move || reader.permits_placement(&used, &choice)));
        generations::prune_others(&directory, &active);
        Ok((config, engine))
    }
}
