//! A started tool can prompt exactly once, on its original turn and
//! attachment. Keep both peers and the sole input reader until receipt.
use super::*;
use crate::terminal::input::Buffer;
use quip_types::{
    ToolInvocationId,
    secret_use::{NativeAsk, NativeUse},
};

#[derive(Clone, Copy)]
enum Offer<'a> {
    Entry(NativeAsk),
    Command(&'a NativeUse),
}

enum Decision {
    Decline,
    Provide(Buffer),
    AllowOnce,
}

impl Offer<'_> {
    fn matches(self, expected: (Actor, ToolInvocationId)) -> bool {
        match self {
            Self::Entry(ask) => (ask.actor, ask.invocation) == expected,
            Self::Command(review) => (review.parent(), review.invocation) == expected,
        }
    }

    fn snapshot(self) -> CommandId {
        match self {
            Self::Entry(ask) => ask.snapshot,
            Self::Command(review) => review.snapshot,
        }
    }
}

async fn inspect_command(
    binding: &ReviewBinding,
    socket: &mut Client,
    attachment: CommandId,
) -> Result<Option<(NativeUse, Instant)>, Rejected> {
    if !binding.current(socket) {
        return Err(Rejected);
    }
    let started = now();
    let response = timeout(CLAIM_TIME, socket.inspect_use(attachment))
        .await
        .map_err(|_| Rejected)?
        .map_err(|_| Rejected)?;
    if !binding.current(socket) {
        return Err(Rejected);
    }
    let Some((review, remaining_ms)) = response else {
        return Ok(None);
    };
    if !review.valid()
        || review.attachment != attachment
        || !(1..=MAX_REVIEW_MS).contains(&remaining_ms)
    {
        return Err(Rejected);
    }
    let end = started + Duration::from_millis(remaining_ms);
    (now() < end).then_some(Some((review, end))).ok_or(Rejected)
}

impl CommandClient {
    fn current_turn(&self, actor: Actor) -> bool {
        actor.valid()
            && actor.root == actor.session
            && actor.session == self.binding.branch.session_id
            && actor.branch == self.binding.branch.id
            && actor.lease.epoch == 1
            && self.history.latest == Some(actor.lease.run_id)
            && !self.binding.cancelled.is_cancelled()
    }

    pub(crate) fn may_answer(&self, actor: Actor, invocation: ToolInvocationId) -> bool {
        self.current_turn(actor)
            && !invocation.0.is_nil()
            && !self.history.asked.contains(&invocation)
    }

    // A child call does not appear in the parent transcript. Read only
    // public proposal metadata, and only during our approved root run.
    pub(crate) async fn pending_use(
        &mut self,
        actor: Actor,
        ready: impl FnOnce(&NativeUse) -> Result<bool, Rejected>,
    ) -> Result<Option<(NativeUse, Instant)>, Rejected> {
        if !self.current_turn(actor) {
            return Ok(None);
        }
        let Some((review, mut expires)) =
            inspect_command(&self.binding, &mut self.socket, self.attachment).await?
        else {
            self.history.deferred = None;
            return Ok(None);
        };
        if review.parent() != actor
            || !self.may_answer(actor, review.invocation)
            || self.history.snapshots.contains(&review.snapshot)
        {
            return Err(Rejected);
        }
        // A primary refresh can lag behind the private socket. No consent
        // or keys are collected while waiting. Reinspect on the next update
        // and never extend the first deadline or substitute another call.
        if let Some(previous) = self.history.deferred.take() {
            if previous.0 != review {
                return Err(Rejected);
            }
            expires = expires.min(previous.1);
        }
        if now() >= expires {
            return Err(Rejected);
        }
        if !ready(&review)? {
            self.history.deferred = Some(Box::new((review, expires)));
            return Ok(None);
        }
        Ok(Some((review, expires)))
    }

