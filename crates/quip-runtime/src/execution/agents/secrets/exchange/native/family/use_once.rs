//! The receiver asks to run a specific command. A public reference
//! identifies a value but grants no rights, even within a family.
//! Only this operation's waiter receives the approval. Keep its reservation
//! through process exit, so a second command cannot borrow the approval.
use super::*;
use quip_types::secret_use::NativeUse;
use std::sync::atomic::{AtomicBool, Ordering};

struct Request {
    review: NativeUse,
    grants: Vec<Arc<Grant>>,
    transfer: Option<Arc<handoff::Transfer>>,
    facts: SecretFacts,
    proposal: pending::Proposal,
    owner: Owner,
    expires: Instant,
}

pub(in crate::execution::agents::secrets) struct Slot {
    request: Arc<Request>,
    reply: Option<oneshot::Sender<bool>>,
}

impl Slot {
    pub(super) fn contains(&self, grant: &Arc<Grant>) -> bool {
        self.reply.is_none()
            && self.request.transfer.as_ref().is_none_or(|t| t.live())
            && self.request.grants.iter().any(|g| Arc::ptr_eq(g, grant))
    }

    pub(super) fn revoke(&self, reference: &Reference) {
        if self
            .request
            .review
            .operation
            .stdin
            .contains(reference.label())
        {
            self.request.cancel();
        }
    }
}

pub(in crate::execution::agents::secrets) struct Permit {
    spent: AtomicBool,
    coordination: Weak<Coordination>,
    request: Arc<Request>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.request.cancel();
        if let Some(c) = self.coordination.upgrade()
            && let Some(mut state) = c.reviews.lock()
            && let Some(terminal) = state.terminal(self.request.owner)
            && terminal
                .native
                .using
                .as_ref()
                .is_some_and(|s| Arc::ptr_eq(&s.request, &self.request))
        {
            terminal.native.using = None;
            // A matching sender may yield only after the review and all
            // associated process work have released their reservation.
            if let Some(transfer) = &self.request.transfer {
                transfer.close();
            }
            terminal.changed.send_replace(());
        }
    }
}

impl Permit {
    pub(in crate::execution::agents::secrets) fn approved(
        &self,
        recipient: &Generation,
        store: &Store,
        invocation: ToolInvocationId,
        operation: &quip_types::secret_use::Run,
    ) -> Option<Vec<Arc<Grant>>> {
        let review = &self.request.review;
        if review.invocation != invocation
            || review.operation != *operation
            || !self.request.grants.first()?.permits(recipient, store)
            || !self.request.current(store, &recipient.service.coordination)
        {
            return None;
        }
        let mut state = recipient.service.coordination.reviews.lock()?;
        if !self.request.grants.iter().all(|g| g.installed(&mut state))
            || self.spent.swap(true, Ordering::AcqRel)
        {
            return None;
        }
        Some(self.request.grants.clone())
    }

    async fn wait(
        self,
        mut reply: oneshot::Receiver<bool>,
        mut watches: pending::Watches,
    ) -> std::result::Result<Self, SecretResult> {
        let request = &self.request;
        let first = request.grants.first().ok_or(SecretResult::Withdrawn)?;
        loop {
            tokio::select! {
                biased;
                result = &mut reply => return match result {
                    Ok(true) => Ok(self),
                    Ok(false) => Err(SecretResult::Declined),
                    Err(_) => Err(SecretResult::Withdrawn),
                },
                () = first.interrupted() => return Err(SecretResult::Withdrawn),
                open = pending::any_changed(&mut watches) => if !open { return Err(SecretResult::Withdrawn); },
                () = tokio::time::sleep(Duration::from_secs(1)) => (),
            }
            let c = self.coordination.upgrade().ok_or(SecretResult::Withdrawn)?;
            let journal = c.journal.clone();
            let pending = request.clone();
            if !journal
                .call(move |store| Ok(pending.current(store, &c)))
                .await
                .unwrap_or(false)
            {
                return Err(SecretResult::Withdrawn);
            }
        }
    }
}

impl Request {
    fn cancel(&self) {
        for grant in &self.grants {
            grant.revoked.cancel();
        }
    }

