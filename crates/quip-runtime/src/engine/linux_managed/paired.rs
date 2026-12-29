//! Cold preparation for a guarded study of two independent 128K workers.
//! The first measurement needs the actual presets before there are rates.
//! Only a separate replay of the measured allocation can produce a selection.
//! Run on a blocking thread in the isolated installation, before either load.
pub(in crate::engine) mod guarded;
pub(in crate::engine) mod survey;

use super::*;
use crate::{
    capacity::{
        CapacityProfile, ReceiptGuard, digest,
        elastic::{
            Candidate, CapacityPins, CapacityPlan, CopySpec, GpuMemory, Layout, Measurements,
            Memory, MemoryBudget, ROOT_WINDOW, Role, RootDemand, select_for_demand,
        },
        health::read_health,
        host::gpu::ComputeMode,
        plan::MIB,
    },
    engine::{
        linux_provision::LinuxEnvironment,
        llama::{Cards, WorkerSelection},
        state_error,
        weight_removal::Serving,
    },
    settings::SettingsStamp,
};

const MODEL: &str = "qwen4-abliterated";

/// Hold the model storage lease through both launches. The supervisor
/// must also own the shared engine lease until both workers are reaped.
pub(in crate::engine) struct Study {
    plan: ManagedLlamaPlan,
    store: SettingsStore,
    stamp: SettingsStamp,
    lease: Serving,
    environment: LinuxEnvironment,
    weights: VerifiedWeights,
    host: HostFacts,
    cards: Cards,
    pins: CapacityPins,
    output: u32,
    profile: CapacityProfile,
    layout: CapacityPlan,
    keys: [String; 2],
}

pub(in crate::engine) struct Checked<'a> {
    study: &'a Study,
    candidate: Candidate,
    cap: Option<u64>,
}

impl Checked<'_> {
    pub(in crate::engine) fn selection(&self) -> WorkerSelection<'_> {
        WorkerSelection {
            host: &self.study.profile,
            candidate: &self.candidate,
            pins: &self.study.pins,
            cap: self.cap,
            choice: &self.study.plan.settings.capacity.gpus,
            digests: &self.study.keys,
            output: self.study.output,
        }
    }
}

impl ManagedLlamaPlan {
    fn check_settings(&self, store: &SettingsStore, stamp: &SettingsStamp) -> RuntimeResult<()> {
        let snapshot = store.load().map_err(state_error)?;
        if snapshot.stamp != *stamp || snapshot.settings != self.settings {
            return Err(state_error("The reviewed settings changed."));
        }
        Ok(())
    }

    fn study_inventory(&self) -> RuntimeResult<(HostFacts, Arc<DetectedGpus>)> {
        let LaunchGpus { host, reading } = read_launch_gpus(
            &self.state_dir,
            &self.host,
            &*self.inventory,
            self.gpu_options(),
            &self.settings.capacity.gpus,
        );
        Ok((
            host,
            reading.ok_or_else(|| state_error("Missing GPU inventory."))?,
        ))
    }

