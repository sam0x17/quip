use super::*;
use quip_types::secret_use::{MAX_REVIEW_MS, TimedReview};
use tokio::sync::watch;

#[cfg(any(test, feature = "native-secrets"))]
mod ask;
mod observation;
mod retention;

pub(super) const REVIEW_TIME: Duration = Duration::from_millis(MAX_REVIEW_MS);
// Bound the public tombstones as well as active grants on a connection.
const MAX_OFFERS: usize = 256;

pub(super) struct Proposal {
    pub(super) node: NodeId,
    pub(super) invocation: ToolInvocationId,
    pub(super) call_id: String,
    pub(super) call: Call,
}

pub(super) struct Offer {
    pub(super) active: Option<Arc<Grant>>,
    // Allow a late sender to see closure after the recipient finishes
    // without retaining the grant, recipient or action.
    receipt: observation::Receipt,
}

pub(super) struct Grant {
    facts: SecretFacts,
    publication: Arc<publication::Publication>,
    sender: Arc<Work>,
    recipient: Arc<Work>,
    expires: Instant,
    policy: Arc<Policy>,
}

impl Grant {
    fn live(&self) -> bool {
        self.publication.live() && Instant::now() < self.expires
    }
}

// The two prompts share a single slot, expiry and cancellation machinery.
// Only a GitHub review may be claimed, published or finished as an operation.
enum Prompt {
    GitHub(Box<Review>),
    #[cfg(any(test, feature = "native-secrets"))]
    Ask(quip_types::secret_use::NativeAsk),
}

struct Check {
    publication: Option<Arc<publication::Publication>>,
    owner: Owner,
    work: Arc<Work>,
    relative: Option<Arc<Work>>,
    facts: SecretFacts,
    proposal: Proposal,
    prompt: Prompt,
    policy: Arc<Policy>,
    expires: Instant,
    cancellation: Cancellation,
}

impl Check {
    fn review(&self) -> Option<&Review> {
        match &self.prompt {
            Prompt::GitHub(review) => Some(review),
            #[cfg(any(test, feature = "native-secrets"))]
            Prompt::Ask(_) => None,
        }
    }

    fn live(&self) -> bool {
        self.work.live()
            && self.relative.as_ref().is_none_or(|other| other.live())
            && !self.cancellation.is_cancelled()
            && Instant::now() < self.expires
    }

    fn current(&self, c: &Coordination, store: &Store) -> bool {
        let proposal = &self.proposal;
        self.live()
            && self.owner.current(store)
            && self
                .publication
                .as_ref()
                .is_none_or(|p| p.matches(store, &self.policy, &self.work, self.relative.as_ref()))
            && self.work.eligible(store, &self.policy)
            && self
                .relative
                .as_ref()
                .is_none_or(|w| w.eligible(store, &self.policy))
            && store
                .get_branch(self.work.branch)
                .is_ok_and(|b| b.head == Some(proposal.node))
            && store
                .secret_facts(
                    SecretInvocation {
                        caller: self.work.participant,
                        relative: self.relative.as_ref().map(|r| r.participant),
                        invocation: proposal.invocation,
                        call_id: &proposal.call_id,
                        call: &proposal.call,
                    },
                    &self.policy.tools,
                )
                .is_ok_and(|facts| facts == self.facts)
            && c.review_policy().as_ref() == Some(&self.policy)
    }
}

pub(super) struct Pending {
    check: Arc<Check>,
    claim: Option<CommandId>,
    #[cfg(any(test, feature = "native-secrets"))]
    answer: ask::Answer,
    reply: Option<oneshot::Sender<SecretResult>>,
    changed: watch::Sender<()>,
}

impl Pending {
    fn settle(mut self, outcome: SecretResult) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(outcome);
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.changed.send_replace(());
        if let Some(reply) = self.reply.take() {
            // The owner may already have sent the request. Do not report
            // a retryable refusal after losing its final acknowledgement.
            let _ = reply.send(if self.claim.is_some() {
                SecretResult::Claimed(Status::Uncertain)
            } else {
                SecretResult::Withdrawn
            });
        }
    }
}

