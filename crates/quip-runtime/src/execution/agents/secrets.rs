//! Volatile authorizations for terminal-local operations. The journal
//! attests to a live assignment. A journal entry never creates a grant.
use super::*;
use quip_agent::executor::{
    Ceiling, FreshCall, SecretGeneration, SecretResult, SecretService, SecretSnapshot,
};
use quip_agent::redact::SecretRedactor;
use quip_store::{SecretFacts, SecretInvocation, SecretParticipant, SecretScope};
use quip_types::secret_use::{Call, Exchange, Operation, Reply, Review, ReviewPurpose, Status};
use std::{
    future::Future,
    pin::Pin,
    sync::{Mutex as Lock, MutexGuard, Weak},
    time::{Duration, Instant},
};

mod direct;
mod exchange;
mod pending;
mod publication;
#[cfg(test)]
mod tests;

pub(crate) use exchange::{ReviewRoot, ReviewStart, SecretConnection};
use pending::{Offer, Pending};

#[derive(Default)]
pub(super) struct Registry(Lock<State>);

#[derive(Default)]
struct State {
    registrations: HashMap<CommandId, exchange::pair::Reservation>,
    work: HashMap<SessionId, Arc<Work>>,
    terminals: HashMap<SessionId, Terminal>,
    // These survive terminal retirement but never keep a reader alive.
    readers: Vec<(SessionId, Weak<SecretRedactor>)>,
}

struct Work {
    // A child may inherit review eligibility, never a native prompt.
    native: bool,
    owner: Option<Owner>,
    prompt: Option<NodeId>,
    participant: SecretParticipant,
    root: SessionId,
    branch: BranchId,
    parent: Option<Arc<Work>>,
    assignment: EventSequence,
    children: Lock<HashMap<SessionId, EventSequence>>,
    stop: Cancellation,
}

impl Work {
    fn live(&self) -> bool {
        !self.stop.is_cancelled() && self.parent.as_ref().is_none_or(|p| p.live())
    }

    fn eligible(&self, store: &Store, policy: &Policy) -> bool {
        self.live()
            && store
                .secret_scope(self.participant, &policy.tools)
                .is_ok_and(|scope| {
                    if self.prompt.is_none() || self.prompt != scope.root_input() {
                        // A later user message can keep the same run lease.
                        // Only revoke the review, never the chat itself.
                        self.stop.cancel();
                        return false;
                    }
                    let actor = scope.actor();
                    actor.root == self.root
                        && actor.branch == self.branch
                        && actor.assignment == self.assignment
                        && actor.parent == self.parent.as_ref().map(|p| p.participant.session)
                })
            && self
                .parent
                .as_ref()
                .is_none_or(|p| p.eligible(store, policy))
    }
}

/// Only a new assignment created by this precise interactive parent
/// can inherit its eligibility. Replays and later turns cannot adopt it.
pub(super) struct Spawner(Arc<Work>);

impl Spawner {
    pub(super) fn record(self, child: &AgentRecord) {
        if self.0.live()
            && child.parent_id == self.0.participant.session
            && child.root_id == self.0.root
            && child.parent_goal.is_none()
            && child.permissions == AgentPermissions::FULL
            && child.assignment_event != 0
            && let Ok(mut children) = self.0.children.lock()
            && children.len() < 256
        {
            children.insert(child.id, child.assignment_event);
        }
    }
}

struct Terminal {
    // A tool, memory reviewer or child can receive the live filter without
    // acquiring a right to use a reference. Retiring the attachment wipes
    // its values, even when an executor still holds that filter.
    vault: quip_secrets::active::Vault<quip_types::secret_use::Reference>,
    grants: HashMap<String, direct::Creator>,
    native: exchange::native::Native,
    owner: Owner,
    pending: Option<Pending>,
    published: HashMap<String, Option<Arc<publication::Publication>>>,
    // A retired offer cannot be interpreted as a new selection.
    offers: HashMap<String, Offer>,
    changed: tokio::sync::watch::Sender<()>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Owner {
    attachment: CommandId,
    root: SessionId,
    branch: BranchId,
    metadata: Revision,
    environment: Revision,
}

impl Owner {
    fn current(self, store: &Store) -> bool {
        store.get_session(self.root).is_ok_and(|session| {
            session.parent_id.is_none()
                && session.root_id == self.root
                && session.active_branch == self.branch
                && session.metadata_revision == self.metadata
                && session.environment_revision() == self.environment
                && !session.archived
        })
    }
}

impl Registry {
    fn lock(&self) -> Option<MutexGuard<'_, State>> {
        self.0.lock().ok()
    }

    fn retire(&self, owner: Owner) {
        if let Some(mut state) = self.lock() {
            state.retire_owner(owner);
        }
    }
}

