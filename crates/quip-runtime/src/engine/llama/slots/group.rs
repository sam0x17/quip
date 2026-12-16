//! Exercise a checked group of independent routers before enabling automatic startup.
use super::{FixedPool, FixedSlots};
use crate::{
    capacity::{
        CapacityProfile,
        elastic::{Candidate, CapacityPins},
        host::GpuChoice,
    },
    engine::{
        pool::{
            Request,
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
    async fn checked(&self) -> Result<Worker, String> {
        let gate = &self.pool.0;
        gate.check_dispatch().await?;
        let checked = FixedSlots::bind(gate.clone())
            .await
            .map_err(|e| e.to_string())?;
        let devices = gate.loader.bound_devices().await?;
        if checked.active().await.map_err(|e| e.to_string())? != 0 {
            return Err("A checked worker is already busy.".into());
        }
        Ok(Worker {
            devices,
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
        let mut profile = ProviderProfile::qwen_llama_cpp(&router.model_id);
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

pub(in crate::engine) struct Group {
    slots: Workers,
    endpoints: Mutex<Vec<Endpoint>>,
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
        let mut listeners = std::collections::BTreeSet::new();
        let model = endpoints[0].provider.profile();
        for (endpoint, spec) in endpoints.iter().zip(&candidate.plan().copies) {
            let profile = endpoint.provider.profile();
            if profile.model != model.model
                || profile.max_output_tokens != model.max_output_tokens
                || spec.kv_cache != crate::capacity::elastic::KvCache::F16
                || !listeners.insert(endpoint.pool.0.loader.router.control.address)
            {
                return Err("Worker identity or cache does not match this group.".into());
            }
        }
        for endpoint in &endpoints {
            leases.push(endpoint.pool.0.acquire()?);
            workers.push(endpoint.checked().await?);
        }
        let slots = Workers::bind(host, candidate, pins, cap, choice, workers)
            .map_err(|_| "The loaded workers do not match the verified layout.")?;
        Ok(Self {
            slots,
            endpoints: Mutex::new(endpoints),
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
        let current = || {
            let endpoints = self.endpoints.lock().expect("worker group");
            endpoints.get(index).is_some_and(|old| {
                Arc::ptr_eq(&old.pool.0, &retired.0)
                    && retired.0.slots.closed()
                    && retired.0.activity.leases() == 0
                    && fresh.provider.profile().model == old.provider.profile().model
                    && fresh.provider.profile().max_output_tokens
                        == old.provider.profile().max_output_tokens
                    && endpoints.iter().all(|other| {
                        other.pool.0.loader.router.control.address
                            != fresh.pool.0.loader.router.control.address
                    })
            })
        };
        if !current() || !approved() {
            return Err("The prior router has not been retired.".into());
        }
        let _lease = fresh.pool.0.acquire()?;
        let worker = fresh.checked().await?;
        if !approved() || !current() {
            return Err("The worker change is stale.".into());
        }
        let mut endpoints = self.endpoints.lock().expect("worker group");
        if !Arc::ptr_eq(&endpoints[index].pool.0, &retired.0)
            || endpoints.iter().any(|other| {
                other.pool.0.loader.router.control.address
                    == fresh.pool.0.loader.router.control.address
            })
        {
            return Err("The group changed during the load.".into());
        }
        self.slots
            .replace_idle(index, worker)
            .map_err(|_| "The replacement worker does not match the retired one.")?;
        endpoints[index] = fresh;
        Ok(())
    }

    pub(in crate::engine) fn queued(&self) -> usize {
        self.slots.queued()
    }

    pub(in crate::engine) async fn route(
        &self,
        request: Request,
        window: u64,
    ) -> Result<(usize, OpenAiProvider, Arc<dyn InferenceGate>), String> {
        let (index, grant) = self
            .slots
            .acquire_window(request, window)
            .await
            .map_err(|err| format!("Worker admission failed ({err:?})."))?;
        let endpoints = self.endpoints.lock().expect("worker group");
        let endpoint = &endpoints[index];
        let (provider, gate) = endpoint.pool.assigned_route(
            endpoint.provider.clone(),
            endpoint.residency.clone(),
            request.session,
            endpoint.pool.0.loader.router.model_id.clone(),
            Some(grant),
        );
        Ok((index, provider, gate))
    }
}
