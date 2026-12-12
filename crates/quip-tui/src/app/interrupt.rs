//! Escape during a turn, and `/pause`: the turn pauses and, in a chat where
//! the user can start the turn over, the input queued for it comes back to
//! the editor above the draft, steering messages first, then follow-ups,
//! joined by blank lines, with no status. Enter then sends a new turn in
//! place of the stopped one. The pause goes first, so the turn takes no more
//! of the queue, and the queue is taken only once the daemon accepted the
//! pause. A goal's turn, a sub-agent's and one on another branch keep their
//! queue for when they go on, and Alt+Up still takes it. So does any turn
//! until the worker has reported the chat's goal card since the chat was
//! shown: before that, a goal's turn looks like a one-off turn.
//!
//! `app.rs` holds only the `pause_restore` and `goal_loaded` fields, with
//! the lines that reset and set the latter beside `goal`, the run loop's
//! call to [`App::follow_pause`] after each update, `/pause` calling
//! [`App::interrupt`] and the arm for `Update::RestoredAfterPause`; `pause`,
//! `update` and Alt+Up's restore are as they were.

use super::App;
use crate::{editor::MAX_INPUT_BYTES, network::Action};
use quip_runtime::prompt::Attachment;
use quip_types::{BranchId, QueuedInput, RunId, SessionId};
use tokio::sync::mpsc;

/// The pause Escape sent for a turn the user can start over, followed until
/// the daemon answers it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Restore {
    session: SessionId,
    branch: BranchId,
    run: RunId,
}

impl App {
    /// Escape during a turn, and `/pause`: pause the turn and, when the user
    /// can start it over, take its queue once the pause is accepted.
    pub(super) fn interrupt(&mut self, actions: &mpsc::Sender<Action>) {
        let restore = match (&self.session, &self.branch, &self.run) {
            (Some(session), Some(branch), Some(run))
                if self.goal_loaded && self.starts_over(session, branch, run) =>
            {
                Some(Restore {
                    session: session.id,
                    branch: branch.id,
                    run: run.id,
                })
            }
            _ => None,
        };
        // `pause` marks the command pending exactly when it sends the pause.
        let waiting = self.pending;
        self.pause(actions);
        if !waiting && self.pending {
            self.pause_restore = restore;
        }
    }

    /// Follows Escape's pause after each update the worker sends, once
    /// `update` applied it, and asks for the turn's queue once the daemon
    /// accepted the pause. The answer clears the pending command: the
    /// accepted pause comes as the run it paused, now asking to pause,
    /// before `Accepted`, and a refusal as an error, which takes nothing. A
    /// switch to another chat takes nothing either. The queue must fit the
    /// editor beside the draft, as for Alt+Up; a draft of only whitespace
    /// gives way to it.
    pub(super) fn follow_pause(&mut self, actions: &mpsc::Sender<Action>) {
        let Some(restore) = self.pause_restore else {
            return;
        };
        let shown = self
            .session
            .as_ref()
            .is_some_and(|shown| shown.id == restore.session);
        if shown && self.pending {
            return;
        }
        self.pause_restore = None;
        let paused = self
            .run
            .as_ref()
            .is_some_and(|run| run.id == restore.run && run.pause_requested);
        let branch = self
            .branch
            .as_ref()
            .is_some_and(|shown| shown.id == restore.branch);
        if !(shown && branch && paused) || self.restoring_inputs {
            return;
        }
        let draft = self.editor.text();
        let occupied = if draft.trim().is_empty() {
            0
        } else {
            draft.len() + 2
        };
        let action = Action::TakeQueuedInputs {
            session_id: restore.session,
            branch_id: restore.branch,
            max_bytes: MAX_INPUT_BYTES.saturating_sub(occupied),
            after_pause: true,
        };
        if self.send(actions, action) {
            self.pending = true;
            self.restoring_inputs = true;
        }
    }

    /// Puts the queue taken after a pause in the editor, above the draft.
    /// An empty queue leaves the editor and the status alone.
    pub(super) fn restore_after_pause(&mut self, branch: BranchId, items: Vec<QueuedInput>) {
        if let Some(session) = &self.session {
            self.attachments.restore(
                session.id,
                items
                    .iter()
                    .flat_map(|input| input.attachments.iter().cloned())
                    .map(Attachment::stored)
                    .collect(),
            );
        }
        self.pending = false;
        self.restoring_inputs = false;
        if items.is_empty() {
            return;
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
    }
}

#[cfg(test)]
#[path = "interrupt_tests.rs"]
mod tests;
