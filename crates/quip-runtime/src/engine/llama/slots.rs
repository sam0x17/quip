//! Verify a staged fixed pool against the owned, already-loaded worker.
//! No discovery, load, worker replacement or fallback on this path.

use super::{CONTROL_TIMEOUT, LlamaEngine, LlamaError, LlamaGate, ModelState, placement::Worker};
use crate::engine::pool::{Layout, Ledger, Plan, Refusal, Request, Reservation};
use quip_agent::executor::{InferenceGate, name_route_wait};
use quip_types::TurnWait;
use serde::Deserialize;
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::time::{sleep, timeout};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Identity {
    pub worker: Worker,
    pub count: usize,
    pub window: u64,
    pub devices: usize,
}

pub(super) struct Binding {
    identity: Identity,
    ledger: Ledger,
}

/// All checks for this model in this router generation share one ledger.
/// Retirement invalidates the binding even if the next worker is identical.
pub struct FixedSlots {
    gate: Arc<LlamaGate>,
    binding: Arc<Binding>,
}

impl LlamaEngine {
    /// After a checked load, validate the staged slots before any admission.
    /// The ordinary one-sequence profile cannot create a fixed pool.
    pub async fn checked_fixed_slots(&self, model: &str) -> Result<FixedSlots, LlamaError> {
        let gate = self.gates.get(model).ok_or(LlamaError::InvalidStatus)?;
        FixedSlots::bind(gate.clone()).await
    }
}

impl FixedSlots {
    pub(super) async fn bind(gate: Arc<LlamaGate>) -> Result<Self, LlamaError> {
        let (identity, active) = observe(&gate).await?;
        let binding = gate
            .slots
            .get_or_try_init(|| async {
                if active != 0 {
                    return Err(LlamaError::Busy);
                }
                // The approved window is already net of the safety margin.
                // Each GPU holds its share of the same pool.
                let pool = identity.window * identity.count as u64;
                let ledger = Ledger::new(Plan::Llama {
                    devices: vec![pool; identity.devices],
                    sequences: identity.count,
                    layout: Layout::Fixed,
                    host_cache: false,
                })
                .map_err(|_| LlamaError::InvalidStatus)?;
                Ok::<_, LlamaError>(Arc::new(Binding { identity, ledger }))
            })
            .await?
            .clone();
        if identity != binding.identity {
            return Err(LlamaError::InvalidStatus);
        }
        Ok(Self { gate, binding })
    }

    /// Keep the engine and residency leases from admission through settlement.
    /// Check the selected slot again after any wait behind another request.
    pub async fn reserve(&self, request: Request) -> Result<Reservation, LlamaError> {
        let report = |ahead| name_route_wait(TurnWait::Queued { ahead });
        let grant = self
            .binding
            .ledger
            .acquire_reporting(request, Some(&report))
            .await
            .map_err(|error| match error {
                Refusal::Draining => LlamaError::Busy,
                Refusal::ContextOverflow => {
                    LlamaError::Invalid("request exceeds the fixed slot window")
                }
                Refusal::InvalidPlan | Refusal::UnknownCopy => LlamaError::InvalidStatus,
            })?;
        if self.active().await? & (1 << grant.slot()) != 0 {
            return Err(LlamaError::Busy);
        }
        Ok(grant)
    }

    /// The caller retains the residency and engine leases across a drain.
    /// Poll all interrupted slots together. The tickets are captured before
    /// either observation, so a late reply cannot release a new occupant.
    /// Busy siblings do not block confirmation of an idle slot.
    /// Returns true when no interrupted slots remain.
    pub async fn poll_drains(&self) -> Result<bool, LlamaError> {
        let drains = self.binding.ledger.drains();
        if drains.is_empty() {
            return Ok(true);
        }
        // /slots is a priority read. Do not recycle a slot on a single
        // idle sample that might have overtaken a queued completion.
        let first = self.active().await?;
        if drains.iter().all(|drain| first & (1 << drain.slot) != 0) {
            return Ok(false);
        }
        sleep(Duration::from_millis(250)).await;
        let active = first | self.active().await?;
        for drain in drains {
            if active & (1 << drain.slot) == 0 {
                self.binding.ledger.confirm_idle(drain);
            }
        }
        Ok(self.binding.ledger.drains().is_empty())
    }

