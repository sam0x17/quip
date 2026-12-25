//! Only the originating terminal can spend a private slot. Approval for
//! a direct relative reserves it for a separate, reviewed invocation.

use super::{SlotKey, Slots};
use crate::terminal::input::Rejected;
use quip_types::{
    CommandId,
    secret_use::{Actor, Exchange, MAX_REVIEW_MS, Reference, Reply},
};
#[cfg(test)]
use quip_types::{
    SessionId,
    secret_use::{
        GitHubRepository as Repository, Retained, Review as Request, ReviewPurpose as Purpose,
        Selection, Status as Outcome, TimedReview,
    },
};
#[cfg(test)]
use std::sync::Arc;
use std::time::{Duration, Instant};
#[cfg(test)]
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod github;
#[cfg(test)]
pub(in crate::terminal::input::edit) mod live;
#[cfg(test)]
pub(in crate::terminal::input::edit) mod review;
mod submission;
mod transport;
pub(crate) use transport::{CommandClient, CommandDraft};

pub(crate) struct View {
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) changed: CancellationToken,
}

const REVIEW_TIME: Duration = Duration::from_millis(MAX_REVIEW_MS);
const CLAIM_TIME: Duration = Duration::from_secs(3);

// Use the timer's monotonic clock even when running with simulated time.
fn now() -> Instant {
    tokio::time::Instant::now().into_std()
}

#[cfg(test)]
#[derive(Clone)]
struct Observed {
    request: Request,
    expires: Instant,
}

#[cfg(test)]
impl Observed {
    fn new(started: Instant, reply: TimedReview) -> Result<Self, Rejected> {
        if !(1..=MAX_REVIEW_MS).contains(&reply.remaining_ms) {
            return Err(Rejected);
        }
        // Charge the entire exchange. The daemon sampled its remaining
        // time after this local instant, including on a delayed reply.
        let expires = started
            .checked_add(Duration::from_millis(reply.remaining_ms))
            .ok_or(Rejected)?;
        Ok(Self {
            request: reply.review,
            expires,
        })
    }
}

/// Set by the local owner when a reference is submitted. The key never
/// leaves the originating terminal, including when an offer is accepted.
#[cfg(test)]
pub(super) struct Binding {
    selection: Selection,
    grant: Option<Grant>,
}

#[cfg(test)]
struct Grant {
    proposal: Request,
    expires: Instant,
    revoked: CancellationToken,
}

#[cfg(test)]
impl super::Slot {
    fn accepts(&self, request: &Request, now: Instant) -> bool {
        if self.expires <= now {
            return false;
        }
        let Some(binding) = &self.binding else {
            return matches!(request.purpose, Purpose::Entry);
        };
        if binding.selection.owner != request.from
            || binding.selection.recipient != request.recipient
        {
            return false;
        }
        match &request.purpose {
            Purpose::Entry => false,
            Purpose::Selected(reference) | Purpose::Offer(reference) => {
                binding.grant.is_none() && reference.label() == self.label
            }
            Purpose::Redeem { reference, offer } => binding.grant.as_ref().is_some_and(|g| {
                let original = &g.proposal;
                *offer == original.invocation
                    && *offer != request.invocation
                    && original.snapshot != request.snapshot
                    && original.from == request.from
                    && original.recipient == request.recipient
                    && original.repository == request.repository
                    && matches!(&original.purpose, Purpose::Offer(r) if r == reference)
                    && reference.label() == self.label
                    && !g.revoked.is_cancelled()
                    && now < g.expires
            }),
        }
    }
}

#[cfg(test)]
impl Binding {
    fn retained(&self, entry: &Retained) -> bool {
        self.selection == entry.selection
            && self.grant.as_ref().map(|g| g.proposal.invocation) == entry.offer
    }

    pub(super) fn grant_expiry(&self) -> Option<Instant> {
        self.grant.as_ref().map(|g| g.expires)
    }