struct Ticket {
    coordination: Arc<Coordination>,
    check: Arc<Check>,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.retire();
    }
}

impl Ticket {
    fn retire(&self) {
        if let Some(mut state) = self.coordination.reviews.lock()
            && let Some(terminal) = state.terminal(self.check.owner)
            && terminal
                .pending
                .as_ref()
                .is_some_and(|p| Arc::ptr_eq(&p.check, &self.check))
        {
            terminal.pending = None;
        }
    }

    async fn wait(
        self,
        mut reply: oneshot::Receiver<SecretResult>,
        mut watches: Watches,
    ) -> SecretResult {
        let check = &self.check;
        let stop = check
            .relative
            .as_ref()
            .map_or(&check.work.stop, |w| &w.stop);
        loop {
            let changed = tokio::select! {
                biased;
                status = &mut reply => {
                    self.hand_back().await;
                    return status.unwrap_or(SecretResult::Claimed(Status::Uncertain));
                }
                () = check.work.stop.cancelled() => false,
                () = stop.cancelled() => false,
                () = check.cancellation.cancelled() => false,
                () = tokio::time::sleep_until(check.expires.into()) => false,
                result = any_changed(&mut watches) => result,
                // Hand edits do not publish journal events.
                () = tokio::time::sleep(Duration::from_secs(1)) => true,
            };
            if changed {
                let coordination = self.coordination.clone();
                let check = self.check.clone();
                if self
                    .coordination
                    .journal
                    .call(move |store| Ok(check.current(&coordination, store)))
                    .await
                    .unwrap_or(false)
                {
                    continue;
                }
            }
            self.retire();
            return reply
                .await
                .unwrap_or(SecretResult::Claimed(Status::Uncertain));
        }
    }
}

pub(super) type Watches = Vec<watch::Receiver<EventSequence>>;

pub(super) async fn any_changed(watches: &mut Watches) -> bool {
    // Poll all ancestors with one waker, without creating a task per chat.
    let mut changes: Vec<_> = watches.iter_mut().map(|w| Box::pin(w.changed())).collect();
    std::future::poll_fn(|cx| {
        let mut changed = false;
        for change in &mut changes {
            match change.as_mut().poll(cx) {
                std::task::Poll::Ready(Err(_)) => return std::task::Poll::Ready(false),
                std::task::Poll::Ready(Ok(_)) => changed = true,
                std::task::Poll::Pending => (),
            }
        }
        if changed {
            std::task::Poll::Ready(true)
        } else {
            std::task::Poll::Pending
        }
    })
    .await
}

enum Admission {
    Busy,
    Pending {
        ticket: Ticket,
        reply: oneshot::Receiver<SecretResult>,
        watches: Watches,
    },
}

impl Generation {
    pub(super) async fn review(
        self,
        proposal: Proposal,
        cancellation: Cancellation,
    ) -> SecretResult {
        // This terminal supports fresh entry only for its attached root.
        // A child still needs the request tool to redeem a reviewed offer.
        // Keep unsupported entry out of the terminal's pending reviews.
        if self.scope.caller().session != self.owner.root
            && matches!(&proposal.call, Call::Request(request) if request.reference.is_none())
        {
            return SecretResult::Unavailable;
        }
        let journal = self.service.coordination.journal.clone();
        let wait = journal
            .call(move |store| Ok(self.begin(store, proposal, cancellation)))
            .await;
        match wait {
            Ok(Some(Admission::Pending {
                ticket,
                reply,
                watches,
            })) => ticket.wait(reply, watches).await,
            Ok(Some(Admission::Busy)) => SecretResult::Busy,
            Ok(None) => SecretResult::Withdrawn,
            Err(_) => SecretResult::Unavailable,
        }
    }