    pub(crate) async fn answer(
        self,
        actions: &mpsc::Sender<Action>,
        draft: CommandDraft<'_>,
        expected: (Actor, ToolInvocationId),
        command: Option<(&NativeUse, Instant)>,
        paint: impl FnMut(&[String]) -> Result<(), Rejected>,
    ) -> Result<(Self, bool), Rejected> {
        if !self.may_answer(expected.0, expected.1)
            || self.history.asked.len() >= MAX_SNAPSHOTS
            || draft.branch.id != expected.0.branch
            || draft.branch.session_id != expected.0.session
            || self
                .history
                .revision
                .is_none_or(|r| draft.branch.context_revision <= r)
            || !self
                .history
                .origin
                .as_ref()
                .is_some_and(|origin| origin.ptr_eq(&draft.input.origin()))
        {
            return Err(Rejected);
        }
        let Self {
            binding,
            socket,
            attachment,
            history,
        } = self;
        let mut channel = Attached {
            binding: &binding,
            socket,
            attachment,
            native: history,
        };
        let owner = &binding.cancelled;
        let mut screen = Screen::new(draft.input, draft.focus, draft.output, draft.view);
        let review = command.map(|(review, _)| review);
        let (offer, mut expires) = screen
            .native(owner)?
            .run(async {
                binding
                    .checkpoint(&mut channel.socket)
                    .await
                    .ok_or(Rejected)?;
                if !binding
                    .verify_ask(actions, draft.branch, expected.0.lease, expected.1, review)
                    .await
                {
                    return Err(Rejected);
                }
                if let Some((review, expires)) = command {
                    let offer = Offer::Command(review);
                    return Ok((offer, channel.recheck(offer, expires).await?));
                }
                // A started tool may still be waiting for the journal owner
                // to publish its one-shot prompt. Only wait on this active call.
                await_offer(async || channel.inspect().await)
                    .await
                    .map(|(ask, end)| (Offer::Entry(ask), end))
            })
            .await??;
        if !offer.matches(expected)
            || !channel.native.asked.insert(expected.1)
            || !channel.native.snapshots.insert(offer.snapshot())
        {
            return Err(Rejected);
        }
        let (mut guard, value) = {
            let read = async move {
                match offer {
                    Offer::Entry(ask) => {
                        let (guard, answer) = screen
                            .answer(owner, ask, expires, draft.editor, &draft.field, paint)
                            .await?;
                        Ok((guard, answer.map_or(Decision::Decline, Decision::Provide)))
                    }
                    Offer::Command(review) => {
                        let (guard, allow) = screen
                            .review_use(owner, review, expires, draft.editor, &draft.field, paint)
                            .await?;
                        Ok((
                            guard,
                            if allow {
                                Decision::AllowOnce
                            } else {
                                Decision::Decline
                            },
                        ))
                    }
                }
            };
            tokio::pin!(read);
            loop {
                tokio::select! {
                    biased;
                    () = owner.cancelled() => return Err(Rejected),
                    () = tokio::time::sleep_until(expires.into()) => return Err(Rejected),
                    () = sleep(HEALTH_CHECK) => {
                        // Keep reading focus and cancellation events while the
                        // journal owner checks that the prompt is still current.
                        let probe = channel.recheck(offer, expires);
                        tokio::pin!(probe);
                        match observe(owner, expires, &mut read, &mut probe).await? {
                            Progress::Checked(end) => expires = end,
                            Progress::Decision((mut guard, value)) => {
                                // Finish the exact pending exchange. Dropping it
                                // would also close the dedicated connection.
                                expires = guard.native()?.run(&mut probe).await??;
                                break (guard, value);
                            }
                        }
                    },
                    decision = &mut read => break decision?,
                }
            }
        };

        let mut native = guard.native()?;
        let hold = native
            .run(binding.hold_ask(actions, draft.branch, expected.0.lease, expected.1, review))
            .await?
            .ok_or(Rejected)?;
        let expires = native.run(channel.recheck(offer, expires)).await??;
        let approved = !matches!(value, Decision::Decline);
        let Attached {
            mut socket,
            native: history,
            ..
        } = channel;
        let binding_ref = &binding;
        let socket = tokio::time::timeout_at(
            expires.into(),
            native.transfer(|check| async move {
                let inspection = binding_ref.checkpoint(&mut socket).await.ok_or(Rejected)?;
                if !check.confirm().await || !binding_ref.current(&socket) || now() >= expires {
                    return Err(Rejected);
                }
                match (offer, value) {
                    (Offer::Entry(ask), Decision::Provide(body)) => {
                        socket
                            .answer_ask(ask, body.as_bytes(), || async {
                                inspection.confirm().await
                                    && check.confirm().await
                                    && !owner.is_cancelled()
                                    && now() < expires
                            })
                            .await
                            .map_err(|_| Rejected)?;
                    }
                    (Offer::Entry(ask), Decision::Decline) => {
                        socket.decline_ask(ask).await.map_err(|_| Rejected)?
                    }
                    (Offer::Command(review), Decision::AllowOnce | Decision::Decline) => {
                        if !inspection.confirm().await
                            || !check.confirm().await
                            || !binding_ref.current(&socket)
                            || owner.is_cancelled()
                            || now() >= expires
                        {
                            return Err(Rejected);
                        }
                        if approved {
                            socket.approve_use(review).await
                        } else {
                            socket.decline_use(review).await
                        }
                        .map_err(|_| Rejected)?;
                    }
                    _ => return Err(Rejected),
                }
                binding_ref.checkpoint(&mut socket).await.ok_or(Rejected)?;
                Ok(socket)
            }),
        )
        .await
        .map_err(|_| Rejected)???;
        guard.current()?;
        if !hold.finish() {
            return Err(Rejected);
        }
        guard.finish_answer()?;
        Ok((
            Self {
                binding,
                socket,
                attachment,
                history,
            },
            approved,
        ))
    }
}

