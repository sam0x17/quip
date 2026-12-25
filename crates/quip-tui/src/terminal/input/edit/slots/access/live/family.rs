//! Local reservation and publication share no authority with the label.
//! A publication has just one key, two fixed actors and two separate
//! approval boundaries on the same attachment.
use super::*;
use quip_types::RunId;

pub(crate) struct Reservation {
    draft: Slots,
    keys: Vec<SlotKey>,
    end: Instant,
}

impl Reservation {
    pub(crate) fn take(
        field: &mut Field,
        editor: &Editor,
        expected: &Candidate,
    ) -> Result<Self, Rejected> {
        if field.choices(editor).as_slice() != std::slice::from_ref(expected) {
            return Err(Rejected);
        }
        let (draft, keys) = std::mem::take(field).submit(editor)?;
        let [key] = keys.as_slice() else {
            return Err(Rejected);
        };
        let end = draft.next_expiry().ok_or(Rejected)?;
        if draft.draft_id(key, expected.label(), now()).is_none()
            || !draft.entries[key.index]
                .as_ref()
                .is_some_and(|s| github::token(s.value.as_bytes()))
        {
            return Err(Rejected);
        }
        Ok(Self { draft, keys, end })
    }

    pub(crate) fn expiry(&self) -> Instant {
        self.end
    }
}

pub(super) struct Published {
    key: SlotKey,
    actors: Selection,
}

impl ReviewClient {
    pub(crate) async fn resolve(
        mut self,
        parent: Actor,
        child: SessionId,
        assignment: u64,
        run: RunId,
        downward: bool,
    ) -> Result<(Self, Selection), Rejected> {
        if self.shared.is_some()
            || self.service.is_none()
            || self.terminal.owner.pending.is_some()
            || parent.branch != self.branch
            || parent.session != self.terminal.owner.root
        {
            return Err(Rejected);
        }
        let actors = self
            .terminal
            .resolve_family(parent, child, assignment, run, downward)
            .await?;
        Ok((self, actors))
    }

    pub(crate) async fn publish(
        mut self,
        held: Reservation,
        actors: Selection,
    ) -> Result<Self, Rejected> {
        let root = self.terminal.owner.root;
        if self.shared.is_some()
            || self.service.is_none()
            || !actors.valid(root)
            || actors.owner == actors.recipient
            || ![actors.owner, actors.recipient]
                .iter()
                .any(|a| a.session == root && a.branch == self.branch)
        {
            return Err(Rejected);
        }
        let draft = transport::Submission::single(self.terminal, held.draft, held.keys)?;
        // On timeout the socket and the slot both retire. An uncertain
        // publication is never retried, even if a fresh request appears.
        let (terminal, mut keys) = tokio::time::timeout_at(held.end.into(), draft.publish(actors))
            .await
            .map_err(|_| Rejected)??;
        self.terminal = terminal;
        self.shared = Some(Published {
            key: keys.pop().ok_or(Rejected)?,
            actors,
        });
        Ok(self)
    }

    pub(crate) fn sharing(&self) -> Option<Selection> {
        self.shared.as_ref().map(|p| p.actors)
    }

    fn permits(&self, request: &Request) -> bool {
        let root = self.terminal.owner.root;
        if !request.valid(root) {
            return false;
        }
        if request.purpose == Purpose::Entry {
            // A separate root proposal is valid on this attachment. The
            // foreground owner declines it if a share is in progress.
            return request.from.session == root && request.from.branch == self.branch;
        }
        let Some(shared) = &self.shared else {
            return false;
        };
        matches!(request.purpose, Purpose::Offer(_) | Purpose::Redeem { .. })
            && shared.actors.owner == request.from
            && shared.actors.recipient == request.recipient
            && self.terminal.slots.matches(&shared.key)
            && self.terminal.slots.entries[shared.key.index]
                .as_ref()
                .is_some_and(|s| s.accepts(request, now()))
    }

    pub(crate) async fn wait(
        mut self,
        wake: impl Future<Output = ()>,
    ) -> Result<(Self, Option<Request>), Rejected> {
        // A live key's cancellation wakes the idle loop even if no new
        // proposal follows the withdrawal. The loop drains any in-flight poll.
        let token = match &self.shared {
            Some(active) => active.key.identity.upgrade().ok_or(Rejected)?,
            None => Arc::new(CancellationToken::new()),
        };
        let (terminal, request) = self
            .terminal
            .idle(async {
                tokio::select! {
                    () = wake => (),
                    () = token.cancelled() => (),
                }
            })
            .await?;
        self.terminal = terminal;
        if token.is_cancelled() {
            self.shared = None;
        }
        if request.as_ref().is_some_and(|r| !self.permits(r)) {
            return Err(Rejected);
        }
        Ok((self, request))
    }

    pub(crate) fn prepare_shared(&mut self, request: &Request) -> Result<review::Review, Rejected> {
        if !self.permits(request) || self.service.is_none() {
            return Err(Rejected);
        }
        let shared = self.shared.as_ref().ok_or(Rejected)?;
        self.terminal.propose(&shared.key, request)
    }

    pub(super) fn retire_shared(&mut self, request: &Request) {
        if (!matches!(request.purpose, Purpose::Entry)
            || self
                .shared
                .as_ref()
                .is_some_and(|p| !self.terminal.slots.matches(&p.key)))
            && let Some(shared) = self.shared.take()
        {
            self.terminal.slots.revoke(&shared.key);
        }
    }

    pub(super) fn is_offer(&self) -> Result<bool, Rejected> {
        let pending = self.terminal.owner.pending.as_ref().ok_or(Rejected)?;
        let request = &pending.approval.request;
        if !self.permits(request) {
            return Err(Rejected);
        }
        Ok(matches!(request.purpose, Purpose::Offer(_)))
    }
}
