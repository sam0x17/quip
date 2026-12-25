//! A bounded, voluntary rendezvous. Only public labels pass between
//! assignments. A sender stays in its tool call, freeing the inference
//! slot, until the proposed use settles or the handoff ends.
use super::*;
use quip_types::secret_use::Handoff;
use std::sync::{
    OnceLock,
    atomic::{AtomicBool, Ordering},
};

pub(in crate::execution::agents::secrets) struct Transfer {
    owner: Owner,
    caller: Party,
    peer: OnceLock<Party>,
    // Pin the first observed assignment even if it hasn't started yet.
    assignment: OnceLock<EventSequence>,
    proposal: pending::Proposal,
    policy: Arc<Policy>,
    expires: Instant,
    stop: Cancellation,
    delivered: AtomicBool,
    closed: Cancellation,
}

// Only the waiting task may keep an offer open. Journal jobs which
// outlive it cannot reinstall an offer after cancellation.
struct Waiting {
    transfer: Arc<Transfer>,
    service: Arc<Coordination>,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let transfer = &self.transfer;
        transfer.stop.cancel();
        if let Some(mut state) = self.service.reviews.lock()
            && let Some(terminal) = state.terminal(transfer.owner)
            && terminal
                .native
                .sending
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(transfer, current))
        {
            terminal.native.sending = None;
            if let Some(key) = transfer.key()
                && let Some(slot) = &terminal.native.using
            {
                slot.revoke(key);
            }
            terminal.changed.send_replace(());
        }
    }
}

enum StateChange {
    Done(SecretResult),
    Pending(tokio::sync::watch::Receiver<()>),
}

impl Generation {
    pub(in crate::execution::agents::secrets) async fn handoff(
        self,
        proposal: pending::Proposal,
        stop: Cancellation,
    ) -> SecretResult {
        let Call::Handoff(call) = &proposal.call else {
            return SecretResult::Withdrawn;
        };
        let peer = call.peer();
        let sender = &self.service.work;
        let c = &self.service.coordination;
        if !sender.parent.as_ref().unwrap_or(sender).native || !sender.live() || stop.is_cancelled()
        {
            return SecretResult::Withdrawn;
        }
        let Some(true) = c.reviews.lock().and_then(|mut state| {
            let terminal = state.direct_terminal(&self)?;
            Some(terminal.native.begin_ask(proposal.invocation))
        }) else {
            return SecretResult::Withdrawn;
        };
        let waiting = Waiting {
            service: c.clone(),
            transfer: Arc::new(Transfer {
                owner: self.owner,
                caller: Party::snapshot(&self),
                peer: OnceLock::new(),
                assignment: OnceLock::new(),
                proposal,
                policy: self.policy,
                expires: Instant::now() + pending::REVIEW_TIME,
                stop: stop.child_token(),
                delivered: AtomicBool::new(false),
                closed: Cancellation::new(),
            }),
        };
        let transfer = &waiting.transfer;
        let mut watches = [sender.participant.session, peer]
            .into_iter()
            .map(|s| c.journal.watch_commits(s))
            .collect();
        let observe = async {
            loop {
                let check = transfer.clone();
                let state = c.clone();
                let mut changed = match c
                    .journal
                    .call(move |store| Ok(check.advance(store, &state)))
                    .await
                {
                    Ok(Some(StateChange::Done(result))) => return result,
                    Ok(Some(StateChange::Pending(changed))) => changed,
                    Ok(None) => return SecretResult::Withdrawn,
                    Err(_) => return SecretResult::Unavailable,
                };
                tokio::select! {
                    event = changed.changed() => if event.is_err() { return SecretResult::Withdrawn; },
                    open = pending::any_changed(&mut watches) => if !open { return SecretResult::Withdrawn; },
                    // A settings file can change without a journal commit.
                    () = tokio::time::sleep(Duration::from_secs(1)) => (),
                }
            }
        };
        tokio::select! {
            biased;
            () = transfer.stop.cancelled() => SecretResult::Withdrawn,
            () = sender.stop.cancelled() => SecretResult::Withdrawn,
            () = tokio::time::sleep_until(transfer.expires.into()) => SecretResult::Withdrawn,
            () = transfer.closed.cancelled() => SecretResult::HandedBack,
            result = observe => if transfer.closed.is_cancelled() {SecretResult::HandedBack} else { result },
        }
    }
}

impl Transfer {
    fn key(&self) -> Option<&Reference> {
        match &self.proposal.call {
            Call::Handoff(Handoff::Send { reference, .. }) => Some(reference),
            _ => None,
        }
    }

    pub(super) fn close(&self) {
        self.closed.cancel();
    }

    pub(super) fn live(&self) -> bool {
        !self.stop.is_cancelled()
            && !self.closed.is_cancelled()
            && Instant::now() < self.expires
            && self.caller.work.live()
    }

    pub(super) fn facts(&self, store: &Store, c: &Coordination, peer: Option<&Arc<Work>>) -> bool {
        let work = &self.caller.work;
        self.live()
            && self.owner.current(store)
            && c.review_policy().as_ref() == Some(&self.policy)
            && work.eligible(store, &self.policy)
            && store
                .get_branch(work.branch)
                .is_ok_and(|branch| branch.head == Some(self.proposal.node))
            && store
                .secret_facts(
                    SecretInvocation {
                        caller: work.participant,
                        relative: peer.map(|p| p.participant),
                        invocation: self.proposal.invocation,
                        call_id: &self.proposal.call_id,
                        call: &self.proposal.call,
                    },
                    &self.policy.tools,
                )
                .is_ok_and(|facts| facts.matches_scope(&self.caller.scope))
    }