    fn begin(
        self,
        store: &Store,
        proposal: Proposal,
        cancellation: Cancellation,
    ) -> Option<Admission> {
        if matches!(proposal.call, Call::Ask) && !self.accepts_ask() {
            return None;
        }
        let Service { coordination, work } = self.service;
        let owner = self.owner;
        let mut expires = Instant::now() + REVIEW_TIME;
        let occupied;
        let (relative, grant, publication) = {
            let mut state = coordination.reviews.lock()?;
            let terminal = state.terminal(owner)?;
            terminal.sweep();
            if !work.live() || cancellation.is_cancelled() {
                return None;
            }
            // Reject overlapping requests even if the other ticket is
            // dropped during validation. Only disclose contention to a
            // caller with a current, otherwise valid request.
            occupied = terminal.pending.is_some() || terminal.native.busy();
            match &proposal.call {
                Call::Handoff(_)
                | Call::Wait(_)
                | Call::Capture(_)
                | Call::Run(_)
                | Call::Clear(_) => return None,
                Call::Ask => (None, None, None),
                Call::Share(share) => {
                    if terminal.offers.len() >= MAX_OFFERS
                        || terminal.offers.contains_key(share.reference.label())
                    {
                        return None;
                    }
                    let publication = terminal.published.get(share.reference.label())?.clone()?;
                    (
                        Some(state.work.get(&share.recipient)?.clone()),
                        None,
                        Some(publication),
                    )
                }
                Call::Request(request) => {
                    match request
                        .reference
                        .as_ref()
                        .and_then(|r| terminal.offers.get(r.label()))
                    {
                        None => {
                            let publication = match &request.reference {
                                None => None,
                                Some(r) => Some(terminal.published.get(r.label())?.clone()?),
                            };
                            (None, None, publication)
                        }
                        Some(offer) => {
                            let g = offer.active.as_ref()?;
                            if !Arc::ptr_eq(&g.recipient, &work)
                                || g.policy != self.policy
                                || !g.live()
                            {
                                return None;
                            }
                            expires = expires.min(g.expires);
                            (Some(g.sender.clone()), Some(g.clone()), None)
                        }
                    }
                }
            }
        };
        if let Some(p) = &publication {
            expires = expires.min(p.expires);
        }
        if relative
            .as_ref()
            .is_some_and(|w| w.root != owner.root || !w.live())
        {
            return None;
        }
        let facts = store
            .secret_facts(
                SecretInvocation {
                    caller: work.participant,
                    relative: relative.as_ref().map(|r| r.participant),
                    invocation: proposal.invocation,
                    call_id: &proposal.call_id,
                    call: &proposal.call,
                },
                &self.policy.tools,
            )
            .ok()?;
        if !facts.matches_scope(&self.scope)
            || facts.relative_actor().map(|a| a.branch) != relative.as_ref().map(|w| w.branch)
            || grant
                .as_ref()
                .is_some_and(|g| !facts.matches_grant(&g.facts))
        {
            return None;
        }
        let prompt = Prompt::new(&proposal, &facts, grant, owner)?;
        // Install subscriptions before the authoritative read. The sole
        // journal owner cannot process another mutation in this job.
        let watches = facts
            .ancestors()
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .map(|s| coordination.journal.watch_commits(s))
            .collect();
        let check = Arc::new(Check {
            publication,
            owner,
            work,
            relative,
            facts,
            proposal,
            prompt,
            policy: self.policy,
            expires,
            cancellation,
        });
        if !check.current(&coordination, store) {
            return None;
        }
        let (send, reply) = oneshot::channel();
        {
            let mut state = coordination.reviews.lock()?;
            let terminal = state.terminal(owner)?;
            if !check.live() {
                return None;
            }
            if occupied || terminal.pending.is_some() || terminal.native.busy() {
                return Some(Admission::Busy);
            }
            #[cfg(any(test, feature = "native-secrets"))]
            if let Prompt::Ask(request) = &check.prompt
                && (!terminal.vault.has_room() || !terminal.native.begin_ask(request.invocation))
            {
                return None;
            }
            terminal.pending = Some(Pending {
                #[cfg(any(test, feature = "native-secrets"))]
                answer: ask::Answer::Waiting,
                check: check.clone(),
                claim: None,
                reply: Some(send),
                changed: terminal.changed.clone(),
            });
        }
        Some(Admission::Pending {
            ticket: Ticket {
                coordination,
                check,
            },
            reply,
            watches,
        })
    }
}

