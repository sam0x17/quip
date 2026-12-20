//! Propose a single device without changing the saved choice. Both
//! measurements are read-only. The ordinary launch owns the catalog.
use super::*;
use crate::capacity::{
    elastic::ROOT_WINDOW,
    host::{LLAMA_GPU, SelectedGpu, gpu::GpuFreeMemory},
    plan::{
        MIB,
        vram::{VramModel, free_for_limit, required_free_bytes},
    },
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::engine) struct SingleCard {
    pub(in crate::engine) card: String,
    pub(in crate::engine) blocked: bool,
    peers: SplitPressure,
    previous: Vec<String>,
    needed: u64,
    choice: GpuChoice,
    devices: Vec<SelectedGpu>,
    checks: Vec<(CapacityTarget, validations::Earlier)>,
    digest: String,
}

/// The currently serving card can be full of our own weights. Only
/// inspect the other devices when checking for recovered capacity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::engine) struct SplitPressure(Vec<(String, u64)>);

/// A new job can take a peer after the single worker has started.
/// Keep the forecast even if every device was free at publication.
pub(in crate::engine) struct PeerCheck {
    inventory: Arc<dyn GpuInventory>,
    peers: SplitPressure,
}

impl PeerCheck {
    pub(in crate::engine) async fn pressure(&self) -> Option<SplitPressure> {
        let free = unoccupied(self.inventory.clone()).await?;
        self.peers.blocked(&free).then(|| self.peers.clone())
    }
}

impl SingleCard {
    pub(in crate::engine) fn pressure(&self) -> Option<SplitPressure> {
        self.blocked.then(|| self.peers.clone())
    }
}

impl SplitPressure {
    // Only a positive observation can hold up another chat. Missing
    // or ambiguous data leaves the normal loader in charge of admission.
    fn blocked(&self, free: &[GpuFreeMemory]) -> bool {
        self.0.iter().any(|(id, need)| {
            let mut rows = free.iter().filter(|r| r.uuid.eq_ignore_ascii_case(id));
            rows.next()
                .and_then(|r| r.free_mib)
                .is_some_and(|mib| mib < *need)
                && rows.next().is_none()
        })
    }
}

fn evaluate(reading: &DetectedGpus, free: &[GpuFreeMemory], needed: u64) -> Vec<String> {
    let mut candidates = Vec::new();
    for gpu in reading.selection.launched() {
        let id = &gpu.device.uuid;
        let Some(total) = gpu.device.memory_total_mib else {
            continue;
        };
        let mut matching = free.iter().filter(|row| row.uuid.eq_ignore_ascii_case(id));
        let Some(mib) = matching.next().and_then(|row| row.free_mib) else {
            continue;
        };
        if gpu.unqualified
            || !reading.choice.includes(id)
            || matching.next().is_some()
            || mib > total
            || free_for_limit(
                mib.saturating_mul(MIB),
                reading.choice.limit_mib(id, Some(total)),
            ) < needed
        {
            continue;
        }
        let index = gpu.details.as_ref().and_then(|info| info.index);
        candidates.push((total, index, id.clone()));
    }
    // Driver indices affect preference only. They are not persistent
    // identifiers and must never reorder the split used by receipts.
    candidates.sort_by(|a, b| b.cmp(a));
    candidates.into_iter().map(|(_, _, id)| id).collect()
}

/// Never relaunch on top of an engine whose shutdown was not confirmed.
pub(in crate::engine) enum SingleFailure {
    Unavailable,
    Pressure,
    Cleanup(crate::RuntimeError),
}

impl From<crate::RuntimeError> for SingleFailure {
    fn from(_: crate::RuntimeError) -> Self {
        Self::Unavailable
    }
}

async fn unoccupied(inventory: Arc<dyn GpuInventory>) -> Option<Vec<GpuFreeMemory>> {
    tokio::task::spawn_blocking(move || {
        if inventory.available_ram_kib()? < llama::MINIMUM_POOL_RAM_KIB {
            return None;
        }
        let mut free = inventory.free_memory().ok()?;
        // A one-card load requires exclusive compute access even if
        // another process holds only a small fraction of its VRAM.
        let apps = inventory.compute_apps().ok()?;
        for row in &mut free {
            if apps
                .iter()
                .any(|app| app.gpu_uuid.eq_ignore_ascii_case(&row.uuid))
            {
                // A busy device has no usable space for a new load.
                row.free_mib = Some(0);
            }
        }
        Some(free)
    })
    .await
    .ok()?
}

impl ManagedLlamaPlan {
    pub(in crate::engine) fn peer_check(&self, card: SingleCard) -> PeerCheck {
        PeerCheck {
            inventory: self.inventory.clone(),
            peers: card.peers,
        }
    }

