//! Exercise a checked group of independent routers before enabling automatic startup.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(in crate::engine) mod cards;
mod dispatch;
pub(in crate::engine) use dispatch::{DispatchError, Handoff, Registration};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(in crate::engine) mod lease;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(in crate::engine) mod managed;
pub(in crate::engine) mod priority;

use super::{FixedPool, FixedSlots};
use crate::{
    capacity::{
        CapacityProfile,
        elastic::{Candidate, CapacityPins},
        host::GpuChoice,
    },
    engine::{
        pool::{
            Layout, Plan, Request,
            workers::{Worker, Workers},
        },
        residency::Residency,
    },
};
use quip_agent::executor::InferenceGate;
use quip_models::{OpenAiProvider, ProviderProfile, StreamLimits};
use std::sync::{Arc, Mutex};

pub(in crate::engine) struct Endpoint {
    pool: FixedPool,
    provider: OpenAiProvider,
    residency: Arc<Residency>,
}

impl Endpoint {
    async fn check_placement(&self, expected: &[String]) -> Result<(), String> {
        if self.pool.0.loader.bound_devices().await? != expected {
            return Err("Worker is assigned to different GPUs.".into());
        }
        Ok(())
    }

    async fn checked(&self, expected: &[String]) -> Result<Worker, String> {
        let gate = &self.pool.0;
        gate.check_dispatch().await?;
        let checked = FixedSlots::bind(gate.clone())
            .await
            .map_err(|e| e.to_string())?;
        self.check_placement(expected).await?;
        if checked.active().await.map_err(|e| e.to_string())? != 0 {
            return Err("A checked worker is already busy.".into());
        }
        Ok(Worker {
            devices: expected.to_vec(),
            ledger: checked.binding.ledger.clone(),
        })
    }

    /// The provider, including the tokenizer, must point to the listener
    /// owned by the gate. Never pair a caller-supplied URL with a slot.
    pub(in crate::engine) fn new(
        pool: FixedPool,
        residency: Arc<Residency>,
        output: u32,
    ) -> Result<Self, String> {
        let router = &pool.0.loader.router;
        if output == 0
            || output >= pool.0.loader.context_tokens
            || !router.control.address.ip().is_loopback()
        {
            return Err("Invalid worker output allowance or address.".into());
        }
        let mut profile = ProviderProfile::managed_llama_cpp(&router.model_id);
        profile.max_output_tokens = output;
        let provider = OpenAiProvider::new(
            router.control.endpoint().map_err(|e| e.to_string())?,
            profile,
            StreamLimits::default(),
        )
        .map_err(|e| e.to_string())?;
        Ok(Self {
            pool,
            provider,
            residency,
        })
    }
}

type Assignment = (usize, OpenAiProvider, Arc<dyn InferenceGate>);

pub(in crate::engine) struct Group {
    pub(in crate::engine) model: String,
    slots: Workers,
    stop: quip_tools::native::Cancellation,
    devices: Vec<Vec<String>>,
    endpoints: Mutex<Vec<Option<Endpoint>>>,
}

impl Group {
    pub(in crate::engine) async fn bind(
        endpoints: Vec<Endpoint>,
        host: &CapacityProfile,
        candidate: &Candidate,
        pins: &CapacityPins,
        cap: Option<u64>,
        choice: &GpuChoice,
    ) -> Result<Self, String> {
        let mut workers = Vec::new();
        let mut leases = Vec::new();
        if endpoints.is_empty() || endpoints.len() != candidate.plan().copies.len() {
            return Err("Incorrect number of workers.".into());
        }
        if !Workers::eligible(host, candidate, pins, cap, choice)
            || candidate.evaluation().domains().count() != endpoints.len()
        {
            return Err("The verified worker layout is no longer eligible.".into());
        }
        let mut listeners = std::collections::BTreeSet::new();
        let model = endpoints[0].provider.profile();
        for ((endpoint, spec), domain) in endpoints
            .iter()
            .zip(&candidate.plan().copies)
            .zip(candidate.evaluation().domains())
        {
            let profile = endpoint.provider.profile();
            let loader = &endpoint.pool.0.loader;
            let count = loader.fixed_count();
            let tokens = u64::from(loader.context_tokens) * u64::from(spec.sequences);
            if profile.model != host.model
                || profile.model != loader.router.model_id
                || count != Some(spec.sequences)
                || spec.staged_sequences != spec.sequences
                || !matches!(domain, Plan::Llama { devices, sequences, layout: Layout::Fixed, host_cache: false }
                    if *sequences == usize::from(spec.sequences)
                        && devices.iter().min().copied() == Some(tokens))
                || profile.max_output_tokens != model.max_output_tokens
                || spec.kv_cache != crate::capacity::elastic::KvCache::F16
                || !listeners.insert(endpoint.pool.0.loader.router.control.address)
            {
                return Err("Worker identity or cache does not match this group.".into());
            }
        }
        let devices = candidate.gpu_groups();
        if endpoints.len() != devices.len() {
            return Err("Worker device count changed.".into());
        }
        // Check all assignments before the first load. Re-read each
        // placement after loading, before the group can accept a grant.
        for (endpoint, expected) in endpoints.iter().zip(devices) {
            leases.push(endpoint.pool.0.acquire()?);
            endpoint.check_placement(expected).await?;
        }
        for (endpoint, expected) in endpoints.iter().zip(devices) {
            workers.push(endpoint.checked(expected).await?);
        }
        let slots = Workers::bind(host, candidate, pins, cap, choice, workers)
            .map_err(|_| "The loaded workers do not match the verified layout.")?;
        Ok(Self {
            model: host.model.clone(),
            slots,
            stop: Default::default(),
            endpoints: Mutex::new(endpoints.into_iter().map(Some).collect()),
            devices: devices.to_vec(),
        })
    }

