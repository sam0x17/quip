//! Dedicated socket for a single local terminal. Each operation takes
//! ownership of the socket until its final, correlated acknowledgement.
//! Dropping the future also drops the socket, pending review and slots.
use super::*;
use crate::network::ReviewBinding;
use crate::terminal::input::Field;
#[cfg(test)]
use crate::terminal::input::ReviewWaitError;
use quip_runtime::{Client, RuntimePaths};
#[cfg(test)]
use quip_types::BranchId;
#[cfg(test)]
use quip_types::secret_use::NonUse;
use quip_types::{ClientAction, ServerResult};
use std::collections::HashSet;
#[cfg(test)]
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};

#[cfg(test)]
mod family;
mod native;
pub(crate) use native::{CommandClient, CommandDraft};
#[cfg(test)]
pub(super) use native::{Draft, Observer};
#[cfg(test)]
mod protect;
#[cfg(test)]
mod start;

const HEALTH_CHECK: Duration = Duration::from_millis(500);
// Keep only public snapshot IDs. Close a full attachment so no evicted
// ID can return with a fresh deadline.
pub(super) const MAX_SNAPSHOTS: usize = 256;

/// A dedicated socket never escapes without the original binding.
pub(super) struct Attached<'a> {
    socket: Client,
    binding: &'a ReviewBinding,
    pub(super) attachment: CommandId,
    native: native::History,
}

// The original generated-value fixture drives an Attached submission
// directly. Its scripted client only refuses this specific child call.
// The fullscreen journeys exercise both interactive decisions.
#[cfg(test)]
impl Attached<'_> {
    pub(super) async fn decline_generated_use(&mut self, parent: Actor) -> bool {
        let Some((review, remaining)) = self.socket.inspect_use(self.attachment).await.unwrap()
        else {
            return false;
        };
        assert!(self.binding.current(&self.socket));
        assert!(review.valid() && review.attachment == self.attachment && remaining > 0);
        assert!(review.selection.owner == parent && review.selection.recipient == review.child());
        let [reference] = review.borrowed.as_slice() else {
            panic!("expected one borrowed label")
        };
        assert!(review.operation.stdin == format!("prefix:{}\n", reference.label()));
        self.socket.decline_use(&review).await.unwrap();
        true
    }
}

#[cfg(test)]
pub(super) struct Terminal {
    socket: Client,
    turn: start::Turn,
    protection: Option<protect::Registration>,
    next_poll: Instant,
    observed: Option<Box<Observed>>,
    snapshots: HashSet<CommandId>,
    pub(super) owner: Connection,
    pub(super) slots: Slots,
    #[cfg(test)]
    pub(super) checked: CancellationToken,
}

async fn exchange(client: &mut Client, message: Exchange) -> Result<Reply, Rejected> {
    match timeout(
        CLAIM_TIME,
        client.request(ClientAction::SecretReview(Box::new(message))),
    )
    .await
    .map_err(|_| Rejected)?
    .map_err(|_| Rejected)?
    {
        ServerResult::SecretReview(reply) => Ok(*reply),
        _ => Err(Rejected),
    }
}

#[cfg(test)]
impl Terminal {
    #[cfg(test)]
    pub(super) fn fixture(socket: Client, owner: Connection, slots: Slots) -> Self {
        Self {
            socket,
            turn: start::Turn::Fixture,
            protection: None,
            next_poll: now() + HEALTH_CHECK,
            observed: None,
            snapshots: HashSet::new(),
            owner,
            slots,
            checked: CancellationToken::new(),
        }
    }

    pub(super) async fn attach(
        paths: &RuntimePaths,
        binding: ReviewBinding,
    ) -> Result<Self, Rejected> {
        let Attached {
            socket, attachment, ..
        } = Self::attach_socket(paths, &binding).await?;
        let root = binding.branch.session_id;
        let branch = binding.branch.id;
        let (mut owner, slots) = Connection::attach(root, true, attachment);
        // All pending approvals observe this token, including while
        // awaiting a final claim or performing the selected operation.
        owner.cancelled = binding.cancelled.child_token();
        Ok(Self {
            socket,
            turn: start::Turn::Ready(branch),
            protection: Some(protect::Registration::new(binding)),
            next_poll: now() + HEALTH_CHECK,
            observed: None,
            snapshots: HashSet::new(),
            owner,
            slots,
            #[cfg(test)]
            checked: CancellationToken::new(),
        })
    }

