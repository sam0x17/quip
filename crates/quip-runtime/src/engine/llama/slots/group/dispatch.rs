//! Bind an executor request to its own admission and its selected listener.
use super::{
    priority::{Attempt, Retry},
    *,
};
use crate::capacity::elastic::ROOT_WINDOW;
use quip_agent::executor::{PoolAdmission, RouteTurn, name_route_wait};
use quip_types::{SessionId, TurnWait};
use std::pin::Pin;

struct Pending {
    request: Request,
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

impl Group {
    pub(in crate::engine) async fn dispatch(
        &self,
        session: SessionId,
        turn: RouteTurn,
        window: u64,
    ) -> Result<(OpenAiProvider, Arc<dyn InferenceGate>), String> {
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
        let pending = turn.take::<Pending>();
        name_route_wait(TurnWait::Queued {
            ahead: self.queued().saturating_sub(usize::from(pending.is_some())) as _,
        });
        let (_, provider, gate, attempt) = if let Some(ticket) = pending {
            if ticket.request != request {
                return Err("The queued request changed before reassignment.".into());
            }
            let retry = ticket
                .proof
                .lock()
                .expect("worker retry")
                .take()
                .ok_or("The worker retry was already claimed.")?;
            self.route_retry(retry).await?
        } else {
            self.route_ranked(request, window).await?
        };
        Ok((
            provider.with_prompt_progress(),
            Arc::new(Gate {
                turn,
                request,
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
        mut slots: Option<&mut Vec<(SessionId, usize)>>,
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
            let start = slots.as_ref().map_or(0, |rows| rows.len());
            let counts = endpoint.pool.activity(slots.as_deref_mut());
            active += counts.0;
            serving += counts.1;
            if let Some(rows) = slots.as_deref_mut() {
                // Each independent worker owns one local slot numbered zero.
                for (_, slot) in &mut rows[start..] {
                    *slot = index;
                }
            }
        }
        (active, serving)
    }
}
