//! Bind an executor request to its own admission and its selected listener.
use super::{
    priority::{Attempt, Retry},
    *,
};
use crate::{
    capacity::elastic::ROOT_WINDOW,
    engine::pool::{
        Refusal,
        workers::{Rank, Transfer},
    },
};
use quip_agent::executor::{PoolAdmission, RouteTurn};
use quip_types::SessionId;
use std::pin::Pin;

struct Pending {
    request: Request,
    private: bool,
    proof: Mutex<Option<Retry>>,
}

impl quip_agent::executor::RoutePosition for Pending {
    fn park(&self) {
        if let Some(retry) = self.proof.lock().expect("worker retry").as_mut() {
            retry.park();
        }
    }
}

struct Gate {
    turn: RouteTurn,
    private: bool,
    request: Request,
    attempt: Mutex<Option<Attempt>>,
    gate: Arc<dyn InferenceGate>,
}

impl Gate {
    fn requeue(&self, proof: Option<Box<dyn Send>>) -> Option<Box<dyn Send>> {
        // A negative check before preparation leaves the rank available
        // for a later, positive refusal on this same lease.
        let proof = proof?;
        let attempt = self.attempt.lock().expect("worker assignment").take()?;
        let retry = attempt.retry(proof)?;
        let pending = Arc::new(Pending {
            request: self.request,
            private: self.private,
            proof: Mutex::new(Some(retry)),
        });
        self.turn.remember(&pending);
        Some(Box::new(pending))
    }
}

impl InferenceGate for Gate {
    fn needs_fresh_assignment(&self) -> bool {
        true
    }

    fn acquire(&self) -> Result<Box<dyn Send>, String> {
        self.gate.acquire()
    }

    fn pool(&self) -> Option<&dyn PoolAdmission> {
        self.gate.pool()
    }

    fn check_dispatch(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        self.gate.check_dispatch()
    }

    fn reassign_before_send(&self) -> Option<Box<dyn Send>> {
        self.requeue(self.gate.reassign_before_send())
    }

    fn reassign_refused(&self) -> Option<Box<dyn Send>> {
        self.requeue(self.gate.reassign_refused())
    }
}

/// The controller keeps this order across cancellation of a generation's
/// wait future. Dropping the registration itself cancels the request.
pub(in crate::engine) struct Registration {
    request: Request,
    private: bool,
    turn: RouteTurn,
    rank: Option<Rank>,
    proof: Option<Box<dyn Send>>,
}

pub(in crate::engine) struct Handoff {
    model: String,
    transfer: Transfer,
}

#[derive(Debug)]
pub(in crate::engine) enum DispatchError {
    Replaced,
    Blocked(String),
}

impl Group {
    /// The caller holds transition authority and must join the old owners
    /// before publishing a successor. None leaves a busy group untouched.
    pub(in crate::engine) fn handoff(&self) -> Option<Handoff> {
        let transfer = self.slots.handoff()?;
        self.stop.cancel();
        Some(Handoff {
            model: self.model.clone(),
            transfer,
        })
    }

    pub(in crate::engine) fn handed_off(&self) -> bool {
        self.slots.handed_off()
    }

    /// Call after validating ownership, policy and capacity on the new
    /// generation and before making it visible to other requests.
    pub(in crate::engine) fn adopt(&self, handoff: Handoff) -> Result<(), String> {
        if handoff.model != self.model {
            return Err("A different model cannot inherit a worker queue.".into());
        }
        self.slots
            .adopt(handoff.transfer)
            .map_err(|_| "The new workers cannot inherit this queue.".into())
    }

    pub(in crate::engine) fn register(
        &self,
        session: SessionId,
        private: bool,
        turn: RouteTurn,
        window: u64,
    ) -> Result<Registration, String> {
        if window > ROOT_WINDOW || window == 0 {
            return Err("This chat requires a different worker context window.".into());
        }
        let request = Request {
            session,
            root: turn.root,
            tokens: window,
            copy: 0,
            exclusive: turn.exclusive,
        };
        let (rank, proof) = if let Some(ticket) = turn.take::<Pending>() {
            if ticket.request != request || ticket.private != private {
                return Err("The queued request changed before reassignment.".into());
            }
            let retry = ticket
                .proof
                .lock()
                .expect("worker retry")
                .take()
                .ok_or("The worker retry was already claimed.")?;
            let (rank, proof) = retry.resume()?;
            (rank, Some(proof))
        } else {
            let rank = self
                .slots
                .rank(request, window)
                .map_err(|err| format!("Worker admission failed ({err:?})."))?;
            (rank, None)
        };
        Ok(Registration {
            turn,
            request,
            private,
            rank: Some(rank),
            proof,
        })
    }

    /// Consume the rank only at the point of grant. No await separates
    /// obtaining the reservation from transferring it to its gate.
    pub(in crate::engine) async fn assign_registered(
        &self,
        pending: &mut Registration,
    ) -> Result<(OpenAiProvider, Arc<dyn InferenceGate>), DispatchError> {
        let Some(rank) = &pending.rank else {
            return Err(DispatchError::Blocked(
                "The worker assignment was already claimed.".into(),
            ));
        };
        let (index, grant) = match self.slots.wait_ranked(rank).await {
            Ok(grant) => grant,
            Err(Refusal::Draining) if self.handed_off() => return Err(DispatchError::Replaced),
            Err(err) => {
                return Err(DispatchError::Blocked(format!(
                    "Worker admission failed ({err:?})."
                )));
            }
        };
        let rank = pending.rank.take().expect("owned worker rank");
        let (_, provider, gate, attempt) = self
            .finish_ranked(index, grant, rank)
            .map_err(DispatchError::Blocked)?;
        drop(pending.proof.take());
        Ok((
            provider.with_prompt_progress().with_managed_reasoning(),
            Arc::new(Gate {
                turn: pending.turn.clone(),
                request: pending.request,
                private: pending.private,
                gate,
                attempt: Mutex::new(Some(attempt)),
            }),
        ))
    }

    pub(in crate::engine) fn checked_workers(&self) -> u32 {
        self.slots.available_members()
    }

    // First exclude grants, replacements and final sends under their own
    // admission locks. Only then notify owners that they can begin retiring.
    pub(super) fn revoke(&self) {
        self.slots.close();
        self.stop.cancel();
    }

    pub(in crate::engine) fn close(&self) {
        self.revoke();
        for endpoint in self
            .endpoints
            .lock()
            .expect("worker group")
            .iter()
            .flatten()
        {
            endpoint.pool.close();
        }
    }

    pub(in crate::engine) fn activity(
        &self,
        mut slots: Option<&mut crate::engine::pool::SlotSnapshot>,
    ) -> (u64, u64) {
        let mut active = 0;
        let mut serving = 0;
        for (index, item) in self
            .endpoints
            .lock()
            .expect("worker group")
            .iter()
            .enumerate()
        {
            let Some(endpoint) = item else { continue };
            let start = slots.as_ref().map_or(0, |rows| rows.owners.len());
            let counts = endpoint.pool.activity(slots.as_deref_mut());
            active += counts.0;
            serving += counts.1;
            if let Some(rows) = slots.as_deref_mut() {
                // Each independent worker owns one local slot numbered zero.
                rows.pool = None;
                for owner in &mut rows.owners[start..] {
                    owner.slot = index;
                }
            }
        }
        (active, serving)
    }
}