    pub(super) fn expired(&self, now: Instant) -> bool {
        self.grant
            .as_ref()
            .is_some_and(|g| g.expires <= now || g.revoked.is_cancelled())
    }
}

/// The terminal must use the same live, non-reconnecting connection as
/// the review. This single-use interface carries only public metadata.
#[cfg(test)]
trait LiveClaim {
    async fn claim(self, message: Exchange) -> Result<Reply, Rejected>;
}

/// Shared by the local prompt and its pending generation. A review can
/// be dismissed or invalidated at any point, including during TLS.
#[cfg(test)]
struct Approval {
    attachment: CommandId,
    request: Request,
    expires: watch::Sender<Instant>,
    cancelled: CancellationToken,
    disconnected: CancellationToken,
    revoked: Arc<CancellationToken>,
    offer: Option<CancellationToken>,
}

#[cfg(test)]
impl Approval {
    fn end(&self) -> Instant {
        *self.expires.borrow()
    }

    fn shorten(&self, end: Instant) {
        self.expires.send_if_modified(|old| {
            if end >= *old {
                return false;
            }
            *old = end;
            true
        });
    }

    async fn expired(&self) {
        let mut changes = self.expires.subscribe();
        loop {
            let end = *changes.borrow_and_update();
            if now() >= end {
                return;
            }
            tokio::select! {
                () = tokio::time::sleep_until(end.into()) => return,
                _ = changes.changed() => (),
            }
        }
    }

    fn active(&self) -> bool {
        !self.cancelled.is_cancelled()
            && !self
                .offer
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            && !self.disconnected.is_cancelled()
            && !self.revoked.is_cancelled()
            && self.end() > now()
    }

    async fn interrupted(&self) {
        tokio::select! {
            biased;
            _ = self.cancelled.cancelled() => (),
            _ = self.disconnected.cancelled() => (),
            _ = self.revoked.cancelled() => (),
            () = async {
                match &self.offer {
                    Some(token) => token.cancelled().await,
                    None => std::future::pending().await,
                }
            } => (),
            () = self.expired() => (),
        }
    }

    /// Generate the correlation only when the terminal is ready to act.
    /// A lost or stale reply cannot authorize an operation or a retry.
    async fn confirm(&self, live: impl LiveClaim) -> Result<CommandId, Rejected> {
        if !self.active() {
            return Err(Rejected);
        }
        let correlation = CommandId::new();
        let started = now();
        let deadline = started + CLAIM_TIME;
        let message = Exchange::Claim {
            attachment: self.attachment,
            snapshot: self.request.snapshot,
            correlation,
        };
        let reply = tokio::select! {
            biased;
            () = self.interrupted() => return Err(Rejected),
            () = tokio::time::sleep_until(deadline.into()) => return Err(Rejected),
            reply = live.claim(message) => reply?,
        };
        match reply {
            Reply::Claimed {
                review,
                correlation: returned,
            } if returned == correlation && review.review == self.request => {
                self.shorten(Observed::new(started, *review)?.expires);
                (self.active() && now() < deadline)
                    .then_some(correlation)
                    .ok_or(Rejected)
            }
            _ => Err(Rejected),
        }
    }

    fn finish(&self, correlation: CommandId, outcome: Outcome) -> Exchange {
        Exchange::Finish {
            attachment: self.attachment,
            snapshot: self.request.snapshot,
            correlation,
            outcome,
        }
    }
}

#[cfg(test)]
struct Pending {
    approval: Arc<Approval>,
    dismissed: CancellationToken,
    key: SlotKey,
}

#[cfg(test)]
struct Connection {
    owner: Arc<()>,
    root: SessionId,
    attachment: CommandId,
    local: bool,
    cancelled: CancellationToken,
    pending: Option<Pending>,
}

#[cfg(test)]
impl Drop for Connection {
    fn drop(&mut self) {
        self.cancelled.cancel();
    }
}