    pub(in crate::engine) async fn split_blocked(&self, pressure: &SplitPressure) -> bool {
        unoccupied(self.inventory.clone())
            .await
            .is_some_and(|free| pressure.blocked(&free))
    }

    pub(in crate::engine) async fn single_card(
        &self,
        ordinary: &LaunchedGpus,
    ) -> Option<SingleCard> {
        if self.settings.capacity.allow_partial_offload
            || self.saved_choice() != ordinary.choice
            || ordinary.used.len() < 2
            || ordinary.limit? < ROOT_WINDOW
        {
            return None;
        }
        let launch = self.read_choice(ordinary.choice.clone()).await;
        let reading = launch.reading.as_deref()?;
        let devices = reading.selection.launched();
        let previous = ordinary.snapshot.as_ref()?.reading.as_ref()?;
        if devices != previous.selection.launched()
            || devices.iter().any(|gpu| gpu.unqualified)
            || reading.facts().used != ordinary.used
            || !reading.selection.missing.is_empty()
        {
            return None;
        }
        let (capacity, applied, measured) =
            self.resolve_launch(&self.state_dir, self.tier, &launch);
        let measurement = measured?;
        if ordinary.limit != Some(capacity.limit)
            || ordinary.profile.as_deref() != Some(&measurement.0.profile.digest())
            || ordinary.check_measurement(applied.as_ref()).is_err()
        {
            return None;
        }
        let placement = WeightPlacement::full_offload(
            self.tier.files.weights_bytes,
            self.tier.files.projector_bytes,
        );
        let estimate = VramModel {
            weights_bytes: placement.gpu_bytes,
            projector_bytes: placement.projector_bytes,
            overhead: OverheadEstimate::find(
                self.catalog.linux_candidate.gguf_architecture,
                self.catalog.linux_candidate.backend_source_revision,
            )?,
        };
        let needed = required_free_bytes(&estimate, ROOT_WINDOW);
        let free = unoccupied(self.inventory.clone()).await?;
        let split = llama::GpuLayout::for_tier(
            self.catalog,
            self.tier.files,
            &launch.facts().known()?.split_devices()?,
        )
        .ok()?
        .split_forecast(&estimate, capacity.limit)?;
        if split.len() != devices.len() {
            return None;
        }
        for card in evaluate(reading, &free, needed) {
            let mut member = reading.clone();
            member.choice = reading.choice.restricted_to(std::slice::from_ref(&card));
            member.selection = LLAMA_GPU.select_all(
                &member.devices,
                member.details.as_deref(),
                self.gpu_options(),
                &member.choice,
            );
            if !matches!(member.selection.launched(), [only] if only.device.uuid==card && !only.unqualified)
            {
                continue;
            }
            let gpu = LaunchGpus {
                host: launch.host.clone(),
                reading: Some(Arc::new(member)),
            };
            let (mut capacity, _, Some(check)) =
                self.resolve_launch(&self.state_dir, self.tier, &gpu)
            else {
                continue;
            };
            if capacity.limit < ROOT_WINDOW || capacity.instances != 1 {
                continue;
            }
            capacity.limit = ROOT_WINDOW;
            let layout = llama::GpuLayout::for_tier(
                self.catalog,
                self.tier.files,
                &gpu.facts().known()?.split_devices()?,
            )
            .ok()?;
            let driver = devices
                .iter()
                .find(|g| g.device.uuid == card)?
                .device
                .driver
                .as_deref()?;
            let digest = llama::reviewed_primary_digest(
                self.catalog.id,
                self.tier.files,
                &layout,
                LinuxLayout::default(),
                self.launch_limits(&capacity),
                std::slice::from_ref(&card),
                driver,
            )?;
            let others = SplitPressure(
                devices
                    .iter()
                    .zip(&split)
                    .filter(|(gpu, _)| gpu.device.uuid != card)
                    .map(|(gpu, need)| (gpu.device.uuid.clone(), *need))
                    .collect(),
            );
            return Some(SingleCard {
                blocked: others.blocked(&free),
                peers: others,
                card,
                previous: ordinary.used.clone(),
                needed,
                choice: ordinary.choice.clone(),
                devices: devices.to_vec(),
                checks: vec![measurement, check],
                digest,
            });
        }
        None
    }

