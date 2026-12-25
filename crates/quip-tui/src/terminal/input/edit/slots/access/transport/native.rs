//! The foreground sender owns its dedicated socket through the
//! foreground check after each operation. Failures always drop it.
use super::super::submission::{Confirmation, Screen, Submission};
use super::*;
use crate::{editor::Editor, terminal::foreground::Native};
use crate::{
    network::{Action, PrimaryHold},
    terminal::{
        foreground::Focus,
        input::{Input, ReviewView},
    },
};
use quip_types::{Branch, NodeId, Revision, RunId, secret_use::NativeBatch};
use std::{os::fd::OwnedFd, sync::Weak};
use tokio::sync::mpsc;

mod ask;

pub(in super::super) enum Observer<'a> {
    #[cfg(test)]
    Direct(&'a mut Client),
    Primary(&'a mpsc::Sender<Action>),
}

/// Keep the exact primary and dedicated peer together between turns.
/// Every exit without a verified receipt retires the entire channel.
pub(crate) struct CommandClient {
    binding: Box<ReviewBinding>,
    socket: Client,
    attachment: CommandId,
    history: History,
}

pub(crate) struct CommandDraft<'a> {
    pub(crate) input: &'a mut Input,
    pub(crate) focus: &'a mut Focus,
    pub(crate) output: &'a OwnedFd,
    pub(crate) view: ReviewView,
    pub(crate) branch: &'a Branch,
    pub(crate) editor: &'a Editor,
    pub(crate) field: Field,
}

impl CommandClient {
    pub(crate) async fn attach(
        paths: RuntimePaths,
        binding: Box<ReviewBinding>,
    ) -> Result<Self, Rejected> {
        let Attached {
            socket,
            attachment,
            native: history,
            ..
        } = Attached::open(&paths, &binding).await?;
        Ok(Self {
            binding,
            socket,
            attachment,
            history,
        })
    }

    pub(crate) async fn confirm(
        self,
        actions: &mpsc::Sender<Action>,
        draft: CommandDraft<'_>,
        paint: impl FnOnce(&[String]) -> Result<(), Rejected>,
        submitting: &std::sync::atomic::AtomicBool,
    ) -> Result<(Self, quip_types::Run), Rejected> {
        let Self {
            binding,
            socket,
            attachment,
            history,
        } = self;
        let channel = Attached {
            binding: &binding,
            socket,
            attachment,
            native: history,
        };
        let CommandDraft {
            input,
            focus,
            output,
            view,
            branch,
            editor,
            field,
        } = draft;
        let run = RunId::new();
        let screen = Screen::new(input, focus, output, view);
        let prompt = channel
            .present(
                Observer::Primary(actions),
                screen,
                Draft {
                    branch,
                    run,
                    editor,
                    field,
                },
                paint,
            )
            .await?;
        let (
            Attached {
                socket,
                attachment,
                native: history,
                ..
            },
            batch,
            response,
        ) = prompt.submit_observed(editor, Some(submitting)).await?;
        let ServerResult::Command(receipt) = response else {
            return Err(Rejected);
        };
        let quip_types::CommandResult::Run(accepted) = receipt.result else {
            return Err(Rejected);
        };
        if receipt.command_id != batch.command
            || accepted.id != run
            || accepted.branch_id != branch.id
            || accepted.session_id != branch.session_id
            || accepted.epoch != 1
            || binding.cancelled.is_cancelled()
        {
            return Err(Rejected);
        }
        Ok((
            Self {
                binding,
                socket,
                attachment,
                history,
            },
            accepted,
        ))
    }
}

#[derive(Default)]
pub(super) struct History {
    origin: Option<Weak<()>>,
    revision: Option<Revision>,
    submitted: Vec<Reference>,
    runs: HashSet<RunId>,
    latest: Option<RunId>,
    asked: HashSet<quip_types::ToolInvocationId>,
    snapshots: HashSet<CommandId>,
    deferred: Option<Box<(quip_types::secret_use::NativeUse, Instant)>>,
}

impl History {
    fn accepts(&self, original: &Branch, current: &Branch, reader: &Weak<()>, run: RunId) -> bool {
        current.id == original.id
            && current.session_id == original.session_id
            && !self.runs.contains(&run)
            && match (&self.origin, self.revision) {
                (None, None) => {
                    original == current && self.submitted.is_empty() && self.runs.is_empty()
                }
                (Some(origin), Some(previous)) => {
                    origin.ptr_eq(reader)
                        && current.context_revision > previous
                        // Generated secrets have no typed entries. The receipt,
                        // never the presence of a label, proves a prior turn.
                        && !self.runs.is_empty()
                }
                _ => false,
            }
    }

    fn record(&mut self, batch: &NativeBatch, reader: Weak<()>) {
        self.deferred = None;
        self.origin = Some(reader);
        self.revision = Some(batch.revision);
        self.runs.insert(batch.run);
        self.latest = Some(batch.run);
        self.submitted
            .extend(batch.entries.iter().map(|e| e.reference.clone()));
    }
}