    // Every call pins the original peer. A replacement with identical
    // persisted session, branch and lease still has no delivery rights.
    fn advance(self: &Arc<Self>, store: &Store, c: &Coordination) -> Option<StateChange> {
        let Call::Handoff(call) = &self.proposal.call else {
            return None;
        };
        let id = call.peer();
        let actor = &self.caller.work;
        let (changed, peer, offer, assignment) = {
            let mut state = c.reviews.lock()?;
            if !self.caller.registered(&state) {
                return None;
            }
            let peer = state.work.get(&id).cloned();
            // Registration consumes the pending assignment under this same
            // lock. Sample either the new registration or the pending record.
            let assignment = if actor.parent.is_none() {
                Some(match &peer {
                    Some(peer) => peer.assignment,
                    None => *actor.children.lock().ok()?.get(&id)?,
                })
            } else {
                None
            };
            let terminal = state.terminal(self.owner)?;
            (
                terminal.changed.subscribe(),
                peer,
                terminal.native.sending.clone(),
                assignment,
            )
        };
        let wait = Some(StateChange::Pending(changed));
        if !self.facts(store, c, peer.as_ref()) {
            return None;
        }
        if let Some(assignment) = assignment {
            if *self.assignment.get_or_init(|| assignment) != assignment {
                return None;
            }
            let child = store.get_agent(id).ok()?;
            if child.id != id
                || child.parent_id != actor.participant.session
                || child.root_id != actor.root
                || child.assignment_event != assignment
                || child.parent_goal.is_some()
                || child.permissions != AgentPermissions::FULL
                || !matches!(child.state, AgentState::Pending | AgentState::Running)
            {
                return None;
            }
        }
        let Some(work) = peer else {
            if self.peer.get().is_some() || actor.parent.is_some() {
                return None;
            }
            return wait;
        };
        if work.owner != Some(self.owner)
            || !(work.parent.as_ref().is_some_and(|p| Arc::ptr_eq(p, actor))
                || actor.parent.as_ref().is_some_and(|p| Arc::ptr_eq(p, &work)))
        {
            return None;
        }
        let scope = store
            .secret_scope(work.participant, &self.policy.tools)
            .ok()?;
        let peer = self.peer.get_or_init(|| Party {
            work: work.clone(),
            scope,
        });
        if !Arc::ptr_eq(&peer.work, &work) || !peer.current(store, &self.policy) {
            return None;
        }
        if let Some(offer) = &offer
            && !Arc::ptr_eq(offer, self)
            && (!offer.pair(&work, actor)
                || offer.policy != self.policy
                || !offer.facts(store, c, Some(actor)))
        {
            return None;
        }
        let mut state = c.reviews.lock()?;
        if !self.live()
            || !work.live()
            || !self.caller.registered(&state)
            || !peer.registered(&state)
        {
            return None;
        }
        let terminal = state.terminal(self.owner)?;
        if terminal.pending.is_some() || terminal.native.staged.is_some() {
            return None;
        }
        match call {
            Handoff::Send { reference, .. } => {
                let creator = direct::Creator::from(actor.as_ref());
                if terminal.grants.get(reference.label()) != Some(&creator) {
                    return None;
                }
                if let Some(existing) = &terminal.native.sending {
                    return Arc::ptr_eq(existing, self)
                        .then_some(StateChange::Pending(terminal.changed.subscribe()));
                }
                if terminal.native.using.is_some() {
                    return None;
                }
                terminal.native.sending = Some(self.clone());
                terminal.changed.send_replace(());
                Some(StateChange::Pending(terminal.changed.subscribe()))
            }
            Handoff::Receive { .. } => {
                let Some(offer) = offer else {
                    return wait;
                };
                let key = offer.key()?;
                let creator = direct::Creator::from(work.as_ref());
                if !offer.live()
                    || !Arc::ptr_eq(terminal.native.sending.as_ref()?, &offer)
                    || terminal.grants.get(key.label()) != Some(&creator)
                    || offer.delivered.swap(true, Ordering::AcqRel)
                {
                    return None;
                }
                let (id, generation) = key.parts()?;
                Some(StateChange::Done(SecretResult::Received(id, generation)))
            }
        }
    }

    fn pair(&self, from: &Arc<Work>, to: &Arc<Work>) -> bool {
        self.live()
            && Arc::ptr_eq(&self.caller.work, from)
            && self
                .peer
                .get()
                .is_some_and(|peer| Arc::ptr_eq(&peer.work, to))
    }

    pub(super) fn binds(&self, from: &Arc<Work>, to: &Arc<Work>, keys: &[Reference]) -> bool {
        self.delivered.load(Ordering::Acquire)
            && self.pair(from, to)
            && self.key().is_some_and(|k| keys.contains(k))
    }

    pub(super) fn deadline(&self) -> Instant {
        self.expires
    }

    pub(super) fn revoke(&self, key: &Reference) {
        if self.key() == Some(key) {
            self.stop.cancel();
        }
    }
}
