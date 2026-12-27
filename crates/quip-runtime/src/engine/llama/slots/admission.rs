//! The controller creates one of these gates per assigned route. Its
//! provider can consume only that route's next preparation.

use super::{FixedPool, FixedSlots};
use crate::engine::{
    pool::{ORPHAN_AFTER, Position, Request, Reservation},
    residency::{Admission, Residency},
};
use quip_agent::{
    compaction::SummaryRetry,
    executor::{InferenceGate, PoolAdmission, PoolRetry},
};
use quip_models::{ErrorKind, LlamaSlot, ModelError, OpenAiProvider};
use quip_types::SessionId;
use std::{
    pin::Pin,
    sync::{Arc, Mutex, atomic::Ordering},
};

struct Route {
    worker: FixedPool,
    assigned: Option<Mutex<Option<Reservation>>>,
    residency: Arc<Residency>,
    session: SessionId,
    model: String,
    tokens: u64,
    request: Mutex<(SessionId, bool, Option<Position>)>,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    withdrawn: bool,
    lease: Option<Arc<()>>,
    dispatch: Option<Dispatch>,
}

struct Dispatch {
    worker: FixedSlots,
    reservation: Reservation,
    pending: Option<LlamaSlot>,
    // Returning the slot to Reserved does not prove a failed stream
    // was unsent. Wait for the executor to start a fresh request.
    settled: bool,
    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    checking: std::sync::Weak<()>,
    refused: Arc<std::sync::atomic::AtomicBool>,
    residency: Admission,
    engine: Box<dyn Send>,
    fixed: Arc<super::super::idle::FixedLease>,
}

struct Lease(Arc<Mutex<State>>);

impl Drop for Lease {
    fn drop(&mut self) {
        let dispatch = {
            let mut state = self.0.lock().expect("fixed slot lease");
            state.lease = None;
            state.dispatch.take()
        };
        let Some(dispatch) = dispatch else {
            return;
        };
        let worker = dispatch.worker;
        if !worker.gate.slots.release(dispatch.reservation) {
            return;
        }
        // The server handles priority /slots and /metrics during decode
        // while a previously delivered completion may still be invisible.
        // Its fate is ambiguous until this router is retired. Never grant
        // an interrupted slot on the strength of a quiet sample.
        tokio::spawn(async move {
            tokio::select! {
                () = worker.gate.slots.exited.cancelled() => worker.binding.settle_drains(),
                () = tokio::time::sleep(ORPHAN_AFTER) => {
                    worker.binding.ledger.activity();
                    // A late stream drop may have followed the owner's
                    // final scan. Expiry alone never releases that charge.
                    if worker.gate.slots.exited.is_cancelled() {
                        worker.binding.settle_drains();
                    }
                }
            }
            drop((dispatch.residency, dispatch.engine, dispatch.fixed));
            worker.gate.slots.notify();
        });
    }
}

fn expired() -> ModelError {
    ModelError::new(
        ErrorKind::Backend,
        "the checked llama.cpp request is no longer available",
    )
}

impl FixedPool {
    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    fn check_listener(&self) {
        if self.0.loader.independent_gpu.get().is_some() && !(self.0.owned)() {
            self.0.slots.failed_check();
        }
    }

    pub(in crate::engine) fn route(
        &self,
        provider: OpenAiProvider,
        residency: Arc<Residency>,
        session: SessionId,
        model: String,
        requested: Option<u64>,
    ) -> (OpenAiProvider, Arc<dyn InferenceGate>) {
        self.bind_route(provider, residency, session, model, requested, None)
    }

    #[cfg(test)]
    pub(super) fn assigned_route(
        &self,
        provider: OpenAiProvider,
        residency: Arc<Residency>,
        session: SessionId,
        model: String,
        assigned: Option<Reservation>,
    ) -> (OpenAiProvider, Arc<dyn InferenceGate>) {
        self.bind_route(provider, residency, session, model, None, assigned)
    }