pub(in super::super) struct Draft<'a> {
    pub(in super::super) branch: &'a Branch,
    pub(in super::super) run: RunId,
    pub(in super::super) field: Field,
    pub(in super::super) editor: &'a Editor,
}

/// Keep the dedicated socket, verified destination and reader together.
/// Neither a consent receipt nor a staged submission escapes this owner.
pub(in super::super) struct Prompt<'a, 'b> {
    channel: Attached<'b>,
    observer: Observer<'a>,
    branch: Branch,
    origin: Weak<()>,
    decision: Confirmation<'a>,
}

impl<'b> Prompt<'_, 'b> {
    #[cfg(test)]
    pub(in super::super) async fn submit(
        self,
        editor: &Editor,
    ) -> Result<(Attached<'b>, NativeBatch, ServerResult), Rejected> {
        self.submit_observed(editor, None).await
    }

    async fn submit_observed(
        mut self,
        editor: &Editor,
        submitting: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<(Attached<'b>, NativeBatch, ServerResult), Rejected> {
        let (mut guard, submission) = self.decision.confirm(editor).await?;
        let mut native = guard.native()?;
        let hold = native
            .run(self.channel.verify(&mut self.observer, &self.branch, true))
            .await??;
        let batch = submission.batch().clone();
        let (mut channel, result) = self
            .channel
            .submit(&mut native, submission, submitting)
            .await?;
        guard.current()?;
        // Release synchronously after the dedicated receipt, peer and
        // foreground checks. No await separates this from the UI applying
        // the receipt. Dropping an unfinished hold revokes the binding.
        if hold.is_some_and(|hold| !hold.finish()) {
            return Err(Rejected);
        }
        // Client::submit_native validates the one-shot receipt and run.
        channel.native.record(&batch, self.origin);
        Ok((channel, batch, result))
    }
}

impl<'b> Attached<'b> {
    // The dedicated socket permits no branch reads. Inspect the live chat
    // on the primary before drawing and again after the fresh press.
    async fn verify(
        &mut self,
        observer: &mut Observer<'_>,
        expected: &Branch,
        final_check: bool,
    ) -> Result<Option<PrimaryHold>, Rejected> {
        let binding = self.binding;
        binding.checkpoint(&mut self.socket).await.ok_or(Rejected)?;
        match observer {
            #[cfg(test)]
            Observer::Direct(client) => self.verify_direct(client, expected).await,
            Observer::Primary(actions) => {
                let hold = if final_check {
                    Some(
                        crate::network::hold_primary(actions, binding, expected)
                            .await
                            .ok_or(Rejected)?,
                    )
                } else if crate::network::verify_primary(actions, binding, expected).await {
                    None
                } else {
                    return Err(Rejected);
                };
                binding
                    .current(&self.socket)
                    .then_some(hold)
                    .ok_or(Rejected)
            }
        }
    }

    #[cfg(test)]
    async fn verify_direct(
        &self,
        observer: &mut Client,
        expected: &Branch,
    ) -> Result<Option<PrimaryHold>, Rejected> {
        let binding = self.binding;
        timeout(CLAIM_TIME, async {
            if !binding.current(observer) {
                return Err(Rejected);
            }
            let ServerResult::Session(chat) = observer
                .request(ClientAction::GetSession {
                    session_id: expected.session_id,
                })
                .await
                .map_err(|_| Rejected)?
            else {
                return Err(Rejected);
            };
            if chat.id != expected.session_id
                || chat.active_branch != expected.id
                || chat.root_id != chat.id
                || chat.archived
                || chat.parent_id.is_some()
                || chat.metadata_revision != binding.metadata
                || chat.environment_revision() != binding.environment
                || !binding.current(observer)
            {
                return Err(Rejected);
            }
            let ServerResult::Branch(branch) = observer
                .request(ClientAction::GetBranch {
                    branch_id: expected.id,
                })
                .await
                .map_err(|_| Rejected)?
            else {
                return Err(Rejected);
            };
            if &branch != expected || !binding.current(observer) || !binding.current(&self.socket) {
                return Err(Rejected);
            }
            Ok(None)
        })
        .await
        .map_err(|_| Rejected)?
    }