impl Attached<'_> {
    async fn inspect(&mut self) -> Result<Option<(NativeAsk, Instant)>, Rejected> {
        let started = now();
        let reply = timeout(CLAIM_TIME, self.socket.inspect_ask(self.attachment))
            .await
            .map_err(|_| Rejected)?
            .map_err(|_| Rejected)?;
        if !self.binding.current(&self.socket) {
            return Err(Rejected);
        }
        let Some((ask, remaining_ms)) = reply else {
            return Ok(None);
        };
        if !ask.valid()
            || ask.attachment != self.attachment
            || !(1..=MAX_REVIEW_MS).contains(&remaining_ms)
        {
            return Err(Rejected);
        }
        let expires = started + Duration::from_millis(remaining_ms);
        if now() >= expires {
            return Err(Rejected);
        }
        Ok(Some((ask, expires)))
    }

    async fn recheck(&mut self, offer: Offer<'_>, expires: Instant) -> Result<Instant, Rejected> {
        let ask = match offer {
            Offer::Command(review) => {
                let (current, end) = tokio::time::timeout_at(
                    expires.into(),
                    inspect_command(self.binding, &mut self.socket, self.attachment),
                )
                .await
                .map_err(|_| Rejected)??
                .ok_or(Rejected)?;
                return (&current == review && now() < expires.min(end))
                    .then_some(expires.min(end))
                    .ok_or(Rejected);
            }
            Offer::Entry(ask) => ask,
        };
        let (current, end) = tokio::time::timeout_at(expires.into(), self.inspect())
            .await
            .map_err(|_| Rejected)??
            .ok_or(Rejected)?;
        (current == ask && now() < expires)
            .then_some(expires.min(end))
            .ok_or(Rejected)
    }
}

async fn await_offer<T>(
    mut inspect: impl AsyncFnMut() -> Result<Option<T>, Rejected>,
) -> Result<T, Rejected> {
    let deadline = now() + CLAIM_TIME;
    let mut delay = Duration::from_millis(50);
    tokio::time::timeout_at(deadline.into(), async {
        loop {
            if let Some(offer) = inspect().await? {
                return (now() < deadline).then_some(offer).ok_or(Rejected);
            }
            sleep(delay).await;
            delay = (delay * 2).min(HEALTH_CHECK);
            if now() >= deadline {
                return Err(Rejected);
            }
        }
    })
    .await
    .map_err(|_| Rejected)?
}

enum Progress<T> {
    Checked(Instant),
    Decision(T),
}

async fn observe<T>(
    owner: &CancellationToken,
    expires: Instant,
    read: impl Future<Output = Result<T, Rejected>>,
    check: impl Future<Output = Result<Instant, Rejected>>,
) -> Result<Progress<T>, Rejected> {
    tokio::select! {
        biased;
        () = owner.cancelled() => Err(Rejected),
        () = tokio::time::sleep_until(expires.into()) => Err(Rejected),
        end = check => Ok(Progress::Checked(end?)),
        result = read => Ok(Progress::Decision(result?)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn admission_can_arrive_after_a_delayed_journal_read_but_not_after_the_deadline() {
        let start = now();
        let result =
            await_offer(async || Ok((now() >= start + Duration::from_millis(300)).then_some(42)))
                .await;
        assert_eq!(result, Ok(42));
        assert!(now() < start + CLAIM_TIME);
        let start = now();
        assert!(await_offer(async || Ok(None::<()>)).await.is_err());
        assert!(now() >= start + CLAIM_TIME);
        let start = now();
        assert!(
            await_offer(async || Err::<Option<()>, _>(Rejected))
                .await
                .is_err()
        );
        assert_eq!(now(), start);
    }

    #[tokio::test(start_paused = true)]
    async fn focus_loss_and_revocation_interrupt_a_stalled_inspection() {
        for revoke in [true, false] {
            let owner = CancellationToken::new();
            let end = now() + CLAIM_TIME;
            let read = async {
                sleep(Duration::from_millis(200)).await;
                if revoke {
                    owner.cancel();
                    std::future::pending::<()>().await;
                }
                // The sole input reader reports a focus change.
                Err::<(), _>(Rejected)
            };
            assert!(
                observe(&owner, end, read, std::future::pending())
                    .await
                    .is_err()
            );
            assert!(now() < end);
        }
    }
}