    fn bind_route(
        &self,
        provider: OpenAiProvider,
        residency: Arc<Residency>,
        session: SessionId,
        model: String,
        requested: Option<u64>,
        assigned: Option<Reservation>,
    ) -> (OpenAiProvider, Arc<dyn InferenceGate>) {
        // A fixed partition is never available to a sibling. A shared
        // worker reserves the chat's own ceiling across all its streams.
        let default = u64::from(self.0.loader.context_tokens);
        let tokens = self
            .shared_window()
            .map_or(default, |limit| requested.unwrap_or(default).min(limit));
        let gate = Arc::new(Route {
            worker: self.clone(),
            assigned: assigned.map(|grant| Mutex::new(Some(grant))),
            residency,
            session,
            model,
            tokens,
            request: Mutex::new((session, false, None)),
            state: Arc::default(),
        });
        let state = Arc::downgrade(&gate.state);
        let route = Arc::downgrade(&gate);
        let provider = provider.with_checked_llama_slot_dispatch(
            move || {
                let state = state.upgrade().ok_or_else(expired)?;
                let mut guard = state.lock().expect("fixed slot lease");
                guard
                    .dispatch
                    .as_mut()
                    .and_then(|dispatch| dispatch.pending.take())
                    .ok_or_else(expired)
            },
            move || {
                let route = route.upgrade().ok_or_else(expired_grant)?;
                let state = route.state.lock().expect("fixed slot lease");
                let dispatch = state.dispatch.as_ref().ok_or_else(expired_grant)?;
                if route.live(&state, dispatch) {
                    Ok(())
                } else {
                    Err(expired_grant())
                }
            },
        );
        // Independent workers also require the live listener and approval
        // checks on every send, including tokenizer requests.
        #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
        let provider = if gate.assigned.is_some() && self.0.loader.independent_gpu.get().is_some() {
            gate.protect(provider)
        } else {
            provider
        };
        (provider, gate)
    }
}

fn expired_grant() -> ModelError {
    ModelError::new(ErrorKind::Cancelled, "The worker assignment expired.")
}

impl Route {
    fn live(&self, state: &State, dispatch: &Dispatch) -> bool {
        let gate = &self.worker.0;
        !state.withdrawn
            && state.lease.is_some()
            && gate.accepting.load(Ordering::Acquire)
            && !gate.slots.closed()
            && gate.slots.current().as_ref().is_some_and(|binding| {
                Arc::ptr_eq(binding, &dispatch.worker.binding)
                    && binding.ledger.admission_status().0
            })
    }

    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    fn protect(self: &Arc<Self>, provider: OpenAiProvider) -> OpenAiProvider {
        let route = Arc::downgrade(self);
        provider.with_llama_dispatch_guard(
            move || {
                let route = route.upgrade().ok_or_else(expired_grant)?;
                let gate = &route.worker.0;
                route.worker.check_listener();
                let approved = gate.loader.check_approval().is_ok();
                let state = route.state.lock().expect("fixed slot lease");
                let dispatch = state.dispatch.as_ref().ok_or_else(expired_grant)?;
                if approved && route.live(&state, dispatch) {
                    return Ok(());
                }
                // A provider guard refusal precedes the slot's own
                // refusal callback. Preserve that proof only while the
                // very preparation taken by the provider is still alive,
                // permanently fenced, and has not crossed its send marker.
                if route.worker.retiring()
                    && dispatch.pending.is_none()
                    && dispatch.checking.upgrade().is_some()
                    && !dispatch.reservation.streaming()
                {
                    dispatch.refused.store(true, Ordering::Release);
                }
                Err(expired_grant())
            },
            std::future::pending,
        )
    }
}

impl InferenceGate for Route {
    fn hardware(&self) -> Option<quip_types::GenerationHardware> {
        self.worker.0.hardware()
    }

    fn acquire(&self) -> Result<Box<dyn Send>, String> {
        let mut state = self.state.lock().expect("fixed slot lease");
        if state.withdrawn {
            return Err("the llama.cpp assignment has been withdrawn".into());
        }
        if state.lease.is_some() {
            return Err("the llama.cpp route is already in use".into());
        }
        state.lease = Some(Arc::new(()));
        Ok(Box::new(Lease(self.state.clone())))
    }

    fn reassign_before_send(&self) -> Option<Box<dyn Send>> {
        let state = self.state.lock().expect("fixed slot lease");
        if !state.withdrawn
            && state.lease.is_some()
            && state.dispatch.is_none()
            && self.worker.retiring()
        {
            // The controller waits for a replacement before routing
            // again. Do not retain either the slot or a generation lease.
            Some(Box::new(()))
        } else {
            None
        }
    }