impl Prompt {
    fn new(
        proposal: &Proposal,
        facts: &SecretFacts,
        grant: Option<Arc<Grant>>,
        owner: Owner,
    ) -> Option<Self> {
        let actor = facts.actor();
        let (from, recipient, purpose, action) = match &proposal.call {
            #[cfg(any(test, feature = "native-secrets"))]
            Call::Ask => {
                let ask = quip_types::secret_use::NativeAsk {
                    attachment: owner.attachment,
                    actor,
                    invocation: proposal.invocation,
                    snapshot: CommandId::new(),
                };
                return ask.valid().then_some(Self::Ask(ask));
            }
            #[cfg(not(any(test, feature = "native-secrets")))]
            Call::Ask => return None,
            Call::Handoff(_) | Call::Wait(_) | Call::Capture(_) | Call::Run(_) | Call::Clear(_) => {
                return None;
            }
            Call::Share(share) => (
                actor,
                facts.relative_actor()?,
                ReviewPurpose::Offer(share.reference.clone()),
                &share.action,
            ),
            Call::Request(request) => match (grant, &request.reference) {
                (None, None) => (actor, actor, ReviewPurpose::Entry, &request.action),
                (None, Some(r)) => (
                    actor,
                    actor,
                    ReviewPurpose::Selected(r.clone()),
                    &request.action,
                ),
                (Some(g), Some(r)) => (
                    facts.relative_actor()?,
                    actor,
                    ReviewPurpose::Redeem {
                        reference: r.clone(),
                        offer: g.facts.invocation,
                    },
                    &request.action,
                ),
                _ => return None,
            },
        };
        let Operation::LatestWorkflowRun { repository } = action;
        let review = Review {
            from,
            recipient,
            purpose,
            invocation: proposal.invocation,
            repository: repository.clone(),
            snapshot: CommandId::new(),
        };
        review
            .valid(owner.root)
            .then(|| Self::GitHub(Box::new(review)))
    }
}

pub(super) fn remaining_ms(expires: Instant, now: Instant) -> Option<u64> {
    let ms = u64::try_from(expires.checked_duration_since(now)?.as_millis()).ok()?;
    (1..=MAX_REVIEW_MS).contains(&ms).then_some(ms)
}

impl Terminal {
    // Called under the registry lock after validating the same pending
    // check. Retire a fractional last millisecond before spending a claim.
    fn timed_review(&mut self) -> Option<Box<TimedReview>> {
        let check = &self.pending.as_ref()?.check;
        let Some(remaining_ms) = remaining_ms(check.expires, Instant::now()) else {
            self.pending = None;
            return None;
        };
        Some(Box::new(TimedReview {
            review: check.review()?.clone(),
            remaining_ms,
        }))
    }

    pub(super) fn sweep(&mut self) {
        let mut changed = false;
        for record in self.published.values_mut() {
            if record.as_ref().is_some_and(|p| !p.live()) {
                *record = None;
                changed = true;
            }
        }
        for offer in self.offers.values_mut() {
            if offer.active.as_ref().is_some_and(|g| !g.live()) {
                offer.active = None;
                changed = true;
            }
        }
        if changed {
            self.changed.send_replace(());
        }
    }
}