    pub(super) async fn attach_socket<'a>(
        paths: &RuntimePaths,
        binding: &'a ReviewBinding,
    ) -> Result<Attached<'a>, Rejected> {
        Attached::open(paths, binding).await
    }
}

impl<'a> Attached<'a> {
    // Verify the original owner before sending its single-use
    // registration on a dedicated socket.
    async fn open(
        paths: &RuntimePaths,
        binding: &'a ReviewBinding,
    ) -> Result<Attached<'a>, Rejected> {
        let root = binding.branch.session_id;
        let branch = binding.branch.id;
        if binding.cancelled.is_cancelled()
            || binding.registration.0.is_nil()
            || !binding.matches_paths(paths)
            || std::env::var_os(quip_runtime::TOOL_PROCESS_VARIABLE).is_some()
        {
            return Err(Rejected);
        }
        timeout(CLAIM_TIME, async {
            // No startup payload, session ID or branch ID goes to a
            // replacement socket before its peer and full identity match.
            let paths = RuntimePaths {
                launch: Default::default(),
                ..paths.clone()
            };
            let mut socket = Client::connect(&paths).await.map_err(|_| Rejected)?;
            binding.checkpoint(&mut socket).await.ok_or(Rejected)?;
            let ServerResult::BoundSession {
                session,
                ephemeral: false,
            } = socket
                .request(ClientAction::BindSession { session_id: root })
                .await
                .map_err(|_| Rejected)?
            else {
                return Err(Rejected);
            };
            if !binding.current(&socket)
                || session.id != root
                || session.root_id != root
                || session.parent_id.is_some()
                || session.active_branch != branch
                || session.metadata_revision != binding.metadata
                || session.environment_revision() != binding.environment
                || session.archived
            {
                return Err(Rejected);
            }
            let ServerResult::Branch(current) = socket
                .request(ClientAction::GetBranch { branch_id: branch })
                .await
                .map_err(|_| Rejected)?
            else {
                return Err(Rejected);
            };
            if current != binding.branch || binding.checkpoint(&mut socket).await.is_none() {
                return Err(Rejected);
            }
            let attach = Exchange::Attach {
                root,
                branch,
                registration: binding.registration,
            };
            let Reply::Attached { daemon, attachment } = exchange(&mut socket, attach).await?
            else {
                return Err(Rejected);
            };
            if daemon != binding.identity.instance_id
                || attachment.0.is_nil()
                || binding.checkpoint(&mut socket).await.is_none()
            {
                return Err(Rejected);
            }
            Ok(Attached {
                socket,
                binding,
                attachment,
                native: native::History::default(),
            })
        })
        .await
        .map_err(|_| Rejected)?
    }
}

#[cfg(test)]
impl Terminal {
    async fn checkpoint(&mut self) -> Result<(), Rejected> {
        let Some(registered) = &self.protection else {
            // Only Terminal::fixture builds a peer without a primary.
            return self.owner.sweep(&mut self.slots);
        };
        registered
            .binding
            .checkpoint(&mut self.socket)
            .await
            .ok_or(Rejected)?;
        self.owner.sweep(&mut self.slots)
    }

    // The first poll may precede the creation of the local slot. Even
    // an elapsed observation must bound later polls for this snapshot.
    pub(super) fn observe(
        &mut self,
        started: Instant,
        review: Option<Box<TimedReview>>,
    ) -> Result<Option<Request>, Rejected> {
        let Some(review) = review else {
            self.observed = None;
            return Ok(None);
        };
        if !self
            .turn
            .accepts(review.review.from, review.review.recipient)
        {
            return Err(Rejected);
        }
        let mut current = Observed::new(started, *review)?;
        if let Some(old) = &self.observed
            && old.request.snapshot == current.request.snapshot
        {
            if old.request != current.request {
                return Err(Rejected);
            }
            current.expires = current.expires.min(old.expires);
        } else if self.snapshots.len() >= MAX_SNAPSHOTS
            || !self.snapshots.insert(current.request.snapshot)
        {
            // A withdrawal or replacement ends this snapshot forever,
            // even when the earlier reply had already elapsed on arrival.
            return Err(Rejected);
        }
        if let Some(pending) = &self.owner.pending
            && pending.approval.request == current.request
        {
            pending.approval.shorten(current.expires);
            current.expires = pending.approval.end();
        }
        let live = (now() < current.expires).then(|| current.request.clone());
        self.observed = Some(Box::new(current));
        Ok(live)
    }