    fn reassign_refused(&self) -> Option<Box<dyn Send>> {
        let state = self.state.lock().expect("fixed slot lease");
        let dispatch = state.dispatch.as_ref()?;
        if !state.withdrawn
            && self.worker.retiring()
            && dispatch.refused.swap(false, Ordering::AcqRel)
            && !dispatch.reservation.streaming()
        {
            Some(Box::new(()))
        } else {
            None
        }
    }

    fn pool(&self) -> Option<&dyn PoolAdmission> {
        Some(self)
    }

    fn check_dispatch(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            // A caller may still be waiting for residency or GPU memory
            // and hold the very lease needed to replace this router.
            // Closing the ledger alone would never wake that caller.
            tokio::select! {
                biased;
                () = self.worker.0.slots.closing.cancelled() => Err("the llama.cpp slot pool closed".into()),
                result = self.admit() => {
                    // The listener may vanish before the supervisor observes
                    // process exit. Fence an independent member before exposing
                    // its failure to an unsent caller.
                    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
                    if result.is_err() {
                        self.worker.check_listener();
                    }
                    result
                },
            }
        })
    }
}

impl Route {
    async fn admit(&self) -> Result<(), String> {
        let lease = {
            let state = self.state.lock().expect("fixed slot lease");
            state
                .lease
                .clone()
                .filter(|_| !state.withdrawn && state.dispatch.is_none())
                .ok_or("invalid llama.cpp dispatch lease")?
        };
        let (root, exclusive, position) = self.request.lock().expect("fixed slot request").clone();
        // Load and verify placement under both leases. The selected
        // worker's ledger is authoritative only after this check.
        let residency = self
            .residency
            .admit_window(&self.model, self.session, false)
            .await?;
        let gate = &self.worker.0;
        if gate.slots.closed.load(Ordering::Acquire) {
            return Err("the llama.cpp slot pool is retiring".into());
        }
        let lease_guard = gate.acquire()?;
        gate.check_dispatch().await?;
        let fixed = gate.activity.hold_fixed();
        let worker = FixedSlots::bind(gate.clone())
            .await
            .map_err(|err| err.to_string())?;
        let request = Request {
            root,
            session: self.session,
            copy: 0,
            tokens: self.tokens,
            exclusive,
        };
        let parked = fixed.park();
        let reservation = if let Some(assigned) = &self.assigned {
            let mut grant = assigned
                .lock()
                .expect("assigned slot")
                .take()
                .ok_or("This assignment was already used.")?;
            if !grant.assigned_to(&worker.binding.ledger, request) {
                return Err("The selected slot no longer matches this request.".into());
            }
            // The group already ranked this exclusive retry. Never use
            // the old worker's ticket to admit a different reservation.
            if let Some(position) = position {
                grant.resume_summary(&position);
            }
            worker
                .check(grant.slot())
                .await
                .map_err(|err| err.to_string())?;
            grant
        } else {
            worker
                .reserve_at(request, position)
                .await
                .map_err(|err| err.to_string())?
        };
        drop(parked);
        let mut state = self.state.lock().expect("fixed slot lease");
        if state.withdrawn
            || state.dispatch.is_some()
            || !state
                .lease
                .as_ref()
                .is_some_and(|held| Arc::ptr_eq(held, &lease))
        {
            return Err("the llama.cpp dispatch lease ended".into());
        }
        state.dispatch = Some(Dispatch {
            worker,
            reservation,
            residency,
            engine: lease_guard,
            fixed,
            pending: None,
            settled: false,
            #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
            checking: Default::default(),
            refused: Arc::default(),
        });
        Ok(())
    }
}

impl PoolAdmission for Route {
    fn child_room(&self, tokens: u64) -> Option<(u16, u16)> {
        let state = self.state.lock().expect("fixed slot lease");
        let dispatch = state.dispatch.as_ref()?;
        if !self.live(&state, dispatch) {
            return None;
        }
        dispatch.reservation.child_room(tokens)
    }

    fn prepare(&self, root: SessionId, exclusive: bool) {
        *self.request.lock().expect("fixed slot request") = (root, exclusive, None);
    }

    fn prepare_retry(&self, root: SessionId, prior: &PoolRetry) {
        *self.request.lock().expect("fixed slot request") =
            (root, true, prior.position::<Position>().cloned());
    }