    pub(in crate::engine) fn study(&self, stamp: &SettingsStamp) -> RuntimeResult<Study> {
        let store = SettingsStore::open(&self.config_dir).map_err(state_error)?;
        self.check_settings(&store, stamp)?;
        if self.build != linux_provision::Build::B13085
            || self.catalog.id != MODEL
            || self.managed.model != MODEL
            || self.tier != GgufTier::setup(self.catalog)
            || self.tier.id != "Q3_K_M"
            || self.managed.output_tokens.is_some()
            || self.managed.max_active_runs < 2
            || self.managed.allow_unqualified_gpu
            || self.settings.capacity.allow_partial_offload
            || self.settings.capacity.plan.is_some()
            || !matches!(&self.settings.execution, ExecutionSettings::ManagedLlamaCpp(m) if m == &self.managed)
        {
            return Err(state_error(
                "This study requires compatible managed Q3 settings.",
            ));
        }
        // A saved context is per chat. The ordinary single-router
        // selection still has one pin. These workers each serve one
        // chat, so each must meet that same exact window independently.
        let mut pins = self.settings.capacity_plan();
        if self.managed.context_tokens.is_some() {
            let CapacityPins::Plan(plan) = &mut pins else {
                return Err(state_error("Expected a Linux capacity plan."));
            };
            let [pin] = &plan.copies[..] else {
                return Err(state_error("Expected one configured Linux window."));
            };
            if pin.pool_tokens != Some(ROOT_WINDOW) {
                return Err(state_error("The pair requires 128K per chat."));
            }
            plan.copies.push(pin.clone());
        }
        ReceiptGuard::before_launch(&self.state_dir)?;
        let lease = self.lease_store()?;
        let (environment, weights) = self.verified_inputs().map_err(state_error)?;
        if weights.tier != self.tier || !lease.holds_directory(&weights.directory)? {
            return Err(state_error("The reviewed weights changed."));
        }
        let (host, inventory) = self.study_inventory()?;
        let facts = inventory.facts();
        // Only interchangeable 4090s qualify here. Pin the preferred
        // secondary card first, before deriving any presets, fits or
        // digests. A measured layout must keep that order on replay.
        let mut devices = inventory.selection.launched().iter().collect::<Vec<_>>();
        devices.sort_by_key(|card| std::cmp::Reverse(card.details.as_ref().and_then(|d| d.index)));
        let groups: Vec<_> = devices
            .into_iter()
            .map(|card| vec![card.device.uuid.clone()])
            .collect();
        let cards =
            Cards::new(&inventory, &self.settings.capacity.gpus, &groups).map_err(state_error)?;
        let linux = host
            .linux()
            .ok_or_else(|| state_error("Linux facts are required."))?;
        // Cards checks both UUIDs, qualified device details, driver agreement,
        // distinct indexes, exact budgets and eligibility against the raw rows.
        if host.os != "linux"
            || host.arch != "x86_64"
            || linux.cpu.as_deref().is_none_or(str::is_empty)
            || linux.memory_total_kib.unwrap_or_default() == 0
            || linux.gpus.len() != 2
            || inventory.selection.launched().iter().any(|gpu| {
                let device = &gpu.device;
                device.driver != linux.driver
                    || gpu.details.as_ref().and_then(|d| d.compute_mode)
                        != Some(ComputeMode::Default)
                    || !linux.gpus.iter().any(|k| {
                        k.model == device.name
                            && k.uuid
                                .as_deref()
                                .is_some_and(|id| id.eq_ignore_ascii_case(&device.uuid))
                    })
            })
        {
            return Err(state_error("GPU selection disagrees with the host."));
        }
        let output = self
            .launch_limits(&ContextCapacity::configured(ROOT_WINDOW))
            .1;
        let keys = cards
            .preset_keys(output)
            .ok_or_else(|| state_error("Missing worker presets."))?;
        let mut profile = self
            .capacity_target_on(weights.tier, &host, &inventory.receipt_facts())
            .ok_or_else(|| state_error("No managed profile."))?
            .profile;
        // Use the actual fixed, one-device presets in order, independent of
        // the split router's receipt and its tensor distribution.
        let shape = LinuxLayout::new(1, Layout::Fixed, KvCache::F16).map_err(state_error)?;
        profile.instances = 2;
        profile.backend_revision = digest(&[
            "independent-fixed-v1",
            self.catalog.linux_candidate.backend_source_revision,
            &linux_provision::binary_identity(),
            &linux_provision::runtime_identity(),
            &llama::capacity_preset_digest(
                MODEL,
                weights.tier.files,
                &llama::GpuLayout::one(),
                shape,
            ),
            &keys[0],
            &keys[1],
            &facts.budget_digest().unwrap_or_default(),
        ]);
        let copies = groups
            .into_iter()
            .map(|devices| CopySpec {
                memory: Memory::SsdPle,
                sequences: 1,
                staged_sequences: 1,
                layout: Layout::Fixed,
                kv_cache: KvCache::F16,
                devices: Some(devices),
                role: Role::Any,
                on_demand: false,
                pool_tokens: Some(ROOT_WINDOW),
            })
            .collect();
        self.check_settings(&store, stamp)?;
        Ok(Study {
            plan: self.clone(),
            store,
            stamp: stamp.clone(),
            lease,
            environment,
            weights,
            host,
            cards,
            pins,
            output,
            profile,
            keys,
            layout: CapacityPlan {
                copies,
                sub_agents: None,
            },
        })
    }
}

struct Cold {
    configs: [LlamaConfig; 2],
    available: [u64; 2],
    inventory: Arc<DetectedGpus>,
    cap: Option<u64>,
}

impl Study {
    pub(in crate::engine) fn profile(&self) -> &CapacityProfile {
        &self.profile
    }
    pub(in crate::engine) fn layout(&self) -> &CapacityPlan {
        &self.layout
    }
    pub(in crate::engine) fn keys(&self) -> &[String; 2] {
        &self.keys
    }

    /// Inputs for first measurement only. No receipt or synthetic rates.
    pub(in crate::engine) fn measure(&self) -> RuntimeResult<[LlamaConfig; 2]> {
        self.finish(self.cold()?.configs)
    }

    /// A new cold reading for a replay. The caller supplies the fit from
    /// simultaneous measurement and the actual outstanding root demand.
    pub(in crate::engine) fn replay(
        &self,
        fit: [GpuMemory; 2],
        data: &Measurements,
        demand: RootDemand,
    ) -> RuntimeResult<([LlamaConfig; 2], Checked<'_>)> {
        let (cold, checked) = self.evaluate(fit, data, demand)?;
        Ok((self.finish(cold.configs)?, checked))
    }