#[cfg(test)]
impl Connection {
    /// A poll can retire existing bindings only. Missing, reordered or
    /// copied labels must never create keys or change the selected actors.
    fn reconcile(
        &mut self,
        slots: &mut Slots,
        retained: &[Retained],
        review: Option<&Request>,
    ) -> Result<(), Rejected> {
        use quip_types::secret_use::MAX_REFERENCES;
        if retained.len() > MAX_REFERENCES
            || review.is_some_and(|r| {
                !r.valid(self.root)
                    || (!matches!(r.purpose, Purpose::Entry)
                        && !retained.iter().any(|entry| entry.matches(r)))
            })
        {
            return Err(Rejected);
        }
        for (index, entry) in retained.iter().enumerate() {
            if !entry.selection.valid(self.root)
                || (entry.offer.is_some() && entry.selection.owner == entry.selection.recipient)
                || retained[..index]
                    .iter()
                    .any(|other| other.reference == entry.reference)
            {
                return Err(Rejected);
            }
        }
        for record in slots.entries.iter_mut() {
            let Some(slot) = record else { continue };
            let Some(binding) = &slot.binding else {
                continue;
            };
            match retained.iter().find(|r| r.reference.label() == slot.label) {
                Some(r) if binding.retained(r) => (),
                Some(_) => return Err(Rejected),
                None => {
                    slot.identity.cancel();
                    *record = None;
                }
            }
        }
        self.sweep(slots)
    }

    fn attach(root: SessionId, local: bool, attachment: CommandId) -> (Self, Slots) {
        let slots = Slots::new();
        (
            Self {
                owner: slots.owner.clone(),
                root,
                attachment,
                local,
                cancelled: CancellationToken::new(),
                pending: None,
            },
            slots,
        )
    }

    fn revoke(&mut self) {
        self.cancelled.cancel();
        self.pending = None;
    }

    fn sweep(&mut self, slots: &mut Slots) -> Result<(), Rejected> {
        if !self.local || self.cancelled.is_cancelled() || !Arc::ptr_eq(&self.owner, &slots.owner) {
            return Err(Rejected);
        }
        slots.expire(now());
        if self.pending.as_ref().is_some_and(|p| {
            p.dismissed.is_cancelled() || !p.approval.active() || !slots.matches(&p.key)
        }) {
            self.dismiss(slots);
        }
        Ok(())
    }

    /// A value entered specifically for this prompt cannot become an
    /// unrelated draft after dismissal. Published selections are distinct.
    fn dismiss(&mut self, slots: &mut Slots) {
        if let Some(pending) = self.pending.take() {
            pending.approval.cancelled.cancel();
            if matches!(pending.approval.request.purpose, Purpose::Entry) {
                slots.revoke(&pending.key);
            }
        }
    }

    /// Local submission of an exact draft atom. A pasted label cannot
    /// supply a key. The attachment may assign a slot only once.
    fn publish(
        &mut self,
        slots: &mut Slots,
        key: &SlotKey,
        selection: Selection,
    ) -> Result<Reference, Rejected> {
        self.sweep(slots)?;
        if !selection.valid(self.root) || !slots.matches(key) || self.pending.is_some() {
            return Err(Rejected);
        }
        let slot = slots.entries[key.index].as_mut().ok_or(Rejected)?;
        if slot.binding.is_some() {
            return Err(Rejected);
        }
        let reference = Reference::try_from(slot.label.clone()).map_err(|_| Rejected)?;
        slot.binding = Some(Binding {
            selection,
            grant: None,
        });
        Ok(reference)
    }