    // All grants share the same two exact registrations, expiry and
    // policy. Only their references differ. Do journal reads once.
    fn current(&self, store: &Store, c: &Coordination) -> bool {
        let Some(first) = self.grants.first() else {
            return false;
        };
        let caller = &first.recipient.work;
        if self
            .transfer
            .as_ref()
            .is_some_and(|t| !t.facts(store, c, Some(caller)))
            || !first.current(store, c)
            || !store
                .get_branch(caller.branch)
                .is_ok_and(|b| b.head == Some(self.proposal.node))
            || !store
                .secret_facts(
                    SecretInvocation {
                        caller: caller.participant,
                        relative: None,
                        invocation: self.review.invocation,
                        call_id: &self.proposal.call_id,
                        call: &self.proposal.call,
                    },
                    &first.policy.tools,
                )
                .is_ok_and(|facts| facts == self.facts)
        {
            return false;
        }
        c.reviews
            .lock()
            .is_some_and(|mut state| self.valid(&mut state))
    }

    fn valid(&self, state: &mut State) -> bool {
        if !self.grants.iter().all(|g| g.terminal(state).is_some()) {
            return false;
        }
        let Some(terminal) = state.terminal(self.owner) else {
            return false;
        };
        match (&terminal.native.sending, &self.transfer) {
            (Some(active), Some(selected)) if Arc::ptr_eq(active, selected) && active.live() => (),
            (None, None) => (),
            _ => return false,
        }
        let public = &self.review.operation;
        let Ok(markers) = Reference::occurrences(&public.stdin) else {
            return false;
        };
        let recipient = direct::Creator::from(self.grants[0].recipient.work.as_ref());
        if markers.iter().any(|(_, key)| {
            !self.review.borrowed.contains(key)
                && terminal.grants.get(key.label()) != Some(&recipient)
        }) {
            return false;
        }
        let filter = terminal.vault.filter();
        // Never forward a public template that now contains private data.
        terminal.pending.is_none()
            && matches!(
                filter.redact(&public.command),
                std::borrow::Cow::Borrowed(_)
            )
            && matches!(filter.redact(&public.stdin), std::borrow::Cow::Borrowed(_))
    }
}

type PendingUse = (Permit, oneshot::Receiver<bool>, pending::Watches);

impl Generation {
    pub(in crate::execution::agents::secrets) async fn review_use(
        &self,
        proposal: pending::Proposal,
        stop: Cancellation,
    ) -> std::result::Result<Option<Permit>, SecretResult> {
        let requester = Generation {
            service: self.service.clone(),
            owner: self.owner,
            scope: self.scope.clone(),
            policy: self.policy.clone(),
        };
        let pending = self
            .service
            .coordination
            .journal
            .call(move |store| Ok(requester.begin_use(store, proposal, stop)))
            .await
            .map_err(|_| SecretResult::Unavailable)?
            .ok_or(SecretResult::Withdrawn)?;
        match pending {
            Some((permit, reply, watches)) => permit.wait(reply, watches).await.map(Some),
            None => Ok(None),
        }
    }