    pub(in super::super) async fn present<'a>(
        mut self,
        mut observer: Observer<'a>,
        mut screen: Screen<'a>,
        draft: Draft<'_>,
        draw: impl FnOnce(&[String]) -> Result<(), Rejected>,
    ) -> Result<Prompt<'a, 'b>, Rejected> {
        let binding = self.binding;
        let origin = screen.origin();
        if !self
            .native
            .accepts(&binding.branch, draft.branch, &origin, draft.run)
        {
            return Err(Rejected);
        }
        let _ = screen
            .native(&binding.cancelled)?
            .run(self.verify(&mut observer, draft.branch, false))
            .await??;
        let batch = NativeBatch {
            attachment: self.attachment,
            batch: CommandId::new(),
            command: CommandId::new(),
            run: draft.run,
            root: draft.branch.session_id,
            branch: draft.branch.id,
            revision: draft.branch.context_revision,
            prompt: NodeId::new(),
            entries: Vec::new(),
        };
        let decision = Confirmation::present(
            screen,
            &binding.cancelled,
            batch,
            self.native
                .revision
                .map(|_| self.native.submitted.as_slice()),
            draft.field,
            draft.editor,
            draw,
        )
        .await?;
        Ok(Prompt {
            channel: self,
            observer,
            branch: draft.branch.clone(),
            origin,
            decision,
        })
    }

    async fn submit(
        self,
        native: &mut Native<'_>,
        submission: Submission,
        submitting: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<(Self, ServerResult), Rejected> {
        let Self {
            mut socket,
            binding,
            attachment,
            native: history,
        } = self;
        let batch = submission.batch();
        if batch.attachment != attachment
            || batch.root != binding.branch.session_id
            || batch.branch != binding.branch.id
        {
            return Err(Rejected);
        }
        let (mut socket, inspection, submission) = native
            .transfer(|check| async move {
                let inspection = binding.checkpoint(&mut socket).await.ok_or(Rejected)?;
                if !check.confirm().await || !binding.current(&socket) {
                    return Err(Rejected);
                }
                let submission = submission
                    .stage(&mut socket, || async {
                        inspection.confirm().await
                            && check.confirm().await
                            && !binding.cancelled.is_cancelled()
                    })
                    .await?;
                if !binding.current(&socket) {
                    return Err(Rejected);
                }
                Ok((socket, inspection, submission))
            })
            .await??;

        // Submit must be the very next frame. A lost receipt or failed
        // post-submit recheck is ambiguous, never a reason to retry.
        native
            .transfer(|check| async move {
                if !inspection.confirm().await
                    || !check.confirm().await
                    || !binding.current(&socket)
                {
                    return Err(Rejected);
                }
                let (batch, text) = submission.finish()?;
                if let Some(submitting) = submitting {
                    submitting.store(true, std::sync::atomic::Ordering::Release);
                }
                let receipt = socket
                    .submit_native(&batch, text)
                    .await
                    .map_err(|_| Rejected)?;
                binding.checkpoint(&mut socket).await.ok_or(Rejected)?;
                Ok((
                    Self {
                        socket,
                        binding,
                        attachment,
                        native: history,
                    },
                    receipt,
                ))
            })
            .await?
    }

    #[cfg(test)]
    pub(in super::super) async fn protect(
        mut self,
        native: &mut Native<'_>,
        reference: &Reference,
        value: &[u8],
    ) -> Result<Self, Rejected> {
        native
            .transfer(|check| async move {
                let inspection = self
                    .binding
                    .checkpoint(&mut self.socket)
                    .await
                    .ok_or(Rejected)?;
                if !check.confirm().await || !self.binding.current(&self.socket) {
                    return Err(Rejected);
                }
                timeout(
                    CLAIM_TIME,
                    self.socket
                        .protect_review_value(self.attachment, reference, value, || async {
                            inspection.confirm().await
                                && check.confirm().await
                                && !self.binding.cancelled.is_cancelled()
                        }),
                )
                .await
                .map_err(|_| Rejected)?
                .map_err(|_| Rejected)?;
                self.binding
                    .checkpoint(&mut self.socket)
                    .await
                    .ok_or(Rejected)?;
                Ok(self)
            })
            .await?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::SessionId;
    use std::sync::Arc;

    #[test]
    fn the_confirmed_history_matches_one_reader_branch_and_fresh_run() {
        let reader = Arc::new(());
        let origin = Arc::downgrade(&reader);
        let original = Branch {
            id: BranchId::new(),
            session_id: SessionId::new(),
            head: None,
            context_revision: 5,
        };
        let run = RunId::new();
        let mut current = original.clone();
        let mut history = History::default();
        assert!(history.accepts(&original, &current, &origin, run));
        current.context_revision += 1;
        assert!(!history.accepts(&original, &current, &origin, run));
        history.origin = Some(origin.clone());
        history.revision = Some(original.context_revision);
        let next = RunId::new();
        assert!(!history.accepts(&original, &current, &origin, next));
        history.runs.insert(run);
        assert!(history.accepts(&original, &current, &origin, next));
        assert!(!history.accepts(&original, &current, &origin, run));
        assert!(!history.accepts(&original, &current, &Weak::new(), next));
        history
            .submitted
            .push(Reference::new(CommandId::new(), std::num::NonZeroU64::MIN));
        assert!(!history.accepts(&original, &current, &origin, run));
        assert!(!history.accepts(&original, &original, &origin, next));
        assert!(!history.accepts(&original, &current, &Weak::new(), next));
        assert!(history.accepts(&original, &current, &origin, next));
        current.id = BranchId::new();
        assert!(!history.accepts(&original, &current, &origin, next));
    }
}