    pub(super) fn current(&self, request: &Request) -> Result<&Observed, Rejected> {
        self.observed
            .as_deref()
            .filter(|seen| &seen.request == request && now() < seen.expires)
            .ok_or(Rejected)
    }

    pub(super) fn propose(
        &mut self,
        key: &SlotKey,
        request: &Request,
    ) -> Result<review::Review, Rejected> {
        let seen = self.current(request)?.clone();
        let review = self
            .owner
            .propose(&mut self.slots, key, seen, CancellationToken::new())?;
        // Keep the chosen slot's limit even if a later sweep retires
        // the approval before the next poll finishes.
        let end = self.owner.pending.as_ref().ok_or(Rejected)?.approval.end();
        self.observed.as_mut().ok_or(Rejected)?.expires = end;
        Ok(review)
    }

    async fn pending(&mut self) -> Result<Option<Request>, Rejected> {
        let references = self
            .slots
            .entries
            .iter()
            .flatten()
            .filter(|slot| slot.binding.is_some())
            .map(|slot| Reference::try_from(slot.label.clone()).map_err(|_| Rejected))
            .collect::<Result<Vec<_>, _>>()?;
        let started = now();
        let reply = {
            let response = exchange(
                &mut self.socket,
                Exchange::Poll {
                    attachment: self.owner.attachment,
                    references,
                },
            );
            tokio::pin!(response);
            // Never cancel an in-flight exchange and then reuse its socket.
            // A slow peer cannot extend the lifetime of a local value.
            loop {
                let approval_end = self.owner.pending.as_ref().map(|p| p.approval.end());
                let Some(expiry) = self
                    .slots
                    .next_expiry()
                    .into_iter()
                    .chain(approval_end)
                    .min()
                else {
                    break response.await?;
                };
                tokio::select! {
                    reply = &mut response => break reply?,
                    () = tokio::time::sleep_until(expiry.into()) => self.owner.sweep(&mut self.slots)?,
                }
            }
        };
        if let Reply::Pending { review, retained } = reply {
            self.owner.reconcile(
                &mut self.slots,
                &retained,
                review.as_ref().map(|r| &r.review),
            )?;
            return self.observe(started, review);
        }
        Err(Rejected)
    }

    pub(super) async fn poll(mut self) -> Result<(Self, Option<Request>), Rejected> {
        self.owner.sweep(&mut self.slots)?;
        if let Ok(current) = self.pending().await {
            self.next_poll = now() + HEALTH_CHECK;
            if let Some(earlier) = &self.owner.pending
                && Some(&earlier.approval.request) != current.as_ref()
            {
                self.owner.dismiss(&mut self.slots);
            }
            // A local deadline can pass after sending the live labels
            // and before receiving this proposal. Release the waiting
            // invocation without asking the user an impossible question.
            if let Some(request) = &current
                && !matches!(request.purpose, Purpose::Entry)
                && !self
                    .slots
                    .entries
                    .iter()
                    .flatten()
                    .any(|slot| slot.accepts(request, now()))
            {
                return Ok((
                    self.decline(request.snapshot, NonUse::Unavailable).await?,
                    None,
                ));
            }
            return Ok((self, current));
        }
        self.owner.revoke();
        self.slots.clear();
        Err(Rejected)
    }

    fn next_check(&self, end: Option<Instant>) -> tokio::time::Sleep {
        let health = end.map_or(self.next_poll, |e| e.min(self.next_poll));
        tokio::time::sleep_until(
            self.slots
                .next_expiry()
                .map_or(health, |t| t.min(health))
                .into(),
        )
    }

    /// Hold the terminal until the caller wakes or a proposal arrives.
    /// A wake during a poll waits for the correlated response.
    pub(super) async fn idle(
        mut self,
        until: impl std::future::Future<Output = ()>,
    ) -> Result<(Self, Option<Request>), Rejected> {
        tokio::pin!(until);
        loop {
            self.owner.sweep(&mut self.slots)?;
            // Frequent redraws must not keep resetting a relative timeout.
            if self.next_poll > now() {
                tokio::select! {
                    biased;
                    () = self.next_check(None) => (),
                    turn = self.turn.receive() => {
                        Box::pin(self.forward_start(turn?)).await?;
                        continue;
                    }
                    () = &mut until => return Ok((self, None)),
                }
            }
            let (next, review) = self.poll().await?;
            if review.is_some() {
                return Ok((next, review));
            }
            self = next;
        }
    }