    fn summary_retry(&self) -> Option<SummaryRetry> {
        self.state
            .lock()
            .expect("fixed slot lease")
            .dispatch
            .as_ref()
            .map(|d| d.reservation.summary.clone())
    }

    fn retry_position(&self) -> PoolRetry {
        self.state
            .lock()
            .expect("fixed slot lease")
            .dispatch
            .as_ref()
            .map(|d| PoolRetry::new(d.reservation.position()))
            .unwrap_or_default()
    }

    fn withdraw_unsent(&self) -> bool {
        let mut state = self.state.lock().expect("fixed slot lease");
        if state.withdrawn || state.lease.is_none() {
            return false;
        }
        if let Some(dispatch) = state.dispatch.as_mut() {
            if dispatch.settled || !dispatch.reservation.withdraw_preparation() {
                return false;
            }
            dispatch.pending = None;
        }
        state.withdrawn = true;
        true
    }

    fn begin_count(&self) {
        let mut state = self.state.lock().expect("fixed slot lease");
        if let Some(dispatch) = state.dispatch.as_mut() {
            dispatch.reservation.begin_count();
            dispatch.settled = false;
            // Only this executor-owned count may request a new assignment.
            // Detached provider handles never own a completion's refusal.
            dispatch.refused = Arc::default();
        }
    }

    fn end_count(&self, error: Option<&mut ModelError>) {
        let mut state = self.state.lock().expect("fixed slot lease");
        if let Some(dispatch) = state.dispatch.as_mut() {
            if error
                .as_ref()
                .is_some_and(|e| e.kind == ErrorKind::Cancelled)
                && self.worker.retiring()
                && dispatch.pending.is_none()
                && !dispatch.reservation.streaming()
            {
                dispatch.refused.store(true, Ordering::Release);
            }
            let memory = error.filter(|e| e.kind == ErrorKind::MemoryAdmission);
            if dispatch.reservation.end_count(memory.is_some())
                && let Some(error) = memory
            {
                error.kind = ErrorKind::PoolPressure;
            }
        }
    }

    fn begin(&self, prompt: u64, output: u64) -> Result<(), ModelError> {
        let mut state = self.state.lock().expect("fixed slot lease");
        if state.withdrawn {
            return Err(expired_grant());
        }
        let dispatch = state.dispatch.as_mut().ok_or_else(expired)?;
        let slot = dispatch.reservation.slot();
        let worker = dispatch.worker.clone();
        // One signal per preparation. A stale handle can never attest
        // that a later send on a reused reservation was refused.
        dispatch.refused = Arc::default();
        let refused = dispatch.refused.clone();
        let prepared = dispatch
            .reservation
            .prepare_fixed(prompt, output)
            .inspect_err(|_| {
                if self.worker.retiring() {
                    refused.store(true, Ordering::Release);
                }
            })?;
        #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
        let checking = {
            let checking = Arc::new(());
            dispatch.checking = Arc::downgrade(&checking);
            checking
        };
        dispatch.settled = false;
        let fixed = Arc::downgrade(&dispatch.fixed);
        dispatch.pending = Some(
            prepared
                .with_worker_check(async move {
                    let _parked = fixed.upgrade().map(|lease| lease.park());
                    let check = worker.check(slot).await;
                    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
                    if check.is_err() {
                        FixedPool(worker.gate.clone()).check_listener();
                    }
                    check.map_err(|err| match err {
                        super::LlamaError::Admission(reason) => {
                            ModelError::new(ErrorKind::Backend, reason)
                        }
                        _ => expired(),
                    })
                })
                .on_refusal(move || {
                    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
                    drop(checking);
                    refused.store(true, Ordering::Release)
                }),
        );
        Ok(())
    }

    fn end(&self, error: Option<&mut ModelError>) {
        let mut state = self.state.lock().expect("fixed slot lease");
        if let Some(dispatch) = state.dispatch.as_mut()
            && dispatch.reservation.streaming()
        {
            dispatch.settled = true;
            let overlap = dispatch
                .reservation
                .stream_ended(error.as_deref().map(|e| e.kind));
            if overlap && let Some(error) = error.filter(|e| e.kind == ErrorKind::MemoryAdmission) {
                error.kind = ErrorKind::PoolPressure;
            }
        }
    }
}