    pub(in crate::engine) async fn launch_single(
        &self,
        paths: &RuntimePaths,
        single: &mut SingleCard,
    ) -> Result<(ExecutionConfig, LlamaEngine), SingleFailure> {
        let stale = || crate::engine::state_error("the single GPU proposal changed before startup");
        if self.saved_choice() != single.choice
            || paths.state != self.state_dir
            || paths.config != self.config_dir
        {
            return Err(SingleFailure::Unavailable);
        }
        crate::capacity::ReceiptGuard::before_launch(&paths.state)
            .map_err(crate::engine::state_error)?;
        let lease = self.lease_store()?;
        let (environment, weights) = self.verified_inputs().map_err(crate::engine::state_error)?;
        if weights.tier != self.tier {
            return Err(SingleFailure::Unavailable);
        }
        let choice = single
            .choice
            .restricted_to(std::slice::from_ref(&single.card));
        let gpus = self.read_choice(choice).await;
        let reading = gpus.reading.as_deref().ok_or_else(stale)?;
        let mut actual = LaunchedGpus::selected(reading);
        let (mut capacity, _, check) = self.resolve_launch(&paths.state, self.tier, &gpus);
        if actual.used != [single.card.as_str()]
            || check.as_ref() != single.checks.last()
            || capacity.limit < ROOT_WINDOW
        {
            return Err(SingleFailure::Unavailable);
        }
        let lease_dir = paths.state.join("managed-llama");
        let work = lease_dir.join(format!("generation-{}", quip_types::CommandId::new()));
        Directory::create(&work).map_err(crate::engine::state_error)?;
        capacity.limit = ROOT_WINDOW;
        let mut router = self.launch_config(
            (environment.executable(), environment.library_directory()),
            &weights,
            &capacity,
            work.clone(),
            gpus.reading.clone(),
        );
        // A failure of this temporary layout is not a measurement of the
        // ordinary model on the full set of GPUs.
        router.health = None;
        let stores = Stores::from([(router.model_id.clone(), lease)]);
        let worker = LinuxLayout::default();
        #[cfg(test)]
        let result = match self.launch.clone() {
            Some(launch) => launch(router, Vec::new(), stores, worker).await,
            None => LlamaEngine::start_inventory(router, Vec::new(), stores, worker).await,
        };
        #[cfg(not(test))]
        let result = LlamaEngine::start_inventory(router, Vec::new(), stores, worker).await;
        let mut engine = match result {
            Ok(engine) => engine,
            Err(
                error @ (LlamaError::ShutdownTimeout
                | LlamaError::PreviousEngineAlive
                | LlamaError::Io(_)),
            ) => {
                return Err(SingleFailure::Cleanup(crate::engine::state_error(error)));
            }
            Err(_) => return Err(SingleFailure::Unavailable),
        };
        let fresh = self.read_choice(single.choice.clone()).await;
        let available = match &fresh.reading {
            Some(reading) => unoccupied(self.inventory.clone()).await.map(|free| {
                single.blocked = single.peers.blocked(&free);
                evaluate(reading, &free, single.needed)
            }),
            None => None,
        };
        let lost_card = available
            .as_ref()
            .is_some_and(|cards| !cards.contains(&single.card));
        let verification = publication::Pending {
            facts: fresh.host.fingerprint_facts(),
            measurements: single.checks.clone(),
            #[cfg(test)]
            review: None,
        };
        let bind = || -> RuntimeResult<ExecutionConfig> {
            let current = fresh.reading.as_deref().ok_or_else(stale)?;
            if !available.is_some_and(|cards| cards.contains(&single.card))
                || !engine.matches_primary(worker, &single.digest)
                || current.selection.launched() != single.devices
                || current.facts().used != single.previous
                || self.saved_choice() != single.choice
                || fresh.host != gpus.host
                || engine.fixed_pools().next().is_some()
            {
                return Err(stale());
            }
            let _guard = verification
                .check(&paths.state)
                .map_err(crate::engine::state_error)?;
            let mut config = self.execution(
                engine
                    .endpoint_config()
                    .map_err(crate::engine::state_error)?,
            )?;
            config.capacity = capacity;
            let idle = (self.managed.idle_timeout_seconds > 0)
                .then(|| std::time::Duration::from_secs(self.managed.idle_timeout_seconds.into()));
            config.managed_inference = Some(ManagedInference::single(
                config.provider.clone(),
                engine.gate(),
                idle,
            ));
            Ok(config)
        };
        let config = match bind() {
            Ok(config) => config,
            Err(_) => {
                engine
                    .stop_owned()
                    .await
                    .map_err(|error| SingleFailure::Cleanup(crate::engine::state_error(error)))?;
                return Err(if lost_card {
                    SingleFailure::Pressure
                } else {
                    SingleFailure::Unavailable
                });
            }
        };
        generations::prune_previous(&lease_dir, &work, 0, "llama.cpp");
        let reader = self.gpu_choice.clone();
        let original = single.choice.clone();
        let card = single.card.clone();
        engine.guard_loads(Arc::new(move || {
            let current = reader.read();
            current.percent(&card) >= original.percent(&card)
                && !reader.reserve_tightened(std::slice::from_ref(&card), &original, &current)
        }));
        actual.limit = Some(ROOT_WINDOW);
        actual.profile = single
            .checks
            .last()
            .map(|(target, _)| target.profile.digest());
        actual.snapshot = Some(Arc::new(gpus));
        engine.launched_on = Some(actual);
        Ok((config, engine))
    }
}