impl State {
    fn prune_readers(&mut self) {
        self.readers
            .retain(|(_, reader)| reader.strong_count() != 0);
    }

    fn retire_owner(&mut self, owner: Owner) {
        if self.terminal(owner).is_some() {
            self.retire(owner.root);
        }
    }

    // Cancel only review eligibility. Ordinary generation and any
    // already-started operation retain their own cancellation semantics.
    fn retire(&mut self, root: SessionId) {
        if let Some(previous) = self.terminals.remove(&root) {
            self.work.retain(|_, work| {
                if work.owner == Some(previous.owner) {
                    work.stop.cancel();
                    return false;
                }
                true
            });
        }
    }

    // Called while the old registration is still in the map. Invalidate
    // exactly this work and its descendants before a replacement can
    // publish anything, even when it has the very same lease.
    fn retire_work(&mut self, old: &Arc<Work>) {
        let mut terminal = self
            .terminals
            .get_mut(&old.root)
            .filter(|t| Some(t.owner) == old.owner);
        self.work.retain(|_, current| {
            let mut cursor = Some(&*current);
            while let Some(work) = cursor {
                if Arc::ptr_eq(work, old) {
                    current.stop.cancel();
                    if current.parent.is_some()
                        && let Some(terminal) = terminal.as_deref_mut()
                    {
                        terminal.retire_child(current);
                    }
                    return false;
                }
                cursor = work.parent.as_ref();
            }
            true
        });
        if old.parent.is_none()
            && let Some(terminal) = terminal
        {
            terminal.vault.clear_retired();
        }
    }

    // Keep the registration check and any use or publication of a
    // native value under one lock. The preceding journal check alone
    // cannot exclude a replacement between the check and insertion.
    fn direct_terminal(&mut self, g: &Generation) -> Option<&mut Terminal> {
        let work = &g.service.work;
        if !work.live()
            || work.owner != Some(g.owner)
            || !Arc::ptr_eq(work, self.work.get(&work.participant.session)?)
        {
            return None;
        }
        self.terminal(g.owner)
    }

    fn terminal(&mut self, owner: Owner) -> Option<&mut Terminal> {
        self.terminals
            .get_mut(&owner.root)
            .filter(|t| t.owner == owner)
    }
}

pub(in crate::execution) struct Registration(Service);

impl MailViews {
    /// Writes to a saved chat can arrive on any connection, including a
    /// sibling of the socket that owns a review. Route by the actual chat
    /// root, even for an idle descendant without an executor. Never consult
    /// another chat's values, or grant a caller the ability to use them.
    pub(crate) async fn input_filter(
        &self,
        session: Option<SessionId>,
    ) -> std::result::Result<
        quip_secrets::active::Filter<quip_types::secret_use::Reference>,
        ProtocolError,
    > {
        let unavailable = || protocol(ErrorCode::Busy, "Chat input protection is unavailable.");
        let id = {
            let state = self.0.reviews.lock().ok_or_else(unavailable)?;
            if state.terminals.is_empty() {
                return Ok(Default::default());
            }
            let Some(id) = session else {
                // Multipart text uploads have no chat ID. If no chat was
                // bound, do not persist unscoped text beside active values.
                if state
                    .terminals
                    .values()
                    .any(|t| !t.vault.filter().is_empty())
                {
                    return Err(protocol(
                        ErrorCode::InvalidRequest,
                        "Bind the chat before uploading text while a secret is active.",
                    ));
                }
                return Ok(Default::default());
            };
            if let Some(terminal) = state.terminals.get(&id) {
                return Ok(terminal.vault.filter());
            }
            id
        };
        let root = self
            .0
            .journal
            .call(move |store| store.get_session(id).map(|session| session.root_id))
            .await
            .map_err(store_error)?;
        let state = self.0.reviews.lock().ok_or_else(unavailable)?;
        Ok(state
            .terminals
            .get(&root)
            .map(|t| t.vault.filter())
            .unwrap_or_default())
    }
}

impl Coordination {
    /// Selecting the filter and reserving this root must be atomic with
    /// installing a terminal. A reader keeps its original filter, even
    /// across disconnection. The last clone of its redactor releases it.
    pub(in crate::execution) fn reader_secrets(
        &self,
        root: SessionId,
        redactor: SecretRedactor,
    ) -> std::result::Result<Arc<SecretRedactor>, ProtocolError> {
        let mut state = self
            .reviews
            .lock()
            .ok_or_else(|| protocol(ErrorCode::Busy, "Chat output protection is unavailable."))?;
        let reader = Arc::new(match state.terminals.get(&root) {
            Some(terminal) => redactor.with_active(terminal.vault.filter()),
            None => redactor,
        });
        state.prune_readers();
        state.readers.push((root, Arc::downgrade(&reader)));
        Ok(reader)
    }