    // A timed-out in-flight poll forfeits the socket. A response cannot
    // extend the pending request even if the timer has yet to wake.
    pub(super) async fn poll_before(
        self,
        end: Option<Instant>,
    ) -> Result<(Self, Option<Request>), ReviewWaitError> {
        let poll = Box::pin(self.poll());
        let Some(end) = end else {
            return Ok(poll.await?);
        };
        if now() >= end {
            return Err(ReviewWaitError::Expired);
        }
        let result = tokio::time::timeout_at(end.into(), poll)
            .await
            .map_err(|_| ReviewWaitError::Expired)??;
        // A ready response can win before the timer is polled.
        if now() >= end {
            return Err(ReviewWaitError::Expired);
        }
        Ok(result)
    }

    /// The editor owns a fresh table. Keep earlier publications in the
    /// terminal where idle checks can still revoke them during capture.
    async fn capture<F, T>(
        mut self,
        expected: Option<&Request>,
        capture: impl FnOnce(Field) -> F,
        editor: impl FnOnce(&T) -> &crate::editor::Editor,
    ) -> Result<(Self, Vec<SlotKey>, T), Rejected>
    where
        F: std::future::Future<Output = (Field, T)>,
    {
        self.owner.sweep(&mut self.slots)?;
        if self.owner.pending.is_some()
            || expected
                .is_some_and(|r| !matches!(r.purpose, Purpose::Entry) || !r.valid(self.owner.root))
        {
            return Err(Rejected);
        }
        let mut end = expected
            .map(|r| self.current(r).map(|seen| seen.expires))
            .transpose()?;
        let draft = Slots::new();
        let owner = draft.owner.clone();
        let input = capture(Field::with_slots(draft));
        tokio::pin!(input);
        let (field, capture) = loop {
            let check = self.next_check(end);
            tokio::select! {
                biased;
                result = &mut input => break result,
                turn = self.turn.receive(), if expected.is_none() => {
                    Box::pin(self.forward_start(turn?)).await?;
                }
                () = check => {
                    let (next, current) = self.poll_before(end).await.map_err(|_| Rejected)?;
                    if current.as_ref() != expected {
                        return Err(Rejected);
                    }
                    end = expected.map(|r| next.current(r).map(|seen| seen.expires)).transpose()?;
                    self = next;
                }
            }
        };
        let (mut terminal, current) = self.poll_before(end).await.map_err(|_| Rejected)?;
        if current.as_ref() != expected {
            return Err(Rejected);
        }
        let (draft, mut keys) = field.submit(editor(&capture))?;
        if expected.is_some() && keys.len() != 1 {
            return Err(Rejected);
        }
        terminal.slots.adopt(draft, &owner, &mut keys)?;
        Ok((terminal, keys, capture))
    }

    pub(super) async fn entry<F, T>(
        self,
        expected: &Request,
        capture: impl FnOnce(Field) -> F,
        editor: impl FnOnce(&T) -> &crate::editor::Editor,
    ) -> Result<(Self, SlotKey, T), Rejected>
    where
        F: std::future::Future<Output = (Field, T)>,
    {
        let (terminal, mut keys, result) = self.capture(Some(expected), capture, editor).await?;
        Ok((terminal, keys.pop().ok_or(Rejected)?, result))
    }

    pub(super) async fn draft<F, T>(
        self,
        capture: impl FnOnce(Field) -> F,
        editor: impl FnOnce(&T) -> &crate::editor::Editor,
    ) -> Result<(Submission, T), Rejected>
    where
        F: std::future::Future<Output = (Field, T)>,
    {
        let (terminal, keys, result) = self.capture(None, capture, editor).await?;
        Ok((Submission { terminal, keys }, result))
    }

    /// Keep the same input future alive across liveness checks. An
    /// interrupted poll must never return a reusable connection.
    pub(super) async fn while_current<T>(
        self,
        expected: &Request,
        input: impl std::future::Future<Output = T>,
    ) -> Result<(Self, T), Rejected> {
        let (terminal, result) = self
            .until_change(expected, input)
            .await
            .map_err(|_| Rejected)?;
        Ok((terminal, result.ok_or(Rejected)?))
    }