    fn propose(
        &mut self,
        slots: &mut Slots,
        key: &SlotKey,
        observed: Observed,
        cancelled: CancellationToken,
    ) -> Result<review::Review, Rejected> {
        let Observed { request, expires } = observed;
        self.sweep(slots)?;
        if self.pending.is_some()
            || !request.valid(self.root)
            || cancelled.is_cancelled()
            || !slots.matches(key)
        {
            return Err(Rejected);
        }
        let slot = slots.entries[key.index].as_ref().ok_or(Rejected)?;
        let now = now();
        if expires <= now || !slot.accepts(&request, now) {
            return Err(Rejected);
        }
        let mut expires = expires.min(slot.expires).min(now + REVIEW_TIME);
        let grant = slot.binding.as_ref().and_then(|b| b.grant.as_ref());
        if let Some(g) = grant {
            expires = expires.min(g.expires);
        }
        let pending = Pending {
            approval: Arc::new(Approval {
                attachment: self.attachment,
                request,
                expires: watch::channel(expires).0,
                cancelled,
                disconnected: self.cancelled.clone(),
                revoked: Arc::clone(&slot.identity),
                offer: grant.map(|g| g.revoked.clone()),
            }),
            dismissed: CancellationToken::new(),
            key: SlotKey {
                index: key.index,
                owner: key.owner.clone(),
                identity: key.identity.clone(),
            },
        };
        let review = review::Review::new(&pending, &slot.label);
        self.pending = Some(pending);
        Ok(review)
    }

    fn approved(
        &mut self,
        slots: &mut Slots,
        consent: review::Consent,
    ) -> Result<Pending, Rejected> {
        self.sweep(slots)?;
        // Late decisions must leave a newer pending review untouched.
        if !consent.matches(self.pending.as_ref().ok_or(Rejected)?) {
            return Err(Rejected);
        }
        let pending = self.pending.take().ok_or(Rejected)?;
        let slot = slots.entries[pending.key.index].as_ref().ok_or(Rejected)?;
        let approval = &pending.approval;
        if approval.attachment != self.attachment
            || !approval.active()
            || !slot.accepts(&approval.request, now())
        {
            return Err(Rejected);
        }
        Ok(pending)
    }

    /// The offer has its own live confirmation. No slot or connection
    /// borrow crosses that await, so either can be revoked concurrently.
    fn offer(
        &mut self,
        slots: &mut Slots,
        confirmed: review::ConfirmedOffer,
    ) -> Result<Exchange, Rejected> {
        let (consent, correlation) = confirmed.into_parts();
        let pending = self.approved(slots, consent)?;
        let approval = pending.approval;
        let binding = slots.entries[pending.key.index]
            .as_mut()
            .and_then(|slot| slot.binding.as_mut())
            .ok_or(Rejected)?;
        binding.grant = Some(Grant {
            proposal: approval.request.clone(),
            expires: approval.end(),
            revoked: approval.cancelled.child_token(),
        });
        Ok(approval.finish(correlation, Outcome::Offered))
    }

    /// Consume a local reservation once. It still needs a live daemon
    /// claim after TLS negotiation. Failure never refunds the reservation.
    fn reserve(&mut self, slots: &mut Slots, consent: review::Consent) -> Result<Use, Rejected> {
        let pending = self.approved(slots, consent)?;
        if matches!(pending.approval.request.purpose, Purpose::Offer(_)) {
            return Err(Rejected);
        }
        let slot = slots.entries[pending.key.index].take().ok_or(Rejected)?;
        Ok(Use {
            approval: pending.approval,
            value: slot.value,
        })
    }
}

#[cfg(test)]
struct Use {
    approval: Arc<Approval>,
    value: super::Buffer,
}

/// Only an authenticated, correlated claim earns a Finish on the original
/// connection. Failures before that point must never fabricate a receipt.
#[cfg(test)]
struct Completion {
    outcome: Outcome,
    finish: Option<Exchange>,
}

#[cfg(test)]
impl Completion {
    fn unclaimed(outcome: Outcome) -> Self {
        Self {
            outcome,
            finish: None,
        }
    }
}

#[cfg(test)]
impl Use {
    async fn send(self, destination: github::Destination, live: impl LiveClaim) -> Completion {
        if !self.approval.active() {
            return Completion::unclaimed(Outcome::Refused);
        }
        github::check(self, destination, live).await
    }
}

#[cfg(test)]
mod tests;