    #[cfg(test)]
    pub(in crate::execution) fn active_filter(
        &self,
        root: SessionId,
    ) -> quip_secrets::active::Filter<quip_types::secret_use::Reference> {
        self.reviews
            .lock()
            .and_then(|state| state.terminals.get(&root).map(|t| t.vault.filter()))
            .unwrap_or_default()
    }

    pub(super) fn secret_spawner(&self, actor: AgentActor) -> Option<Spawner> {
        let AgentActor::Session { id, lease } = actor else {
            return None;
        };
        let state = self.reviews.lock()?;
        let work = state.work.get(&id)?;
        // Only a promoted root can nominate an installed handoff peer.
        ((work.native || cfg!(test)) && work.live() && work.participant.lease == lease)
            .then(|| Spawner(work.clone()))
    }

    pub(in crate::execution) fn register_work(
        self: &Arc<Self>,
        run: &Run,
        child: Option<&AgentRecord>,
        start: Option<ReviewStart>,
        stop: &Cancellation,
    ) -> Registration {
        let root = child.map_or(run.session_id, |c| c.root_id);
        let mut state = self.reviews.lock();
        let parent = child.and_then(|c| {
            let work = state.as_ref()?.work.get(&c.parent_id)?;
            (work.live()
                && c.id == run.session_id
                && c.root_id == work.root
                && work.children.lock().ok()?.remove(&c.id) == Some(c.assignment_event)
                && c.branch_id == run.branch_id
                && c.parent_goal.is_none()
                && c.permissions == AgentPermissions::FULL
                && c.state == AgentState::Running
                && run.epoch == 1
                && run.state == RunState::Running
                && !run.pause_requested)
                .then(|| work.clone())
        });
        let prompt = start
            .as_ref()
            .map(|s| s.prompt)
            .or_else(|| parent.as_ref().and_then(|w| w.prompt));
        let authority = match (child, start) {
            (None, Some(start)) => start.applied(run, self),
            (Some(_), None) => parent
                .as_ref()
                .and_then(|work| work.owner)
                .map(|o| (o, false)),
            _ => None,
        };
        let owner = authority.map(|(owner, _)| owner);
        let work = Arc::new(Work {
            native: authority.is_some_and(|(_, native)| native),
            owner,
            prompt,
            participant: SecretParticipant {
                session: run.session_id,
                lease: run.lease(),
            },
            root,
            branch: run.branch_id,
            parent,
            assignment: child.map_or(0, |c| c.assignment_event),
            children: Lock::default(),
            stop: stop.child_token(),
        });
        if let Some(state) = &mut state
            && owner.is_some_and(|o| state.terminal(o).is_some())
        {
            if let Some(old) = state.work.get(&run.session_id).cloned() {
                state.retire_work(&old);
            }
            state.work.insert(run.session_id, work.clone());
            if let Some(terminal) = state.terminals.get(&root) {
                terminal.changed.send_replace(());
            }
        } else {
            work.stop.cancel();
        }
        Registration(Service {
            coordination: self.clone(),
            work,
        })
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let Service { coordination, work } = &self.0;
        work.stop.cancel();
        if let Some(mut state) = coordination.reviews.lock() {
            let id = work.participant.session;
            if state.work.get(&id).is_some_and(|w| Arc::ptr_eq(work, w)) {
                state.retire_work(work);
                if let Some(terminal) = state.terminals.get(&work.root) {
                    terminal.changed.send_replace(());
                }
            }
        }
    }
}

impl Registration {
    pub(super) fn service(&self) -> Service {
        self.0.clone()
    }
}

#[derive(Clone)]
pub(super) struct Service {
    coordination: Arc<Coordination>,
    work: Arc<Work>,
}

impl Service {
    fn owner(&self) -> Option<Owner> {
        let state = self.coordination.reviews.lock()?;
        let owner = state.terminals.get(&self.work.root)?.owner;
        let root = self.work.parent.as_ref().unwrap_or(&self.work);
        (self.work.owner == Some(owner)
            && (cfg!(test) || root.native)
            && Arc::ptr_eq(&self.work, state.work.get(&self.work.participant.session)?)
            && self.work.live()
            && (self.work.participant.session != owner.root || self.work.branch == owner.branch))
            .then_some(owner)
    }

    pub(super) fn available(&self) -> bool {
        self.owner().is_some() && self.coordination.review_policy().is_some()
    }
}

// A complete file snapshot, including its physical identity, catches
// restore-after-edit even when the permissions end up exactly as before.
#[derive(PartialEq, Eq)]
struct Policy {
    saved: Option<(
        crate::settings::filesystem::FileKey,
        crate::settings::SettingsStamp,
        u64,
    )>,
    generation: Option<u64>,
    tools: ToolSettings,
}

