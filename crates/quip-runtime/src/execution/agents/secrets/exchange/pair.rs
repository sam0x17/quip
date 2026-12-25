//! A fresh registration links two independent, server-witnessed binds.
//! Only the primary socket owns the registration guard. Registry rows contain data only.
use super::*;

const MAX_REGISTRATIONS: usize = 64;
const REDEEM_WITHIN: Duration = Duration::from_secs(10);

pub(super) struct Peer {
    connection: CommandId,
    identity: ProcessIdentity,
}

pub(in super::super) struct Reservation {
    source: Peer,
    daemon: CommandId,
    owner: Owner,
    revision: Revision,
    pub(in super::super) expires: Instant,
}

pub(super) struct Primary {
    coordination: Arc<Coordination>,
    registration: CommandId,
    owner: Owner,
}

impl Drop for Primary {
    fn drop(&mut self) {
        if let Some(mut state) = self.coordination.reviews.lock() {
            if state
                .registrations
                .get(&self.registration)
                .is_some_and(|r| r.owner == self.owner)
            {
                state.registrations.remove(&self.registration);
            }
            // Redemption removes the registration and installs exactly this
            // owner under the same lock. A replacement attachment is safe.
            state.retire_owner(self.owner);
        }
    }
}

impl ReviewRoot {
    fn context(self, store: &Store) -> Option<Revision> {
        if Self::new(&store.get_session(self.session).ok()?) != Some(self) {
            return None;
        }
        let branch = store.get_branch(self.branch).ok()?;
        (branch.session_id == self.session).then_some(branch.context_revision)
    }
}

impl SecretConnection {
    /// The server supplies this witness once per eligible durable bind.
    /// No request field can supply or refresh a peer identity.
    pub(crate) fn set_peer(&mut self, peer: ProcessIdentity) {
        if !NATIVE_ENABLED
            || self.peer.is_some()
            || self.primary.is_some()
            || self.attachment.is_some()
            || peer.pid == 0
            || peer.start_identity.is_empty()
            || peer.boot_identity.is_empty()
        {
            self.reset();
            return;
        }
        self.peer = Some(Peer {
            connection: CommandId::new(),
            identity: peer,
        });
    }

    pub(super) async fn register(
        &mut self,
        coordination: Arc<Coordination>,
        daemon: CommandId,
        bound: ReviewRoot,
        revision: Revision,
    ) -> Option<Reply> {
        // Spend this socket's one binding, including on denial.
        let source = self.peer.take()?;
        let registration = CommandId::new();
        let expires = Instant::now() + REDEEM_WITHIN;
        let journal = coordination.journal.clone();
        let primary = journal
            .call(move |store| {
                if bound.context(store) != Some(revision) || coordination.review_policy().is_none()
                {
                    return Ok(None);
                }
                // Allocate the secondary identity now but reveal it only to a
                // successful claimant. No grants or terminal exist at this point.
                let owner = Owner {
                    attachment: CommandId::new(),
                    root: bound.session,
                    branch: bound.branch,
                    metadata: bound.revision,
                    environment: bound.environment,
                };
                {
                    let Some(mut state) = coordination.reviews.lock() else {
                        return Ok(None);
                    };
                    let now = Instant::now();
                    state.registrations.retain(|_, r| r.expires > now);
                    if expires <= now || state.registrations.len() >= MAX_REGISTRATIONS {
                        return Ok(None);
                    }
                    let std::collections::hash_map::Entry::Vacant(slot) =
                        state.registrations.entry(registration)
                    else {
                        return Ok(None);
                    };
                    slot.insert(Reservation {
                        source,
                        daemon,
                        owner,
                        revision,
                        expires,
                    });
                }
                // A dropped journal reply must also retire the registration.
                Ok(Some(Primary {
                    coordination,
                    registration,
                    owner,
                }))
            })
            .await
            .ok()??;
        self.primary = Some(primary);
        Some(Reply::Registered {
            daemon,
            registration,
        })
    }

    pub(super) async fn attach(
        &mut self,
        coordination: Arc<Coordination>,
        daemon: CommandId,
        bound: ReviewRoot,
        registration: CommandId,
    ) -> Option<Reply> {
        let peer = self.peer.take()?;
        let journal = coordination.journal.clone();
        let binding = journal
            .call(move |store| {
                let revision = bound.context(store);
                // A detached job may outlive its daemon. Its running row
                // covers the entire raw spool, including restart recovery.
                // The journal serializes this check with job admission.
                let eligible = coordination.review_policy().is_some()
                    && matches!(store.has_running_jobs_for_root(bound.session), Ok(false));
                let owner = {
                    let Some(mut state) = coordination.reviews.lock() else {
                        return Ok(None);
                    };
                    // An attempted redemption consumes the ID, including a
                    // mismatch. Do not release the lock before installing the
                    // terminal, or a concurrent primary loss could strand it.
                    let Some(reservation) = state.registrations.remove(&registration) else {
                        return Ok(None);
                    };
                    let owner = reservation.owner;
                    if !eligible
                        || reservation.expires <= Instant::now()
                        || reservation.daemon != daemon
                        || reservation.source.connection == peer.connection
                        || reservation.source.identity != peer.identity
                        || !owner.matches(bound)
                        || revision != Some(reservation.revision)
                    {
                        return Ok(None);
                    }
                    // A still-running reader could otherwise keep an empty
                    // or retired filter. This also fences a job handoff
                    // before its durable row has been created.
                    state.prune_readers();
                    if state.readers.iter().any(|(root, _)| *root == owner.root) {
                        return Ok(None);
                    }
                    if state
                        .terminals
                        .get(&owner.root)
                        .is_some_and(|t| t.owner.matches(bound))
                    {
                        return Ok(None);
                    }
                    state.retire(owner.root);
                    state.terminals.insert(
                        owner.root,
                        Terminal {
                            vault: Default::default(),
                            grants: HashMap::new(),
                            native: Default::default(),
                            owner,
                            pending: None,
                            published: HashMap::new(),
                            offers: HashMap::new(),
                            changed: tokio::sync::watch::channel(()).0,
                        },
                    );
                    owner
                };
                Ok(Some(Attachment {
                    coordination,
                    daemon,
                    owner,
                    attempted: false,
                    ticket: None,
                    native: false,
                }))
            })
            .await
            .ok()??;
        // Primary loss can race delivery of the journal reply.
        if !binding.live() {
            return None;
        }
        let attachment = binding.owner.attachment;
        self.attachment = Some(binding);
        Some(Reply::Attached { daemon, attachment })
    }
}
