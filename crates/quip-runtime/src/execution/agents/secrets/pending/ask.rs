//! One fresh, private answer on the promoted root turn. A completed
//! transfer still needs a separate commit from the attached terminal.
use super::*;
use quip_secrets::active::{MAX_BYTES, ProtectedBytes};
use quip_types::secret_use::{NativeAsk, Reference};
use std::num::NonZeroU64;

pub(super) enum Answer {
    Waiting,
    Receiving(u32),
    Staged(ProtectedBytes),
}

impl Coordination {
    // Run on the journal owner for every transition, including the raw body.
    // An empty inspection may race admission or cancellation. A stale write
    // must never address a new request, even on the same turn.
    fn with_ask<T>(
        &self,
        store: &Store,
        owner: Owner,
        empty: Option<T>,
        apply: impl FnOnce(&mut Terminal, NativeAsk, u64) -> Option<T>,
    ) -> Option<T> {
        let check = {
            let mut state = self.reviews.lock()?;
            let terminal = state.terminal(owner)?;
            let Some(pending) = &terminal.pending else {
                return empty;
            };
            pending.check.clone()
        };
        let Prompt::Ask(ask) = &check.prompt else {
            return empty;
        };
        let current = check.current(self, store);
        let mut state = self.reviews.lock()?;
        let registered = state
            .work
            .get(&ask.actor.session)
            .is_some_and(|work| work.native && Arc::ptr_eq(work, &check.work));
        let terminal = state.terminal(owner)?;
        let Some(pending) = &terminal.pending else {
            return empty;
        };
        if !Arc::ptr_eq(&pending.check, &check) {
            return empty;
        }
        let remaining = remaining_ms(check.expires, Instant::now());
        if !current
            || !registered
            || !check.live()
            || remaining.is_none()
            || pending
                .reply
                .as_ref()
                .is_none_or(oneshot::Sender::is_closed)
            || !terminal.vault.has_room()
        {
            terminal.pending = None;
            return empty;
        }
        apply(terminal, *ask, remaining?)
    }

    pub(super) fn respond_ask(
        &self,
        store: &Store,
        owner: Owner,
        message: Exchange,
    ) -> Option<Reply> {
        let empty = matches!(message, Exchange::InspectAsk { .. }).then_some(Reply::Asked {
            ask: None,
            remaining_ms: 0,
        });
        self.with_ask(store, owner, empty, |terminal, current, remaining_ms| {
            let pending = terminal.pending.as_mut()?;
            match message {
                Exchange::InspectAsk { .. } => Some(Reply::Asked {
                    ask: Some(current),
                    remaining_ms,
                }),
                Exchange::AnswerAsk { ask, length }
                    if ask == current
                        && matches!(pending.answer, Answer::Waiting)
                        && (1..=MAX_BYTES).contains(&(length as usize)) =>
                {
                    pending.answer = Answer::Receiving(length);
                    Some(Reply::ReceiveAnswer { ask, length })
                }
                Exchange::DeclineAsk { ask } if ask == current => {
                    terminal.pending.take()?.settle(SecretResult::Declined);
                    Some(Reply::Recorded)
                }
                Exchange::CommitAsk { ask }
                    if ask == current && matches!(pending.answer, Answer::Staged(_)) =>
                {
                    terminal.commit_answer()
                }
                _ => None,
            }
        })
    }

    pub(in super::super) fn stage_answer(
        &self,
        store: &Store,
        owner: Owner,
        ask: NativeAsk,
        value: ProtectedBytes,
    ) -> Option<()> {
        self.with_ask(store, owner, None, |terminal, current, _| {
            if current != ask {
                return None;
            }
            let answer = &mut terminal.pending.as_mut()?.answer;
            let Answer::Receiving(length) = answer else {
                return None;
            };
            if *length as usize != value.len()
                || value.contains(&0)
                || std::str::from_utf8(&value).is_err()
            {
                terminal.pending = None;
                return None;
            }
            *answer = Answer::Staged(value);
            Some(())
        })
    }
}

impl Terminal {
    fn commit_answer(&mut self) -> Option<Reply> {
        let mut pending = self.pending.take()?;
        let Answer::Staged(value) = std::mem::replace(&mut pending.answer, Answer::Waiting) else {
            return None;
        };
        let id = CommandId::new();
        let reference = Reference::new(id, NonZeroU64::MIN);
        if !self.native.remember(&reference) {
            return None;
        }
        let creator = direct::Creator::root(self.owner);
        self.vault.insert(reference.clone(), value).ok()?;
        self.grants.insert(reference.label().to_owned(), creator);
        // The registry lock prevents use before the original waiter accepts
        // the result. Roll back if the waiter disappeared during insertion.
        if !pending.check.live()
            || !pending
                .reply
                .take()
                .is_some_and(|reply| reply.send(SecretResult::Entered(id)).is_ok())
        {
            self.clear_native(creator, &reference);
            return None;
        }
        Some(Reply::Recorded)
    }
}
