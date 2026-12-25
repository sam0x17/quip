//! An additional, revocable stdin permission. Only the native creator
//! can delegate a label. No publication, GitHub approval, message or
//! tool argument constructs one of these grants.
use super::*;
pub(in crate::execution::agents::secrets) mod handoff;
pub(in crate::execution::agents::secrets) mod use_once;
use quip_types::secret_use::{RUN, SHARE, Selection};

// Do not retain Coordination here. The terminal already belongs to it.
struct Party {
    work: Arc<Work>,
    scope: SecretScope,
}

impl Party {
    fn snapshot(g: &Generation) -> Self {
        Self {
            work: g.service.work.clone(),
            scope: g.scope.clone(),
        }
    }

    fn registered(&self, state: &State) -> bool {
        state
            .work
            .get(&self.work.participant.session)
            .is_some_and(|current| Arc::ptr_eq(current, &self.work))
    }

    fn current(&self, store: &Store, policy: &Policy) -> bool {
        self.work.eligible(store, policy)
            && store
                .secret_scope(self.work.participant, &policy.tools)
                .is_ok_and(|scope| scope == self.scope)
    }
}

pub(in super::super::super) struct Grant {
    owner: Owner,
    reference: Reference,
    sender: Party,
    recipient: Party,
    policy: Arc<Policy>,
    expires: Instant,
    revoked: Cancellation,
}

impl Grant {
    pub(in crate::execution::agents::secrets) fn label(&self) -> &str {
        self.reference.label()
    }

    #[cfg(test)]
    fn selection(&self) -> Selection {
        Selection {
            owner: self.sender.scope.actor(),
            recipient: self.recipient.scope.actor(),
        }
    }

    fn live(&self) -> bool {
        !self.revoked.is_cancelled()
            && Instant::now() < self.expires
            && self.sender.work.live()
            && self.recipient.work.live()
    }

    // Run on the journal owner. Never read the journal while holding
    // the registry. Repeat the registration checks under the lock.
    fn current(&self, store: &Store, c: &Coordination) -> bool {
        self.live()
            && self.owner.current(store)
            && c.review_policy().as_ref() == Some(&self.policy)
            && self.sender.current(store, &self.policy)
            && self.recipient.current(store, &self.policy)
    }

    fn terminal<'s>(&self, state: &'s mut State) -> Option<&'s mut Terminal> {
        if !self.sender.registered(state) || !self.recipient.registered(state) {
            return None;
        }
        let terminal = state.terminal(self.owner)?;
        let label = self.reference.label();
        let creator = direct::Creator::from(self.sender.work.as_ref());
        (self.live()
            && terminal.grants.get(label) == Some(&creator)
            && !terminal.published.contains_key(label)
            && !terminal.offers.contains_key(label)
            && terminal.native.staged.is_none())
        .then_some(terminal)
    }

    pub(in super::super::super) fn sessions(&self) -> [SessionId; 2] {
        [
            self.sender.work.participant.session,
            self.recipient.work.participant.session,
        ]
    }

    pub(in super::super::super) fn installed(self: &Arc<Self>, state: &mut State) -> bool {
        self.terminal(state).is_some_and(|terminal| {
            #[cfg(test)]
            if terminal
                .native
                .shared
                .get(self.reference.label())
                .is_some_and(|current| Arc::ptr_eq(current, self))
            {
                return true;
            }
            terminal
                .native
                .using
                .as_ref()
                .is_some_and(|slot| slot.contains(self))
        })
    }

    pub(in super::super::super) fn permits(&self, g: &Generation, store: &Store) -> bool {
        if self.owner != g.owner || !Arc::ptr_eq(&self.recipient.work, &g.service.work) {
            return false;
        }
        if self.recipient.scope != g.scope || self.policy != g.policy {
            self.revoked.cancel();
            return false;
        }
        self.refresh(store, &g.service.coordination)
    }

    pub(in super::super::super) fn refresh(&self, store: &Store, c: &Coordination) -> bool {
        if self.current(store, c) {
            true
        } else {
            self.revoked.cancel();
            false
        }
    }

    // Keep watching both assignments even after the process has bound.
    pub(in super::super::super) async fn interrupted(&self) {
        tokio::select! {
            () = self.sender.work.stop.cancelled() => (),
            () = self.recipient.work.stop.cancelled() => (),
            () = self.revoked.cancelled() => (),
            () = tokio::time::sleep_until(self.expires.into()) => (),
        }
    }
}

