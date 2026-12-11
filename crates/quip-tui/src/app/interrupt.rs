//! Escape during a turn, and `/pause`: the turn pauses and, in a chat where
//! the user can start the turn over, the input queued for it comes back to
//! the editor above the draft, steering messages first, then follow-ups,
//! joined by blank lines, with no status. Enter then sends a new turn in
//! place of the stopped one. The pause goes first, so the turn takes no more
//! of the queue, and the queue is taken only once the daemon accepted the
//! pause. A goal's turn, a sub-agent's and one on another branch keep their
//! queue for when they go on, and Alt+Up still takes it.

use super::App;
use crate::{
    editor::MAX_INPUT_BYTES,
    network::{Action, Update},
};
use quip_types::{BranchId, QueuedInput, RunId, SessionId};
use tokio::sync::mpsc;

/// How far the restore of an interrupted turn's queue has come.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Restore {
    /// The pause of this run was sent for the chat and branch shown.
    Pausing {
        session: SessionId,
        branch: BranchId,
        run: RunId,
    },
    /// The daemon accepted the pause, so the queue can be taken.
    Paused {
        session: SessionId,
        branch: BranchId,
    },
    /// The branch's queue was asked for.
    Taking { branch: BranchId },
}

impl App {
    /// Escape during a turn, and `/pause`: pause the turn and, when the user
    /// can start it over, take its queue once the pause is accepted.
    pub(super) fn interrupt(&mut self, actions: &mpsc::Sender<Action>) {
        let restore = match (&self.session, &self.branch, &self.run) {
            (Some(session), Some(branch), Some(run)) if self.starts_over(session, branch, run) => {
                Some(Restore::Pausing {
                    session: session.id,
                    branch: branch.id,
                    run: run.id,
                })
            }
            _ => None,
        };
        if self.pause(actions) {
            self.pause_restore = restore;
        }
    }

    /// Follows the pause through the worker's updates, before `update`
    /// applies them. The daemon's answer to the pause comes as the run it
    /// paused, then `Accepted`; a refusal, or any other error, leaves the
    /// queue where it is, as does a switch to another chat.
    pub(super) fn observe_pause_restore(&mut self, update: &Update) {
        self.pause_restore = match (self.pause_restore, update) {
            (
                Some(Restore::Pausing {
                    session,
                    branch,
                    run,
                }),
                Update::Accepted,
            ) if self.run.as_ref().is_some_and(|paused| paused.id == run) => {
                Some(Restore::Paused { session, branch })
            }
            (Some(Restore::Pausing { .. }), Update::Accepted) | (_, Update::Error { .. }) => None,
            (
                Some(Restore::Pausing { session, .. } | Restore::Paused { session, .. }),
                Update::Attached { session: shown, .. },
            ) if shown.id != session => None,
            (state, _) => state,
        };
    }

    /// Asks for the queue of the turn whose pause the daemon just accepted.
    /// The run loop calls this after every update. The queue must fit the
    /// editor beside the draft, as for Alt+Up; a draft of only whitespace
    /// gives way to it.
    pub(super) fn take_after_pause(&mut self, actions: &mpsc::Sender<Action>) {
        let Some(Restore::Paused { session, branch }) = self.pause_restore else {
            return;
        };
        self.pause_restore = None;
        let shown = self
            .session
            .as_ref()
            .is_some_and(|shown| shown.id == session)
            && self.branch.as_ref().is_some_and(|shown| shown.id == branch);
        if self.pending || !shown {
            return;
        }
        let draft = self.editor.text();
        let occupied = if draft.trim().is_empty() {
            0
        } else {
            draft.len() + 2
        };
        let action = Action::TakeQueuedInputs {
            session_id: session,
            branch_id: branch,
            max_bytes: MAX_INPUT_BYTES.saturating_sub(occupied),
            after_pause: true,
        };
        if self.send(actions, action) {
            self.pending = true;
            self.restoring_inputs = true;
            self.pause_restore = Some(Restore::Taking { branch });
        }
    }

    /// Puts the queue taken after a pause in the editor, above the draft,
    /// and reports whether `RestoredInputs` answered that take rather than
    /// Alt+Up's. An empty queue leaves the editor and the status alone.
    pub(super) fn restore_after_pause(&mut self, items: &[QueuedInput]) -> bool {
        let Some(Restore::Taking { branch }) = self.pause_restore else {
            return false;
        };
        self.pause_restore = None;
        if items.is_empty() {
            return true;
        }
        let queued = items
            .iter()
            .map(|input| input.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        let text = [queued.as_str(), self.editor.text()]
            .into_iter()
            .filter(|part| !part.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        if self.editor.set_text(&text).is_ok() {
            self.input.menu.close();
            self.status.clear();
        } else {
            self.editor.record_history(&text);
            self.status = "Restored queued messages to input history.".into();
        }
        // The take emptied the branch's queue, so its lines go at once.
        if let Some((queued, previews)) = &mut self.input_queue
            && *queued == branch
        {
            previews.clear();
        }
        true
    }
}

#[cfg(test)]
#[path = "interrupt_tests.rs"]
mod tests;