    // None rejects, Some(None) is an operation with only creator-owned
    // references. Validate all of those again at ordinary admission.
    fn begin_use(
        self,
        store: &Store,
        proposal: pending::Proposal,
        stop: Cancellation,
    ) -> Option<Option<PendingUse>> {
        let Call::Run(run) = &proposal.call else {
            return None;
        };
        let c = &self.service.coordination;
        let work = &self.service.work;
        let markers = Reference::occurrences(&run.stdin).ok()?;
        let creator = direct::Creator::from(work.as_ref());
        let mut borrowed = Vec::new();
        let (sender, transfer) = {
            let mut state = c.reviews.lock()?;
            let terminal = state.terminal(self.owner)?;
            let mut source = None;
            for (_, key) in markers {
                let who = *terminal.grants.get(key.label())?;
                if who == creator {
                    continue;
                }
                if source.replace(who).is_some_and(|previous| previous != who) {
                    return None;
                }
                if !borrowed.contains(&key) {
                    borrowed.push(key);
                }
            }
            let Some(source) = source else {
                return Some(None);
            };
            let transfer = terminal.native.sending.clone();
            (state.work.get(&source.session())?.clone(), transfer)
        };
        let (parent, child) = if sender.participant.session == self.owner.root {
            (&sender, work)
        } else {
            (work, &sender)
        };
        if !parent.native
            || parent.branch != self.owner.branch
            || parent.owner != Some(self.owner)
            || child.owner != Some(self.owner)
            || !Arc::ptr_eq(child.parent.as_ref()?, parent)
            || !self.scope.allows(RUN)
        {
            return None;
        }
        let scope = store
            .secret_scope(sender.participant, &self.policy.tools)
            .ok()?;
        if !scope.allows(SHARE) || !scope.allows(RUN) {
            return None;
        }
        let facts = store
            .secret_facts(
                SecretInvocation {
                    caller: work.participant,
                    relative: None,
                    invocation: proposal.invocation,
                    call_id: &proposal.call_id,
                    call: &proposal.call,
                },
                &self.policy.tools,
            )
            .ok()?;
        if !facts.matches_scope(&self.scope) {
            return None;
        }
        let review = NativeUse {
            attachment: self.owner.attachment,
            snapshot: CommandId::new(),
            selection: Selection {
                owner: scope.actor(),
                recipient: self.scope.actor(),
            },
            invocation: proposal.invocation,
            operation: run.clone(),
            borrowed,
        };
        if !review.valid() {
            return None;
        }
        let mut expires = Instant::now() + pending::REVIEW_TIME;
        if let Some(transfer) = &transfer {
            if !transfer.binds(&sender, work, &review.borrowed)
                || !transfer.facts(store, c, Some(work))
            {
                return None;
            }
            expires = expires.min(transfer.deadline());
        }
        let grants = review
            .borrowed
            .iter()
            .map(|reference| {
                Arc::new(Grant {
                    owner: self.owner,
                    reference: reference.clone(),
                    sender: Party {
                        work: sender.clone(),
                        scope: scope.clone(),
                    },
                    recipient: Party::snapshot(&self),
                    policy: self.policy.clone(),
                    expires,
                    revoked: stop.child_token(),
                })
            })
            .collect();
        let request = Arc::new(Request {
            review,
            grants,
            transfer,
            facts,
            proposal,
            owner: self.owner,
            expires,
        });
        let watches = [sender.participant.session, work.participant.session]
            .into_iter()
            .map(|id| c.journal.watch_commits(id))
            .collect();
        if !request.current(store, c) {
            return None;
        }
        let (send, reply) = oneshot::channel();
        let mut state = c.reviews.lock()?;
        if !request.valid(&mut state) {
            return None;
        }
        let terminal = state.terminal(self.owner)?;
        if terminal.native.using.is_some() || !terminal.native.begin_ask(request.review.invocation)
        {
            return None;
        }
        terminal.native.using = Some(Slot {
            request: request.clone(),
            reply: Some(send),
        });
        terminal.changed.send_replace(());
        drop(state);
        Some(Some((
            Permit {
                spent: AtomicBool::new(false),
                coordination: Arc::downgrade(c),
                request,
            },
            reply,
            watches,
        )))
    }
}

impl Coordination {
    pub(in crate::execution::agents::secrets) fn respond_use(
        &self,
        store: &Store,
        owner: Owner,
        message: Exchange,
    ) -> Option<Reply> {
        let empty = matches!(message, Exchange::InspectUse { .. }).then_some(Reply::UsePending {
            review: None,
            remaining_ms: 0,
        });
        let request = {
            let mut state = self.reviews.lock()?;
            let terminal = state.terminal(owner)?;
            let Some(slot) = &terminal.native.using else {
                return empty;
            };
            if slot.reply.is_none() {
                return empty;
            }
            slot.request.clone()
        };
        if !request.current(store, self) {
            request.cancel();
            return empty;
        }
        let mut state = self.reviews.lock()?;
        if !request.valid(&mut state) {
            return empty;
        }
        let slot = state.terminal(owner)?.native.using.as_mut()?;
        if !Arc::ptr_eq(&request, &slot.request)
            || slot.reply.as_ref().is_none_or(oneshot::Sender::is_closed)
        {
            return empty;
        }
        let remaining_ms = pending::remaining_ms(request.expires, Instant::now())?;
        let approved = match message {
            Exchange::InspectUse { .. } => {
                return Some(Reply::UsePending {
                    review: Some(Box::new(request.review.clone())),
                    remaining_ms,
                });
            }
            Exchange::ApproveUse { review } if *review == request.review => true,
            Exchange::DeclineUse { review } if *review == request.review => false,
            _ => return None,
        };
        slot.reply.take()?.send(approved).ok()?;
        if !approved {
            request.cancel();
        }
        Some(Reply::Recorded)
    }
}
