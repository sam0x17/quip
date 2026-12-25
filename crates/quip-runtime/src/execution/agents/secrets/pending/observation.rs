//! Wait for a public handoff edge while leaving the inference slot free.
//! The observer cannot create a selection, start a review or consume an offer.
use super::*;
use quip_types::secret_use::{Wait, WaitStage};
use std::sync::Weak;

pub(super) struct Receipt {
    sender: Weak<Work>,
    scope: SecretScope,
    peer: SessionId,
    policy: Arc<Policy>,
    expires: Instant,
    // One live receiver per sender-side wait. No payload travels here.
    waiting: watch::Sender<()>,
}

impl Receipt {
    pub(super) fn new(grant: &Grant) -> Self {
        Self {
            sender: Arc::downgrade(&grant.sender),
            scope: grant.publication.sender_scope().clone(),
            peer: grant.recipient.participant.session,
            policy: grant.policy.clone(),
            expires: grant.expires,
            waiting: watch::channel(()).0,
        }
    }

    fn matches(&self, generation: &Generation, peer: SessionId) -> bool {
        self.peer == peer
            && self.policy == generation.policy
            && self.scope == generation.scope
            && self
                .sender
                .upgrade()
                .is_some_and(|w| Arc::ptr_eq(&w, &generation.service.work))
            && Instant::now() < self.expires
    }
}

struct Changes {
    attachment: watch::Receiver<()>,
    sessions: Watches,
    hold: Option<watch::Receiver<()>>,
}

enum Observation {
    Ready(WaitStage),
    Pending(Changes),
}

impl Generation {
    pub(in super::super) async fn observe(
        self,
        proposal: Proposal,
        cancellation: Cancellation,
    ) -> SecretResult {
        let journal = self.service.coordination.journal.clone();
        let generation = Arc::new(self);
        let proposal = Arc::new(proposal);
        let deadline = tokio::time::Instant::now() + REVIEW_TIME;
        let work = &generation.service.work;
        let observe = async {
            // Retain the previous subscription through each new read.
            // Otherwise a journal event can create a false gap.
            let mut hold = None;
            loop {
                let generation = generation.clone();
                let proposal = proposal.clone();
                let status = journal
                    .call(move |store| Ok(generation.observe_once(store, &proposal)))
                    .await;
                let mut changes = match status {
                    Ok(Some(Observation::Ready(stage))) if work.live() => {
                        return SecretResult::Ready(stage);
                    }
                    Ok(Some(Observation::Pending(changes))) => changes,
                    Ok(_) => return SecretResult::Withdrawn,
                    Err(_) => return SecretResult::Unavailable,
                };
                drop(hold);
                hold = changes.hold.take();
                let changed = tokio::select! {
                    event = changes.attachment.changed() => event.is_ok(),
                    event = any_changed(&mut changes.sessions) => event,
                };
                if !changed {
                    return SecretResult::Withdrawn;
                }
            }
        };
        tokio::select! {
            biased;
            () = cancellation.cancelled() => SecretResult::Withdrawn,
            () = work.stop.cancelled() => SecretResult::Withdrawn,
            () = tokio::time::sleep_until(deadline) => SecretResult::Withdrawn,
            result = observe => result,
        }
    }

