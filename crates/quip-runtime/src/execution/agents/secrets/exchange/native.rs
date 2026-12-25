//! A new batch is owned by the exact interactive connection. Registering
//! its filter precedes submission. Only a committed turn can use the values.
use super::*;
use quip_secrets::active::ProtectedBytes;
use quip_types::secret_use::{NativeBatch, Reference};
use std::collections::HashSet;

#[cfg(any(test, feature = "native-secrets"))]
pub(in super::super) mod family;

const MAX_PER_ATTACHMENT: usize = 4096;

#[derive(Default)]
pub(in super::super) struct Native {
    #[cfg(any(test, feature = "native-secrets"))]
    asked: HashSet<ToolInvocationId>,
    // IDs cannot be reused after clear, even on another turn.
    used: HashSet<CommandId>,
    labels: HashSet<String>,
    staged: Option<Arc<Ticket>>,
    #[cfg(any(test, feature = "native-secrets"))]
    pub(in crate::execution::agents::secrets) using: Option<family::use_once::Slot>,
    #[cfg(any(test, feature = "native-secrets"))]
    pub(in crate::execution::agents::secrets) sending: Option<Arc<family::handoff::Transfer>>,
    // A cancelled share stays spent until its creator clears the value.
    #[cfg(test)]
    shared: HashMap<String, Arc<family::Grant>>,
}

pub(super) struct Ticket {
    batch: Box<NativeBatch>,
    end: Instant,
    policy: Policy,
    chat_tools: Revision,
    coordination: std::sync::Weak<Coordination>,
}

impl Ticket {
    fn valid(&self, store: &Store) -> bool {
        let batch = &self.batch;
        Instant::now() < self.end
            && matches!(store.get_branch(batch.branch), Ok(branch)
                if branch.session_id == batch.root && branch.context_revision == batch.revision)
            && matches!(store.active_run(batch.root), Ok(None))
            && matches!(store.active_goal(batch.root), Ok(None))
            && store
                .queued_inputs(batch.root, batch.branch)
                .is_ok_and(|rows| rows.is_empty())
    }

    fn policy_matches(&self, store: &Store, coordination: &Coordination) -> bool {
        store
            .chat_tool_flags(self.batch.root)
            .is_ok_and(|flags| flags.revision == self.chat_tools)
            && coordination.review_policy().as_ref() == Some(&self.policy)
    }

    pub(super) fn current(self: &Arc<Self>, store: &Store, owner: Owner) -> bool {
        self.valid(store)
            && self.coordination.upgrade().is_some_and(|coordination| {
                self.policy_matches(store, &coordination)
                    && coordination.reviews.lock().is_some_and(|mut state| {
                        state
                            .terminal(owner)
                            .is_some_and(|terminal| self.installed(terminal, Instant::now()))
                    })
            })
    }

    fn installed(self: &Arc<Self>, terminal: &Terminal, now: Instant) -> bool {
        now < self.end
            && terminal
                .native
                .staged
                .as_ref()
                .is_some_and(|ticket| Arc::ptr_eq(self, ticket))
    }

    pub(super) fn accepts(&self, request: &CommandRequest) -> bool {
        self.batch.accepts(request)
    }

    pub(super) fn promote(
        self: &Arc<Self>,
        store: &Store,
        owner: Owner,
        now: impl FnOnce() -> Instant,
    ) -> Option<()> {
        let coordination = self.coordination.upgrade()?;
        // The committed turn changed the branch revision and is now active.
        // Recheck only the binding and policy, before taking the registry lock.
        if !owner.current(store) || !self.policy_matches(store, &coordination) {
            return None;
        }
        let mut state = coordination.reviews.lock()?;
        let terminal = state.terminal(owner)?;
        if !self.installed(terminal, now()) {
            return None;
        }
        let creator = direct::Creator::root(owner);
        for entry in &self.batch.entries {
            terminal
                .grants
                .insert(entry.reference.label().to_owned(), creator);
        }
        terminal.native.staged = None;
        Some(())
    }

    pub(super) fn retire(&self, owner: Owner) {
        if let Some(coordination) = self.coordination.upgrade() {
            coordination.reviews.retire(owner);
        }
    }
}

impl Native {
    pub(in crate::execution::agents::secrets) fn busy(&self) -> bool {
        #[cfg(any(test, feature = "native-secrets"))]
        return self.using.is_some() || self.sending.is_some();
        #[cfg(not(any(test, feature = "native-secrets")))]
        false
    }

    #[cfg(any(test, feature = "native-secrets"))]
    pub(in super::super) fn begin_ask(&mut self, id: ToolInvocationId) -> bool {
        self.staged.is_none() && self.asked.len() < MAX_PER_ATTACHMENT && self.asked.insert(id)
    }

    pub(in super::super) fn remember(&mut self, reference: &Reference) -> bool {
        self.labels.insert(reference.label().to_owned())
    }
}