    // Called at the replacement router's first idle boundary. A fresh
    // load and placement check happens off the queue lock. An answer on
    // another router neither holds that lock nor loses its reservation.
    pub(in crate::engine) async fn rejoin(
        &self,
        index: usize,
        retired: &FixedPool,
        fresh: Endpoint,
        approved: impl Fn() -> bool,
    ) -> Result<(), String> {
        self.attach(index, Some(retired), fresh, approved).await
    }

    async fn attach(
        &self,
        index: usize,
        retired: Option<&FixedPool>,
        fresh: Endpoint,
        approved: impl Fn() -> bool,
    ) -> Result<(), String> {
        let matches = |endpoints: &[Option<Endpoint>]| {
            let Some(old) = endpoints.get(index) else {
                return false;
            };
            let ready = match (old, retired) {
                (None, None) => true,
                (Some(old), Some(retired)) => {
                    Arc::ptr_eq(&old.pool.0, &retired.0)
                        && retired.0.slots.exited.is_cancelled()
                        && retired.0.slots.closed()
                        && retired.0.activity.leases() == 0
                        && fresh.pool.0.loader.context_tokens == old.pool.0.loader.context_tokens
                        && fresh.pool.0.loader.fixed_count() == old.pool.0.loader.fixed_count()
                        && fresh.provider.profile().model == old.provider.profile().model
                        && fresh.provider.profile().max_output_tokens
                            == old.provider.profile().max_output_tokens
                }
                _ => false,
            };
            ready
                && endpoints.iter().flatten().all(|other| {
                    other.pool.0.loader.router.control.address
                        != fresh.pool.0.loader.router.control.address
                })
        };
        let current = || matches(&self.endpoints.lock().expect("worker group"));
        if !current() || !approved() {
            return Err("The prior router has not been retired.".into());
        }
        let _lease = fresh.pool.0.acquire()?;
        let expected = &self.devices[index];
        fresh.check_placement(expected).await?;
        if !current() || !approved() {
            return Err("The worker change is stale.".into());
        }
        let worker = fresh.checked(expected).await?;
        if !approved() || !current() {
            return Err("The worker change is stale.".into());
        }
        let mut endpoints = self.endpoints.lock().expect("worker group");
        if !matches(&endpoints) {
            return Err("The group changed during the load.".into());
        }
        self.slots
            .replace_idle(index, worker)
            .map_err(|_| "The replacement worker does not match the retired one.")?;
        endpoints[index] = Some(fresh);
        Ok(())
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(in crate::engine::llama) fn current_gates(&self) -> Vec<Arc<super::LlamaGate>> {
        self.endpoints
            .lock()
            .unwrap()
            .iter()
            .map(|endpoint| endpoint.as_ref().unwrap().pool.0.clone())
            .collect()
    }

    pub(in crate::engine) fn queued(&self) -> usize {
        self.slots.queued()
    }

    pub(in crate::engine) async fn route(
        &self,
        request: Request,
        window: u64,
    ) -> Result<Assignment, String> {
        let (index, grant) = self
            .slots
            .acquire_window(request, window)
            .await
            .map_err(|err| format!("Worker admission failed ({err:?})."))?;
        self.assignment(index, grant, request.session)
    }

    fn assignment(
        &self,
        index: usize,
        grant: crate::engine::pool::Reservation,
        session: quip_types::SessionId,
    ) -> Result<Assignment, String> {
        let endpoints = self.endpoints.lock().expect("worker group");
        let endpoint = endpoints[index]
            .as_ref()
            .ok_or("Worker has no checked listener.")?;
        let (provider, gate) = endpoint.pool.assigned_route(
            endpoint.provider.clone(),
            endpoint.residency.clone(),
            session,
            endpoint.pool.0.loader.router.model_id.clone(),
            Some(grant),
        );
        Ok((index, provider, gate))
    }
}