impl Coordination {
    // Run on the same journal owner as mutations to the branch, permissions
    // and assignments. Never hold the registry across a database read.
    pub(super) fn respond(&self, store: &Store, owner: Owner, message: Exchange) -> Option<Reply> {
        #[cfg(any(test, feature = "native-secrets"))]
        if matches!(
            message,
            Exchange::InspectUse { .. } | Exchange::ApproveUse { .. } | Exchange::DeclineUse { .. }
        ) {
            return self.respond_use(store, owner, message);
        }
        #[cfg(any(test, feature = "native-secrets"))]
        if matches!(
            message,
            Exchange::InspectAsk { .. }
                | Exchange::AnswerAsk { .. }
                | Exchange::CommitAsk { .. }
                | Exchange::DeclineAsk { .. }
        ) {
            return self.respond_ask(store, owner, message);
        }
        if let Exchange::Publish {
            selection,
            references,
            ..
        } = message
        {
            return self.publish(store, owner, *selection, references);
        }
        if let Exchange::Poll { references, .. } = message {
            return self.poll_reviews(store, owner, &references);
        }
        let check = {
            let mut state = self.reviews.lock()?;
            let terminal = state.terminal(owner)?;
            terminal.sweep();
            terminal.pending.as_ref()?.check.clone()
        };
        let current = check.current(self, store);
        let mut state = self.reviews.lock()?;
        let terminal = state.terminal(owner)?;
        let pending = terminal.pending.as_mut()?;
        if !Arc::ptr_eq(&pending.check, &check) {
            return None;
        }
        if !current || !check.live() {
            terminal.pending = None;
            return None;
        }
        let review = check.review()?;
        let id = review.snapshot;
        match message {
            Exchange::Check {
                snapshot,
                correlation,
                ..
            } if id == snapshot && pending.claim == Some(correlation) => Some(Reply::Active {
                snapshot,
                correlation,
            }),
            Exchange::Decline {
                snapshot, reason, ..
            } if id == snapshot && pending.claim.is_none() => {
                use quip_types::secret_use::NonUse;
                // TLS setup can fail after the terminal has irreversibly
                // reserved the slot but before it can request a claim.
                if reason == NonUse::Unavailable {
                    terminal.spend(&check)?;
                }
                terminal.pending.take()?.settle(match reason {
                    NonUse::Declined => SecretResult::Declined,
                    NonUse::Unavailable => SecretResult::Unavailable,
                });
                Some(Reply::Recorded)
            }
            Exchange::Claim {
                snapshot,
                correlation,
                ..
            } if id == snapshot
                && pending.claim.is_none()
                && correlation.0.get_version_num() == 7 =>
            {
                let review = terminal.timed_review()?;
                terminal.spend(&check)?;
                terminal.pending.as_mut()?.claim = Some(correlation);
                Some(Reply::Claimed {
                    review,
                    correlation,
                })
            }
            Exchange::Finish {
                snapshot,
                correlation,
                outcome,
                ..
            } if id == snapshot && pending.claim == Some(correlation) => {
                match (&review.purpose, outcome) {
                    (ReviewPurpose::Offer(reference), Status::Offered) => {
                        let grant = Grant {
                            facts: check.facts.clone(),
                            publication: check.publication.clone()?,
                            sender: check.work.clone(),
                            recipient: check.relative.clone()?,
                            expires: check.expires,
                            policy: check.policy.clone(),
                        };
                        if !grant.live() {
                            return None;
                        }
                        terminal.offers.insert(
                            reference.label().to_owned(),
                            Offer {
                                receipt: observation::Receipt::new(&grant),
                                active: Some(Arc::new(grant)),
                            },
                        );
                    }
                    (_, Status::Refused | Status::Unavailable | Status::Uncertain) => (),
                    (ReviewPurpose::Offer(_), _) | (_, Status::Offered) => return None,
                    _ => (),
                }
                terminal
                    .pending
                    .take()?
                    .settle(SecretResult::Claimed(outcome));
                Some(Reply::Recorded)
            }
            _ => None,
        }
    }
}