    async fn active(&self) -> Result<u16, LlamaError> {
        let (identity, active) = observe(&self.gate).await?;
        if identity != self.binding.identity {
            return Err(LlamaError::InvalidStatus);
        }
        Ok(active)
    }

    #[cfg(test)]
    pub(super) fn ledger(&self) -> &Ledger {
        &self.binding.ledger
    }
}

async fn observe(gate: &LlamaGate) -> Result<(Identity, u16), LlamaError> {
    timeout(CONTROL_TIMEOUT, async {
        let _lease = gate.acquire().map_err(|_| LlamaError::ListenerUnverified)?;
        gate.activity.settled().await;
        let router = &gate.loader.router;
        let check = || {
            if !gate.accepting.load(Ordering::Acquire) {
                return Err(LlamaError::ListenerUnverified);
            }
            router.verify()
        };
        check()?;
        if router.state().await? != ModelState::Loaded {
            return Err(LlamaError::InvalidStatus);
        }
        let identity = gate.loader.fixed_worker().await?;
        let id = &router.model_id;
        check()?;
        let props = router
            .control
            .get(&format!("/props?model={id}&autoload=false"))
            .await?;
        check_properties(&props, id, identity)?;
        check()?;
        let slots = router
            .control
            .get(&format!("/slots?model={id}&autoload=false"))
            .await?;
        let active = active_slots(&slots, identity)?;
        check()?;
        // A deferred request could still be waiting to occupy a slot.
        let (processing, deferred) = router.control.requests(id).await?;
        if deferred != 0 || processing != u64::from(active.count_ones()) {
            return Err(LlamaError::Busy);
        }
        check()?;
        if router.state().await? != ModelState::Loaded
            || gate.loader.fixed_worker().await? != identity
        {
            return Err(LlamaError::InvalidStatus);
        }
        check()?;
        Ok((identity, active))
    })
    .await
    .map_err(|_| LlamaError::Unreachable)?
}

fn check_properties(bytes: &[u8], model: &str, identity: Identity) -> Result<(), LlamaError> {
    #[derive(Deserialize)]
    struct Properties {
        model_alias: String,
        total_slots: usize,
        endpoint_slots: bool,
        is_sleeping: bool,
        default_generation_settings: Generation,
    }
    #[derive(Deserialize)]
    struct Generation {
        n_ctx: u64,
    }
    let p: Properties = serde_json::from_slice(bytes).map_err(|_| LlamaError::InvalidStatus)?;
    if p.model_alias != model
        || !p.endpoint_slots
        || p.is_sleeping
        || p.total_slots != identity.count
        || p.default_generation_settings.n_ctx != identity.window
    {
        return Err(LlamaError::InvalidStatus);
    }
    Ok(())
}

fn active_slots(bytes: &[u8], identity: Identity) -> Result<u16, LlamaError> {
    #[derive(Deserialize)]
    struct Slot {
        id: usize,
        n_ctx: u64,
        is_processing: bool,
        id_task: Option<u64>,
    }
    let rows: Vec<Slot> = serde_json::from_slice(bytes).map_err(|_| LlamaError::InvalidStatus)?;
    if rows.len() != identity.count {
        return Err(LlamaError::InvalidStatus);
    }
    let mut active = 0;
    let mut tasks = std::collections::BTreeSet::new();
    for (id, row) in rows.into_iter().enumerate() {
        // The pinned server emits slots in index order. An idle slot
        // may omit the task entirely or retain its previous task ID.
        if row.id != id || row.n_ctx != identity.window {
            return Err(LlamaError::InvalidStatus);
        }
        if row.is_processing {
            if !tasks.insert(row.id_task.ok_or(LlamaError::InvalidStatus)?) {
                return Err(LlamaError::InvalidStatus);
            }
            active |= 1 << id;
        }
    }
    Ok(active)
}