    // An authoritative withdrawal before selection leaves the socket
    // usable. Failure to establish its state still drops the connection.
    pub(super) async fn until_change<T>(
        self,
        expected: &Request,
        input: impl std::future::Future<Output = T>,
    ) -> Result<(Self, Option<T>), ReviewWaitError> {
        // A poll suspends the prompt's own cancellation check. Watch the
        // primary binding across both waits and drop the socket on loss.
        let lost = self.owner.cancelled.clone();
        tokio::select! {
            biased;
            () = lost.cancelled() => Err(ReviewWaitError::Rejected),
            result = self.monitor_request(expected, input) => result,
        }
    }

    async fn monitor_request<T>(
        mut self,
        expected: &Request,
        input: impl std::future::Future<Output = T>,
    ) -> Result<(Self, Option<T>), ReviewWaitError> {
        tokio::pin!(input);
        loop {
            let Ok(seen) = self.current(expected) else {
                self.owner.sweep(&mut self.slots)?;
                return Ok((self, None));
            };
            let end = seen.expires;
            tokio::select! {
                biased;
                result = &mut input => {
                    if now() >= end {
                        self.owner.sweep(&mut self.slots)?;
                        return Ok((self, None));
                    }
                    return Ok((self,Some(result)));
                }
                () = self.next_check(Some(end)) => {
                    if now() >= end {
                        self.owner.sweep(&mut self.slots)?;
                        return Ok((self, None));
                    }
                    let (next,current) = self.poll_before(Some(end)).await?;
                    if current.as_ref() != Some(expected) { return Ok((next, None)); }
                    self = next;
                }
            }
        }
    }

    async fn recorded(&mut self, message: Exchange) -> Result<(), Rejected> {
        // A delayed acknowledgement cannot extend an unspent grant.
        // Returning an error here consumes the socket along with its slots.
        let response = exchange(&mut self.socket, message);
        let reply = match self.slots.next_expiry() {
            Some(end) => tokio::select! {
                biased;
                () = tokio::time::sleep_until(end.into()) => return Err(Rejected),
                result = response => result?,
            },
            None => response.await?,
        };
        match reply {
            Reply::Recorded if self.slots.next_expiry().is_none_or(|end| now() < end) => {
                self.observed = None;
                Ok(())
            }
            _ => Err(Rejected),
        }
    }

    pub(super) async fn decline(
        mut self,
        snapshot: CommandId,
        reason: NonUse,
    ) -> Result<Self, Rejected> {
        self.recorded(Exchange::Decline {
            attachment: self.owner.attachment,
            snapshot,
            reason,
        })
        .await?;
        if let Some(pending) = &self.owner.pending
            && pending.approval.request.snapshot == snapshot
        {
            self.owner.dismiss(&mut self.slots);
        }
        Ok(self)
    }

    /// A successful offer reserves the local slot until a distinct
    /// invocation. Losing the acknowledgement retires the entire owner.
    pub(super) async fn offer(mut self, consent: review::Consent) -> Result<Self, Rejected> {
        if !self
            .owner
            .pending
            .as_ref()
            .is_some_and(|pending| matches!(pending.approval.request.purpose, Purpose::Offer(_)))
        {
            return Err(Rejected);
        }
        self.protect(protect::Source::Approved(&consent)).await?;
        let confirmed = consent.confirm_offer(Direct(&mut self)).await?;
        let message = self.owner.offer(&mut self.slots, confirmed)?;
        self.recorded(message).await?;
        Ok(self)
    }