    fn evaluate(
        &self,
        fit: [GpuMemory; 2],
        data: &Measurements,
        demand: RootDemand,
    ) -> RuntimeResult<(Cold, Checked<'_>)> {
        if data.validated_window != ROOT_WINDOW {
            return Err(state_error("Expected simultaneous 128K measurements."));
        }
        let cold = self.cold()?;
        let groups = fit
            .into_iter()
            .zip(cold.available)
            .map(|(mut gpu, bytes)| {
                gpu.available = bytes;
                gpu.held = Some(0);
                vec![gpu]
            })
            .collect();
        let candidate = Candidate::from_inventory(
            &self.profile,
            self.layout.clone(),
            &MemoryBudget::Copies(groups),
            data,
            &cold.inventory,
        )
        .map_err(state_error)?;
        let choice = select_for_demand(
            &self.profile,
            std::slice::from_ref(&candidate),
            &self.pins,
            cold.cap,
            demand,
            &cold.inventory.choice,
        );
        if choice.runnable != 2 {
            return Err(state_error(
                "Two measured 128K workers cannot serve this demand.",
            ));
        }
        let checked = Checked {
            study: self,
            candidate,
            cap: cold.cap,
        };
        Ok((cold, checked))
    }

    fn finish(&self, configs: [LlamaConfig; 2]) -> RuntimeResult<[LlamaConfig; 2]> {
        self.plan.check_settings(&self.store, &self.stamp)?;
        for config in &configs {
            Directory::create(&config.working_directory).map_err(state_error)?;
        }
        Ok(configs)
    }

    // Recheck identity, installation and health without treating an
    // active sibling as an idle card or requiring its memory to be free.
    fn reviewed(&self) -> RuntimeResult<(Arc<DetectedGpus>, Option<u64>)> {
        let plan = &self.plan;
        plan.check_settings(&self.store, &self.stamp)?;
        ReceiptGuard::before_launch(&plan.state_dir)?;
        let (host, fresh) = plan.study_inventory()?;
        if host != self.host {
            return Err(state_error("The reviewed host changed."));
        }
        for index in 0..2 {
            self.cards.member(&fresh, index).map_err(state_error)?;
        }
        let stored = read_health(&plan.state_dir, "llama.cpp", MODEL)?;
        let cap = stored
            .as_ref()
            .and_then(|r| r.cap(crate::now_ms()))
            .map(|v| v.tokens)
            .into_iter()
            .chain(plan.health.as_ref().and_then(|h| h.cap()))
            .min();
        if cap.is_some_and(|v| v < ROOT_WINDOW) {
            return Err(state_error("The health ceiling excludes this pair."));
        }
        let (environment, weights) = plan.verified_inputs().map_err(state_error)?;
        if environment != self.environment
            || weights != self.weights
            || !self.lease.holds_directory(&weights.directory)?
        {
            return Err(state_error("The installation changed during the study."));
        }
        plan.check_settings(&self.store, &self.stamp)?;
        Ok((fresh, cap))
    }

    fn member(
        &self,
        fresh: &DetectedGpus,
        index: usize,
        free: &[crate::capacity::host::gpu::GpuFreeMemory],
    ) -> RuntimeResult<(LlamaConfig, u64)> {
        let reading = self.cards.member(fresh, index).map_err(state_error)?;
        let device = &reading.selection.launched()[0].device;
        let mut rows = free
            .iter()
            .filter(|r| r.uuid.eq_ignore_ascii_case(&device.uuid));
        let free_mib = rows
            .next()
            .and_then(|r| r.free_mib)
            .filter(|&mib| {
                rows.next().is_none() && device.memory_total_mib.is_some_and(|total| mib <= total)
            })
            .ok_or_else(|| state_error("Missing or ambiguous GPU memory reading."))?;
        let work = self
            .plan
            .state_dir
            .join("managed-llama")
            .join(format!("generation-{}", quip_types::CommandId::new()));
        let config = self.plan.launch_config(
            (
                self.environment.executable(),
                self.environment.library_directory(),
            ),
            &self.weights,
            &ContextCapacity::configured(ROOT_WINDOW),
            work,
            Some(reading),
        );
        let need = config
            .independent_minimum_mib(&self.keys[index])
            .map_err(state_error)?;
        if config.output_tokens != self.output || need > free_mib {
            return Err(state_error("The worker does not fit this GPU."));
        }
        Ok((config, free_mib * MIB))
    }

    fn cold(&self) -> RuntimeResult<Cold> {
        let (fresh, cap) = self.reviewed()?;
        let free = self.plan.inventory.free_memory()?;
        if free.len() != 2 || !self.plan.inventory.compute_apps()?.is_empty() {
            return Err(state_error("The study needs both reviewed GPUs idle."));
        }
        let member = |index| self.member(&fresh, index, &free);
        let (first, a) = member(0)?;
        let (second, b) = member(1)?;
        Ok(Cold {
            configs: [first, second],
            available: [a, b],
            inventory: fresh,
            cap,
        })
    }
}