impl Coordination {
    fn review_policy(&self) -> Option<Policy> {
        let generation = self
            .live_settings
            .as_ref()
            .map(|live| live.current().generation);
        let (saved, tools) = if let Some(store) = &self.saved_settings {
            let epoch = store.review_epoch();
            let (key, snapshot) = store.load_with_key().ok()?;
            if snapshot.settings.agents.permissions != AgentPermissions::FULL
                || self.ceiling() != Ceiling::Ready(AgentPermissions::FULL)
                || store.file_key() != Some(key)
                || epoch != store.review_epoch()
            {
                return None;
            }
            (
                Some((key, snapshot.stamp.clone(), epoch)),
                snapshot.settings.tools.clone(),
            )
        } else {
            if self.initial_settings.permissions != AgentPermissions::FULL {
                return None;
            }
            (None, self.initial_tools.clone())
        };
        Some(Policy {
            saved,
            generation,
            tools,
        })
    }
}

struct Generation {
    service: Service,
    owner: Owner,
    scope: SecretScope,
    policy: Arc<Policy>,
}

impl Service {
    async fn capture(&self, caller: SecretParticipant, branch: BranchId) -> Option<Generation> {
        if caller != self.work.participant || branch != self.work.branch {
            return None;
        }
        let owner = self.owner()?;
        let service = self.clone();
        self.coordination
            .journal
            .call(move |store| {
                let Some(policy) = service.coordination.review_policy() else {
                    return Ok(None);
                };
                let scope = store.secret_scope(caller, &policy.tools)?;
                Ok((scope.root() == owner.root
                    && scope.branch_id() == branch
                    && service.work.eligible(store, &policy)
                    && owner.current(store)
                    && service.owner() == Some(owner))
                .then(|| Generation {
                    service,
                    owner,
                    scope,
                    policy: Arc::new(policy),
                }))
            })
            .await
            .ok()?
    }
}

impl SecretService for Service {
    fn native_only(&self) -> bool {
        // A child can share the scope but cannot initiate private input.
        cfg!(not(test)) || self.work.parent.as_ref().unwrap_or(&self.work).native
    }

    fn snapshot(&self, caller: SecretParticipant, branch: BranchId) -> SecretSnapshot<'_> {
        Box::pin(async move {
            Some(Box::new(self.capture(caller, branch).await?) as Box<dyn SecretGeneration>)
        })
    }
}

impl SecretGeneration for Generation {
    #[cfg(any(test, feature = "native-secrets"))]
    fn accepts_ask(&self) -> bool {
        let Service { coordination, work } = &self.service;
        let actor = self.scope.actor();
        work.native
            && self.scope.allows(quip_types::secret_use::ASK)
            && self.scope.caller() == work.participant
            && self.scope.root_input() == work.prompt
            && actor.valid()
            && actor.session == self.owner.root
            && actor.root == self.owner.root
            && actor.branch == self.owner.branch
            && work.owner == Some(self.owner)
            && coordination.reviews.lock().is_some_and(|mut state| {
                state
                    .work
                    .get(&actor.session)
                    .is_some_and(|w| Arc::ptr_eq(w, work))
                    && state.terminal(self.owner).is_some()
                    && work.live()
            })
    }

    fn dispatch(
        self: Box<Self>,
        proof: FreshCall,
        cancellation: Cancellation,
    ) -> Pin<Box<dyn Future<Output = SecretResult> + Send>> {
        Box::pin(async move {
            let (branch, node) = proof.origin();
            let invocation = proof.invocation(None);
            if invocation.caller != self.scope.caller()
                || branch != self.scope.branch_id()
                || self.service.owner() != Some(self.owner)
                || (!cfg!(test)
                    && !matches!(
                        invocation.call,
                        Call::Ask
                            | Call::Capture(_)
                            | Call::Run(_)
                            | Call::Clear(_)
                            | Call::Handoff(_)
                    ))
            {
                return SecretResult::Withdrawn;
            }
            if matches!(
                invocation.call,
                Call::Capture(_) | Call::Run(_) | Call::Clear(_)
            ) {
                return self.direct(proof, cancellation).await;
            }
            let proposal = pending::Proposal {
                node,
                invocation: invocation.invocation,
                call_id: invocation.call_id.to_owned(),
                call: invocation.call.clone(),
            };
            if matches!(proposal.call, Call::Handoff(_)) {
                #[cfg(any(test, feature = "native-secrets"))]
                return self.handoff(proposal, cancellation).await;
                #[cfg(not(any(test, feature = "native-secrets")))]
                return SecretResult::Withdrawn;
            }
            if matches!(proposal.call, Call::Wait(_)) {
                self.observe(proposal, cancellation).await
            } else {
                self.review(proposal, cancellation).await
            }
        })
    }
}