    pub(super) async fn execute(
        mut self,
        consent: review::Consent,
        destination: github::Destination,
    ) -> Result<(Self, Outcome), Rejected> {
        self.protect(protect::Source::Approved(&consent)).await?;
        let operation = self.owner.reserve(&mut self.slots, consent)?;
        let approval = operation.approval.clone();
        let deadline = tokio::time::Instant::now() + github::DEADLINE;
        let expected = operation.approval.request.clone();
        let snapshot = expected.snapshot;
        let attachment = self.owner.attachment;
        let (send, mut receive) = oneshot::channel();
        let sending = operation.send(destination, Rendezvous(send));
        tokio::pin!(sending);
        // TLS must finish before the claim. If the transport failed
        // without requesting one, decline immediately on the same socket.
        let proposed = tokio::select! {
            biased;
            completion = &mut sending => {
                if completion.finish.is_some() {return Err(Rejected);}
                return Ok((self.decline(snapshot,NonUse::Unavailable).await?,completion.outcome));
            }
            message = &mut receive => message.map_err(|_| Rejected)?,
        };
        let (message, respond) = proposed;
        let Exchange::Claim {
            attachment: a,
            snapshot: s,
            correlation,
        } = message
        else {
            return Err(Rejected);
        };
        if (a, s) != (attachment, snapshot) {
            return Err(Rejected);
        }
        let confirmation = tokio::select! {
            biased;
            _ = &mut sending => return Err(Rejected),
            result = Direct(&mut self).claim(message) => result?,
        };
        if !matches!(&confirmation,Reply::Claimed {review,correlation: c}
             if review.review == expected && *c == correlation)
        {
            return Err(Rejected);
        }
        // Failure or cancellation from here on is ambiguous. Never issue
        // another claim or substitute a decline for an unknown result.
        respond.send(confirmation).map_err(|_| Rejected)?;
        let completion = loop {
            tokio::select! {
                biased;
                done = &mut sending => break done,
                () = sleep(HEALTH_CHECK) => {
                    let check = Exchange::Check {attachment,snapshot,correlation};
                    let response = tokio::select! {
                        biased;
                        () = approval.interrupted() => return Err(Rejected),
                        () = tokio::time::sleep_until(deadline) => return Err(Rejected),
                        result = exchange(&mut self.socket, check) => result?,
                    };
                    if response != (Reply::Active {snapshot,correlation}) {
                        return Err(Rejected);
                    }
                    #[cfg(test)]
                    self.checked.cancel();
                }
            }
        };
        let finish = Exchange::Finish {
            attachment,
            snapshot,
            correlation,
            outcome: completion.outcome,
        };
        if completion.finish.as_ref() != Some(&finish) {
            return Err(Rejected);
        }
        self.recorded(finish).await?;
        Ok((self, completion.outcome))
    }
}

#[cfg(test)]
pub(super) struct Submission {
    terminal: Terminal,
    keys: Vec<SlotKey>,
}

#[cfg(test)]
impl Submission {
    pub(super) fn single(
        mut terminal: Terminal,
        draft: Slots,
        mut keys: Vec<SlotKey>,
    ) -> Result<Self, Rejected> {
        if keys.len() != 1 {
            return Err(Rejected);
        }
        let owner = keys[0].owner.upgrade().ok_or(Rejected)?;
        terminal.slots.adopt(draft, &owner, &mut keys)?;
        Ok(Self { terminal, keys })
    }

    /// A draft with multiple references either publishes as a whole or
    /// drops the socket and all local keys, including on lost replies.
    pub(super) async fn publish(
        self,
        selection: Selection,
    ) -> Result<(Terminal, Vec<SlotKey>), Rejected> {
        let Self { mut terminal, keys } = self;
        if !terminal.turn.accepts(selection.owner, selection.recipient) {
            return Err(Rejected);
        }
        let references = keys
            .iter()
            .map(|key| terminal.owner.publish(&mut terminal.slots, key, selection))
            .collect::<Result<Vec<_>, _>>()?;
        terminal
            .protect(protect::Source::Publication(&keys))
            .await?;
        terminal.checkpoint().await?;
        if !keys.iter().all(|key| terminal.slots.matches(key)) {
            return Err(Rejected);
        }
        let request = Exchange::Publish {
            attachment: terminal.owner.attachment,
            selection: Box::new(selection),
            references,
        };
        if exchange(&mut terminal.socket, request).await? != Reply::Published {
            return Err(Rejected);
        }
        terminal.checkpoint().await?;
        if !keys.iter().all(|key| terminal.slots.matches(key)) {
            return Err(Rejected);
        }
        Ok((terminal, keys))
    }
}

#[cfg(test)]
struct Direct<'a>(&'a mut Terminal);
#[cfg(test)]
impl LiveClaim for Direct<'_> {
    async fn claim(self, message: Exchange) -> Result<Reply, Rejected> {
        self.0.checkpoint().await?;
        let reply = exchange(&mut self.0.socket, message).await?;
        // Never release a claim to the HTTPS writer on stale evidence.
        self.0.checkpoint().await?;
        Ok(reply)
    }
}

// Only public review metadata crosses this rendezvous. The outer
// future is the sole socket owner even while the HTTPS request runs.
#[cfg(test)]
struct Rendezvous(oneshot::Sender<(Exchange, oneshot::Sender<Reply>)>);
#[cfg(test)]
impl LiveClaim for Rendezvous {
    async fn claim(self, message: Exchange) -> Result<Reply, Rejected> {
        let (send, receive) = oneshot::channel();
        self.0.send((message, send)).map_err(|_| Rejected)?;
        receive.await.map_err(|_| Rejected)
    }
}