impl SecretConnection {
    pub(super) async fn stage(&mut self, batch: Box<NativeBatch>) -> Option<Reply> {
        let binding = self.attachment.as_mut()?;
        let owner = binding.owner;
        if !NATIVE_ENABLED
            || !batch.valid()
            || batch.attachment != owner.attachment
            || batch.root != owner.root
            || batch.branch != owner.branch
            || (binding.attempted && !binding.native)
            || binding.ticket.is_some()
        {
            return None;
        }
        binding.attempted = true;
        binding.native = true;
        let coordination = binding.coordination.clone();
        let journal = coordination.journal.clone();
        let policy = coordination.review_policy()?;
        let end = Instant::now() + Duration::from_secs(10);
        let ticket = journal
            .call(move |store| {
                let ticket = Arc::new(Ticket {
                    batch,
                    coordination: Arc::downgrade(&coordination),
                    policy,
                    chat_tools: store.chat_tool_flags(owner.root)?.revision,
                    end,
                });
                if !owner.current(store) || !ticket.valid(store) {
                    return Ok(None);
                }
                Ok(coordination.reviews.lock().and_then(|mut state| {
                    let terminal = state.terminal(owner)?;
                    let native = &mut terminal.native;
                    let batch = &ticket.batch;
                    if terminal.pending.is_some()
                        || native.busy()
                        || native.staged.is_some()
                        || native.used.len() >= MAX_PER_ATTACHMENT
                        || !native.used.insert(batch.batch)
                        || batch
                            .entries
                            .iter()
                            .any(|e| native.labels.contains(e.reference.label()))
                    {
                        return None;
                    }
                    Some(ticket)
                }))
            })
            .await
            .ok()??;
        let reply = Reply::ReceiveNative {
            batch: ticket.batch.clone(),
        };
        binding.ticket = Some(ticket);
        Some(reply)
    }

    pub(crate) async fn stage_values(
        &self,
        batch: &NativeBatch,
        values: Vec<ProtectedBytes>,
    ) -> Option<()> {
        let binding = self.attachment.as_ref()?;
        let ticket = binding.ticket.clone()?;
        if !NATIVE_ENABLED || ticket.batch.as_ref() != batch || values.len() != batch.entries.len()
        {
            return None;
        }
        let owner = binding.owner;
        let coordination = binding.coordination.clone();
        let journal = coordination.journal.clone();
        journal
            .call(move |store| {
                if !owner.current(store)
                    || !ticket.valid(store)
                    || !ticket.policy_matches(store, &coordination)
                {
                    return Ok(None);
                }
                Ok(coordination.reviews.lock().and_then(|mut state| {
                    let terminal = state.terminal(owner)?;
                    if terminal.native.busy() || terminal.native.staged.is_some() {
                        return None;
                    }
                    let mut items = Vec::with_capacity(values.len());
                    for (entry, value) in ticket.batch.entries.iter().zip(values) {
                        if entry.length as usize != value.len()
                            || !terminal.native.remember(&entry.reference)
                        {
                            return None;
                        }
                        items.push((entry.reference.clone(), value));
                    }
                    terminal.vault.insert_batch(items).ok()?;
                    terminal.native.staged = Some(ticket);
                    Some(())
                }))
            })
            .await
            .ok()?
    }
}

impl SecretConnection {
    /// Only this envelope can arm a native turn. A stale batch must
    /// never fall through to ordinary command handling.
    pub(crate) fn native_start(
        &mut self,
        daemon: Option<CommandId>,
        bound: Option<ReviewRoot>,
        action: &mut ClientAction,
    ) -> Option<Box<ReviewStart>> {
        let ClientAction::SecretReview(exchange) = action else {
            return None;
        };
        let Exchange::SubmitNative {
            attachment,
            batch,
            text,
        } = exchange.as_mut()
        else {
            return None;
        };
        let binding = self.attachment.as_mut()?;
        let ticket = binding.ticket.take()?;
        let owner = binding.owner;
        if !NATIVE_ENABLED
            || daemon != Some(binding.daemon)
            || !owner.matches(bound?)
            || *attachment != owner.attachment
            || *batch != ticket.batch.batch
            || !binding
                .coordination
                .reviews
                .lock()?
                .terminal(owner)
                .is_some_and(|terminal| ticket.installed(terminal, Instant::now()))
        {
            return None;
        }
        let request = ticket.batch.request(std::mem::take(text))?;
        let start = ReviewStart {
            coordination: Arc::downgrade(&binding.coordination),
            owner,
            command: request.id,
            run: ticket.batch.run,
            prompt: ticket.batch.prompt,
            phase: StartPhase::Staged(ticket),
        };
        *action = ClientAction::StartTurn(Box::new(request));
        Some(Box::new(start))
    }
}

impl SecretConnection {
    pub(crate) fn staged_deadline(&self) -> Option<Instant> {
        Some(self.attachment.as_ref()?.ticket.as_ref()?.end)
    }
}