    fn observe_once(&self, store: &Store, proposal: &Proposal) -> Option<Observation> {
        let Call::Wait(wait) = &proposal.call else {
            return None;
        };
        let Service { work, coordination } = &self.service;
        // Subscribe before inspecting state. Only direct relatives registered
        // under this work, or an assigned child about to register, can wait.
        let (attachment, peer, assignment) = {
            let state = coordination.reviews.lock()?;
            let terminal = state.terminals.get(&self.owner.root)?;
            if terminal.owner != self.owner
                || !Arc::ptr_eq(state.work.get(&work.participant.session)?, work)
            {
                return None;
            }
            let mut assignment = None;
            let peer = if wait.stage == WaitStage::Released {
                // Only the issuing sender may learn that its offer closed.
                // By now the recipient may already have left the registry.
                let offer = terminal.offers.get(wait.reference.label())?;
                if !offer.receipt.matches(self, wait.peer) {
                    return None;
                }
                None
            } else if let Some(peer) = state.work.get(&wait.peer) {
                if peer.owner != Some(self.owner)
                    || !(work.parent.as_ref().is_some_and(|p| Arc::ptr_eq(p, peer))
                        || peer.parent.as_ref().is_some_and(|p| Arc::ptr_eq(p, work)))
                {
                    return None;
                }
                Some(peer.clone())
            } else {
                assignment = Some(*work.children.lock().ok()?.get(&wait.peer)?);
                None
            };
            (terminal.changed.subscribe(), peer, assignment)
        };
        if let Some(assignment) = assignment {
            let child = store.get_agent(wait.peer).ok()?;
            if child.assignment_event != assignment
                || child.id != wait.peer
                || child.parent_id != work.participant.session
                || child.root_id != work.root
                || child.parent_goal.is_some()
                || child.permissions != AgentPermissions::FULL
                || !matches!(child.state, AgentState::Pending | AgentState::Running)
            {
                return None;
            }
        }
        let facts = store
            .secret_facts(
                SecretInvocation {
                    caller: work.participant,
                    relative: peer.as_ref().map(|p| p.participant),
                    invocation: proposal.invocation,
                    call_id: &proposal.call_id,
                    call: &proposal.call,
                },
                &self.policy.tools,
            )
            .ok()?;
        if !facts.matches_scope(&self.scope)
            || store.get_branch(work.branch).ok()?.head != Some(proposal.node)
            || !self.owner.current(store)
            || !work.eligible(store, &self.policy)
            || peer
                .as_ref()
                .is_some_and(|p| !p.eligible(store, &self.policy))
            || coordination.review_policy().as_ref() != Some(&self.policy)
        {
            return None;
        }
        let mut hold = None;
        let (ready, publication) = {
            let mut state = coordination.reviews.lock()?;
            let terminal = state.terminal(self.owner)?;
            if wait.stage == WaitStage::Released {
                let offer = terminal.offers.get(wait.reference.label())?;
                // Claim spends the grant before Finish. Let the receiver
                // keep its sender alive until the last ticket is retired.
                let redeeming = terminal.pending.as_ref().and_then(|p| p.check.review()).is_some_and(|review|
                    matches!(&review.purpose, ReviewPurpose::Redeem {reference,..} if *reference == wait.reference));
                let closed = !redeeming && !offer.active.as_ref().is_some_and(|grant| grant.live());
                if !closed {
                    let first = offer.receipt.waiting.receiver_count() == 0;
                    hold = Some(offer.receipt.waiting.subscribe());
                    if first {
                        terminal.changed.send_replace(());
                    }
                }
                (closed, None)
            } else if peer.is_some() {
                terminal.readiness(wait)?
            } else {
                (false, None)
            }
        };
        if let Some(publication) = publication {
            let peer = peer.as_ref()?;
            let (sender, recipient) = if wait.stage == WaitStage::Offer {
                (peer, work)
            } else {
                (work, peer)
            };
            if !publication.matches(store, &self.policy, sender, Some(recipient)) {
                return None;
            }
        }
        if !work.live() || peer.as_ref().is_some_and(|w| !w.live()) {
            return None;
        }
        if ready {
            return Some(Observation::Ready(wait.stage));
        }
        let sessions = facts
            .ancestors()
            .chain(assignment.map(|_| wait.peer))
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .map(|s| coordination.journal.watch_commits(s))
            .collect();
        Some(Observation::Pending(Changes {
            attachment,
            sessions,
            hold,
        }))
    }
}

impl Terminal {
    fn readiness(&self, wait: &Wait) -> Option<(bool, Option<Arc<publication::Publication>>)> {
        let label = wait.reference.label();
        let idle = self.pending.is_none();
        if let Some(offer) = self.offers.get(label) {
            let grant = offer.active.as_ref()?;
            return (wait.stage == WaitStage::Offer && grant.live()).then(|| {
                (
                    idle && offer.receipt.waiting.receiver_count() > 0,
                    Some(grant.publication.clone()),
                )
            });
        }
        match self.published.get(label) {
            None => Some((false, None)),
            Some(Some(p)) => Some((idle && wait.stage == WaitStage::Selection, Some(p.clone()))),
            // A claim spends the selection before the offer becomes live.
            Some(None) if wait.stage == WaitStage::Offer => {
                let pending = self.pending.as_ref()?;
                if !matches!(&pending.check.review()?.purpose, ReviewPurpose::Offer(r) if *r == wait.reference)
                {
                    return None;
                }
                Some((false, Some(pending.check.publication.clone()?)))
            }
            Some(None) => None,
        }
    }
}

impl Ticket {
    // A root can yield to agent_wait as soon as its tool returns. That
    // retires the whole review family. Let an already waiting sender
    // observe closure first, including when the root has the only slot.
    pub(super) async fn hand_back(&self) {
        let Some(waiting) = self.closing_sender() else {
            return;
        };
        tokio::select! {
            () = waiting.closed() => (),
            () = self.check.work.stop.cancelled() => (),
            () = self.check.cancellation.cancelled() => (),
            () = tokio::time::sleep_until(self.check.expires.into()) => (),
        }
    }

    fn closing_sender(&self) -> Option<watch::Sender<()>> {
        let ReviewPurpose::Redeem { reference, .. } = &self.check.review()?.purpose else {
            return None;
        };
        let mut state = self.coordination.reviews.lock()?;
        let offer = state
            .terminal(self.check.owner)?
            .offers
            .get(reference.label())?;
        offer
            .active
            .is_none()
            .then(|| offer.receipt.waiting.clone())
    }
}