impl Native {
    pub(in super::super::super) fn revoke_share(&mut self, key: &Reference) {
        if let Some(transfer) = &self.sending {
            transfer.revoke(key);
        }
        if let Some(slot) = &self.using {
            slot.revoke(key);
        }
        #[cfg(test)]
        if let Some(grant) = self.shared.remove(key.label()) {
            grant.revoked.cancel();
        }
    }
}

/// Private, move-only proposal. Approval must come from the foreground
/// terminal that requested this exact snapshot. There is no wire route.
#[cfg(test)]
pub(in super::super::super) struct Proposal {
    coordination: Weak<Coordination>,
    grant: Grant,
}

#[cfg(test)]
impl SecretConnection {
    pub(in super::super::super) fn propose_native_share(
        &self,
        sender: &Generation,
        recipient: &Generation,
        reference: Reference,
        deadline: Instant,
        foreground: &Cancellation,
    ) -> Option<Proposal> {
        let binding = self.attachment.as_ref()?;
        let owner = binding.owner;
        let pair = Selection {
            owner: sender.scope.actor(),
            recipient: recipient.scope.actor(),
        };
        if !binding.native
            || binding.ticket.is_some()
            || !pair.valid(owner.root)
            || pair.owner == pair.recipient
            || sender.policy != recipient.policy
            || !sender.scope.allows(SHARE)
            || !sender.scope.allows(RUN)
            || !recipient.scope.allows(RUN)
            || [sender, recipient].iter().any(|g| {
                g.owner != owner
                    || g.service.work.owner != Some(owner)
                    || !Arc::ptr_eq(&g.service.coordination, &binding.coordination)
            })
        {
            return None;
        }
        let (parent, child) = if pair.owner.session == owner.root {
            (&sender.service.work, &recipient.service.work)
        } else {
            (&recipient.service.work, &sender.service.work)
        };
        if parent.participant.session != owner.root
            || parent.branch != owner.branch
            || !Arc::ptr_eq(child.parent.as_ref()?, parent)
        {
            return None;
        }
        let grant = Grant {
            owner,
            reference,
            sender: Party::snapshot(sender),
            recipient: Party::snapshot(recipient),
            policy: sender.policy.clone(),
            expires: deadline.min(Instant::now() + pending::REVIEW_TIME),
            revoked: foreground.child_token(),
        };
        let mut state = binding.coordination.reviews.lock()?;
        let terminal = grant.terminal(&mut state)?;
        if terminal.pending.is_some()
            || terminal.native.busy()
            || terminal.native.shared.contains_key(grant.reference.label())
        {
            return None;
        }
        Some(Proposal {
            coordination: Arc::downgrade(&binding.coordination),
            grant,
        })
    }
}

#[cfg(test)]
impl Proposal {
    // Synthetic stand-in for one fresh, dedicated native approval.
    // Consent to a GitHub operation is never convertible to this type.
    pub(in super::super::super) async fn approve_for_test(
        self,
        shown: &Reference,
        selection: Selection,
    ) -> Option<()> {
        let grant = self.grant;
        if shown != &grant.reference || selection != grant.selection() {
            return None;
        }
        let c = self.coordination.upgrade()?;
        // Dropping a pending approval must revoke even if the journal
        // has already taken the job and will still install its result.
        let revoke = grant.revoked.clone().drop_guard();
        let journal = c.journal.clone();
        journal
            .call(move |store| Ok(grant.install(store, &c)))
            .await
            .ok()??;
        let _ = revoke.disarm();
        Some(())
    }
}

#[cfg(test)]
impl Grant {
    fn install(self, store: &Store, c: &Coordination) -> Option<()> {
        if !self.current(store, c) {
            return None;
        }
        let mut state = c.reviews.lock()?;
        let terminal = self.terminal(&mut state)?;
        if terminal.pending.is_some() || terminal.native.busy() {
            return None;
        }
        let std::collections::hash_map::Entry::Vacant(entry) = terminal
            .native
            .shared
            .entry(self.reference.label().to_owned())
        else {
            return None;
        };
        entry.insert(Arc::new(self));
        Some(())
    }
}

#[cfg(test)]
impl Generation {
    /// Only for stdin use. Require the same Arc again at process binding
    /// and completion. Neither a recipient nor this permit can clear.
    pub(in super::super::super) fn native_share(
        &self,
        store: &Store,
        reference: &Reference,
    ) -> Option<Arc<Grant>> {
        let c = &self.service.coordination;
        let grant = {
            let mut state = c.reviews.lock()?;
            state
                .terminal(self.owner)?
                .native
                .shared
                .get(reference.label())?
                .clone()
        };
        if grant.reference != *reference || !grant.permits(self, store) {
            return None;
        }
        let mut state = c.reviews.lock()?;
        grant.installed(&mut state).then_some(grant)
    }
}
