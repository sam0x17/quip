//! A public label identifies a terminal choice, never the caller's right
//! to use it. Pin the original registrations through the first proposal.
use super::*;
use quip_types::secret_use::{Actor, REQUEST, Reference, SHARE, Selection};

struct Endpoint {
    work: Arc<Work>,
    scope: SecretScope,
}

impl Endpoint {
    fn capture(
        store: &Store,
        policy: &Policy,
        work: Arc<Work>,
        expected: Actor,
        tool: &str,
    ) -> Option<Self> {
        let scope = store.secret_scope(work.participant, &policy.tools).ok()?;
        (scope.actor() == expected && scope.allows(tool) && work.eligible(store, policy))
            .then_some(Self { work, scope })
    }

    fn unchanged(&self, store: &Store, policy: &Policy) -> bool {
        self.work.live()
            && store
                .secret_scope(self.work.participant, &policy.tools)
                .is_ok_and(|now| now == self.scope)
    }
}

pub(super) struct Publication {
    sender: Endpoint,
    recipient: Option<Endpoint>,
    policy: Policy,
    pub(super) expires: Instant,
}

impl Publication {
    pub(super) fn sender_scope(&self) -> &SecretScope {
        &self.sender.scope
    }

    pub(super) fn selection(&self) -> Selection {
        let owner = self.sender.scope.actor();
        Selection {
            owner,
            recipient: self.recipient.as_ref().map_or(owner, |r| r.scope.actor()),
        }
    }

    pub(super) fn registered(&self, state: &State) -> bool {
        std::iter::once(&self.sender)
            .chain(&self.recipient)
            .all(|endpoint| {
                state
                    .work
                    .get(&endpoint.work.participant.session)
                    .is_some_and(|work| Arc::ptr_eq(work, &endpoint.work))
            })
    }

    pub(super) fn current(
        &self,
        store: &Store,
        policy: &Policy,
        scopes: &mut HashMap<SessionId, Option<SecretScope>>,
    ) -> bool {
        self.live()
            && self.policy == *policy
            && std::iter::once(&self.sender)
                .chain(&self.recipient)
                .all(|endpoint| {
                    let participant = endpoint.work.participant;
                    let saved = scopes
                        .entry(participant.session)
                        .or_insert_with(|| store.secret_scope(participant, &policy.tools).ok());
                    saved.as_ref() == Some(&endpoint.scope)
                })
    }

    pub(super) fn live(&self) -> bool {
        self.sender.work.live()
            && self.recipient.as_ref().is_none_or(|r| r.work.live())
            && Instant::now() < self.expires
    }

    pub(super) fn matches(
        &self,
        store: &Store,
        policy: &Policy,
        sender: &Arc<Work>,
        recipient: Option<&Arc<Work>>,
    ) -> bool {
        self.live()
            && self.policy == *policy
            && Arc::ptr_eq(&self.sender.work, sender)
            && self.sender.unchanged(store, policy)
            && match (&self.recipient, recipient) {
                (None, None) => true,
                (Some(expected), Some(actual)) => {
                    Arc::ptr_eq(&expected.work, actual) && expected.unchanged(store, policy)
                }
                _ => false,
            }
    }
}

impl Coordination {
    pub(super) fn publish(
        &self,
        store: &Store,
        owner: Owner,
        selection: Selection,
        references: Vec<Reference>,
    ) -> Option<Reply> {
        use quip_types::secret_use::MAX_REFERENCES;
        if !selection.valid(owner.root) || !(1..=MAX_REFERENCES).contains(&references.len()) {
            return None;
        }
        let mut unique = std::collections::HashSet::new();
        if !references.iter().all(|r| unique.insert(r.label())) {
            return None;
        }
        let transfer = selection.owner != selection.recipient;
        let (sender, recipient) = {
            let state = self.reviews.lock()?;
            let lookup = |a: Actor| state.work.get(&a.session).cloned();
            (lookup(selection.owner)?, lookup(selection.recipient)?)
        };
        let policy = self.review_policy()?;
        let sender = Endpoint::capture(
            store,
            &policy,
            sender,
            selection.owner,
            if transfer { SHARE } else { REQUEST },
        )?;
        let recipient = if transfer {
            let recipient =
                Endpoint::capture(store, &policy, recipient, selection.recipient, REQUEST)?;
            let (parent, child) = if selection.owner.parent == Some(selection.recipient.session) {
                (&recipient.work, &sender.work)
            } else {
                (&sender.work, &recipient.work)
            };
            if !Arc::ptr_eq(child.parent.as_ref()?, parent) {
                return None;
            }
            Some(recipient)
        } else {
            None
        };
        let publication = Arc::new(Publication {
            sender,
            recipient,
            policy,
            expires: Instant::now() + pending::REVIEW_TIME,
        });
        // The journal owner serializes the reads above. Recheck the live
        // registrations after releasing the registry for those reads.
        let mut state = self.reviews.lock()?;
        if !publication.registered(&state) {
            return None;
        }
        let terminal = state.terminal(owner)?;
        terminal.sweep();
        if terminal.pending.is_some()
            || terminal.native.busy()
            || !publication.live()
            || terminal.published.values().flatten().count()
                + terminal
                    .offers
                    .values()
                    .filter(|o| o.active.is_some())
                    .count()
                + references.len()
                > MAX_REFERENCES
            || terminal.published.len() + references.len() > 256
            || references
                .iter()
                .any(|r| terminal.published.contains_key(r.label()))
        {
            return None;
        }
        for reference in references {
            terminal
                .published
                .insert(reference.label().to_owned(), Some(publication.clone()));
        }
        terminal.changed.send_replace(());
        Some(Reply::Published)
    }
}
