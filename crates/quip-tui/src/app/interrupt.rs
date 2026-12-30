//! Escape during generation can send saved steering right away. Otherwise,
//! like `/pause`, it pauses the turn and, in a chat where
//! the user can start the turn over, the input queued for it comes back to
//! the editor above the draft, steering messages first, then follow-ups,
//! joined by blank lines, with no status. Enter then sends a new turn in
//! place of the stopped one. The pause goes first, so the turn takes no more
//! of the queue, and the queue is taken only once the daemon accepted the
//! pause. A goal's turn, a sub-agent's and one on another branch keep their
//! queue for when they go on. The daemon also keeps the queue if an answer
//! run borrowed the turn. Alt+Up still restores it explicitly. Until the
//! worker has reported the goal card, leave the queue in place because a
//! goal's turn looks like a one-off turn.
//!
//! `app.rs` holds only the `pause_restore` and `goal_loaded` fields, with
//! the lines that reset and set the latter beside `goal`, the run loop's
//! call to [`App::follow_pause`] after each update, `/pause` calling
//! [`App::interrupt`] and the arm for `Update::RestoredAfterPause`; `pause`,
//! `update` and Alt+Up's restore are as they were.

use super::App;
use crate::{
    editor::{MAX_INPUT_BYTES, QueuedText},
    network::Action,
};
use quip_runtime::prompt::Attachment;
use quip_types::{
    BranchId, NodeId, QueuedInput, QueuedInputKind, RunLease, RunState, SessionId, SteeringRequest,
    TurnPhase, TurnPreview,
};
use tokio::sync::mpsc;

/// The pause Escape sent for a turn the user can start over, followed until
/// the daemon answers it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Restore {
    session: SessionId,
    branch: BranchId,
    lease: RunLease,
}

pub(super) enum GoalPause {
    Starting { pause: bool },
    BeforeCard(RunLease),
    TurnSent(RunLease),
    AfterReceipt(SessionId, quip_types::GoalId),
    Sent,
}

impl App {
    pub(super) fn live_goal(&self) -> Option<&quip_types::GoalCard> {
        self.goal.as_ref().filter(|card| !card.status.is_terminal())
    }

    pub(super) fn displayed_goal_id(&self) -> Option<quip_types::GoalId> {
        self.started_goal
            .or_else(|| self.live_goal().and_then(|card| card.id))
    }

    pub(super) fn active_goal(&self) -> bool {
        use quip_types::GoalStatusKind;
        self.live_goal().is_some_and(|card| {
            matches!(
                card.status,
                GoalStatusKind::Running | GoalStatusKind::Waiting
            )
        })
    }

    /// The chat's clear key pauses active goals without taking steering.
    pub(super) fn pause_goal(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        use crate::goal;
        let Some(session_id) = self.session.as_ref().map(|session| session.id) else {
            return false;
        };
        if self.pending
            && let Some(GoalPause::Starting { pause }) = &mut self.input.goal_pause
        {
            *pause = true;
            self.status = "Pausing goal once it starts…".into();
            return true;
        }
        // On attach, the run can arrive before we know who owns it.
        // Keep the original lease so the next turn cannot be paused.
        if !self.goal_loaded
            && self.started_goal.is_none()
            && !self.switching
            && self.is_working()
            && let Some(run) = &self.run
        {
            self.input.goal_pause = Some(GoalPause::BeforeCard(run.lease()));
            self.status = "Checking for a running goal…".into();
            return true;
        }
        if self.started_goal.is_none() && !self.active_goal() {
            return false;
        }
        let id = self.displayed_goal_id();
        if self.input.goal_pause.is_some() {
            return true;
        }
        let Some(id) = id else {
            // Older goal cards omit the goal ID. Never look up a replacement
            // goal by session when the shortcut reaches the daemon.
            if self.is_working()
                && let Some(run) = &self.run
            {
                let lease = run.lease();
                if self.pending
                    || self.switching
                    || (actions.capacity() == 0 && !actions.is_closed())
                {
                    self.input.goal_pause = Some(GoalPause::BeforeCard(lease));
                } else {
                    self.pause(actions);
                    if self.pending {
                        self.input.goal_pause = Some(GoalPause::TurnSent(lease));
                    }
                }
            } else {
                self.status = "Goal ID unavailable. Use /goal pause.".into();
            }
            return true;
        };
        if self.pending || self.switching || (actions.capacity() == 0 && !actions.is_closed()) {
            self.input.goal_pause = Some(GoalPause::AfterReceipt(session_id, id));
            self.status = "Pausing goal after the current command…".into();
            return true;
        }
        if self.send(
            actions,
            Action::Goal {
                session_id,
                action: goal::Action::Change(Some(id), goal::Change::Pause),
                draft: String::new(),
            },
        ) {
            self.pending = true;
            self.input.goal_pause = Some(GoalPause::Sent);
            self.status = "Pausing goal…".into();
        }
        true
    }

    /// Reflect this receipt before unlocking the editor. A second client
    /// or the run may have taken the input already, so the next queue
    /// snapshot replaces this view and the daemon rechecks the head on Esc.
    pub(super) fn accept_steering(
        &mut self,
        branch_id: BranchId,
        input_id: NodeId,
        preview: String,
        waiting_for_workspace: bool,
    ) {
        if self
            .branch
            .as_ref()
            .is_none_or(|branch| branch.id != branch_id)
        {
            return;
        }
        let (branch, items) = self
            .input_queue
            .get_or_insert_with(|| (branch_id, Vec::new()));
        if *branch != branch_id {
            *branch = branch_id;
            items.clear();
        }
        if !items.iter().any(|item| item.id == Some(input_id)) {
            let index = items.partition_point(|item| item.kind == QueuedInputKind::Steering);
            items.insert(
                index,
                quip_types::QueuedInputPreview {
                    observer_reply: false,
                    reply_during_tool: None,
                    waiting_for_workspace,
                    id: Some(input_id),
                    kind: QueuedInputKind::Steering,
                    goal_id: None,
                    preview,
                },
            );
        }
    }

    fn immediate_steering(&self) -> Option<(&TurnPreview, NodeId)> {
        if self.pending || self.switching || self.restoring_inputs {
            return None;
        }
        let session = self.session.as_ref()?;
        let branch = self.branch.as_ref()?;
        let run = self.run.as_ref()?;
        let preview = self.preview.as_ref()?;
        let (queued_branch, items) = self.input_queue.as_ref()?;
        if self.agent.is_some()
            || session.parent_id.is_some()
            || session.id != run.session_id
            || session.active_branch != branch.id
            || branch.id != run.branch_id
            || *queued_branch != branch.id
            || run.state != RunState::Running
            || run.pause_requested
            || !preview.steerable
            || preview.lease != run.lease()
            || preview.phase != TurnPhase::Generating
        {
            return None;
        }
        // Steering belongs to this branch even across goal attempts.
        let first = items.iter().find(|item| {
            item.kind == QueuedInputKind::Steering && item.reply_during_tool.is_none()
        })?;
        if first.waiting_for_workspace {
            return None;
        }
        Some((preview, first.id?))
    }

    pub(super) fn can_steer_now(&self) -> bool {
        self.immediate_steering().is_some()
    }

    pub(super) fn interrupt_or_steer(&mut self, actions: &mpsc::Sender<Action>) {
        if let Some((preview, input_id)) = self.immediate_steering() {
            let request = SteeringRequest {
                lease: preview.lease,
                stream_id: preview.stream_id.clone(),
                input_id,
            };
            self.send(actions, Action::SteerTurn(request));
        } else {
            self.interrupt_with_agents(actions);
        }
    }

    /// Pin the displayed assignments before asking for the pause. Let the
    /// pause receipt release the command slot before cancelling children.
    pub(super) fn interrupt_with_agents(&mut self, actions: &mpsc::Sender<Action>) {
        let ready = !self.pending && !self.switching;
        self.interrupt(actions);
        if ready && self.pending {
            self.input.interrupt_agents = self.shown_agents(None);
        }
    }

    /// Escape without immediate steering, and `/pause`: pause the turn and, when the user
    /// can start it over, take its queue once the pause is accepted.
    pub(super) fn interrupt(&mut self, actions: &mpsc::Sender<Action>) {
        if let Some(timer) = self.standalone_timer() {
            self.cancel_timer(actions, timer);
            return;
        }
        let restore = match (&self.session, &self.branch, &self.run) {
            (Some(session), Some(branch), Some(run))
                if self.goal_loaded
                    && self.live_goal().is_none()
                    && self.can_chat(session, branch) =>
            {
                Some(Restore {
                    session: session.id,
                    branch: branch.id,
                    lease: run.lease(),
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
        if !self.pending && !self.switching {
            if let Some(agents) = self.input.interrupt_agents.take()
                && self.stop_assignments(actions, agents)
            {
                return;
            }
            match self.input.goal_pause.take() {
                Some(GoalPause::AfterReceipt(session, id))
                    if self
                        .session
                        .as_ref()
                        .is_some_and(|shown| shown.id == session)
                        && self.displayed_goal_id() == Some(id) =>
                {
                    // A bind can fill the channel with background reads.
                    // Keep both IDs until the next draw tick can retry.
                    if actions.capacity() == 0 && !actions.is_closed() {
                        self.input.goal_pause = Some(GoalPause::AfterReceipt(session, id));
                        self.status = "Waiting to send the goal pause…".into();
                    } else {
                        self.pause_goal(actions);
                        if self.input.goal_pause.is_none() {
                            self.input.disarm_close();
                        }
                    }
                }
                Some(GoalPause::BeforeCard(lease))
                    if self.run.as_ref().is_some_and(|run| run.lease() == lease) =>
                {
                    if !self.goal_loaded
                        || (self.active_goal() && actions.capacity() == 0 && !actions.is_closed())
                    {
                        self.input.goal_pause = Some(GoalPause::BeforeCard(lease));
                    } else if self.active_goal() {
                        // Bind the stop to the displayed turn. A newer goal
                        // could already have replaced it on the daemon.
                        self.pause(actions);
                        if self.pending {
                            self.input.goal_pause = Some(GoalPause::TurnSent(lease));
                            if matches!(self.input.close_target, super::close::Target::Turn(requested) if requested == lease)
                            {
                                self.input.close_target = super::close::Target::Requested(lease);
                            }
                        } else {
                            self.input.disarm_close();
                        }
                    } else {
                        self.status = "No running goal. Draft preserved.".into();
                    }
                }
                _ => {}
            }
        }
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
            .is_some_and(|run| run.branch_id == restore.branch && run.matches_pause(restore.lease));
        let branch = self
            .branch
            .as_ref()
            .is_some_and(|shown| shown.id == restore.branch);
        if !(shown && branch && paused) || self.restoring_inputs || self.has_borrowed_draft() {
            return;
        }
        let (draft, _) = self.editor.unfinished_draft();
        let occupied = if draft.trim().is_empty() {
            0
        } else {
            draft.len() + 2
        };
        let action = Action::TakeQueuedInputs {
            session_id: restore.session,
            branch_id: restore.branch,
            max_bytes: MAX_INPUT_BYTES.saturating_sub(occupied),
            after_pause: Some(restore.lease),
        };
        if self.send(actions, action) {
            self.pending = true;
            self.restoring_inputs = true;
        }
    }

    /// The daemon has already taken the entire requested set. Preserve
    /// ordinary siblings, but do not give a surviving template permission
    /// to expand merely because it became the only remaining message.
    pub(super) fn restore_filtered_queue(
        &mut self,
        items: &[QueuedInput],
        paused: Option<BranchId>,
    ) -> bool {
        let safe: Vec<_> = items
            .iter()
            .filter(|item| super::queued_draft::public_item(item))
            .collect();
        if safe.len() == items.len() {
            return false;
        }
        self.pending = false;
        self.restoring_inputs = false;
        // Account for every consumed ID, including discarded entries.
        // Only a complete take after a pause settles unidentified previews.
        if let Some((branch, previews)) = &mut self.input_queue
            && paused.is_none_or(|id| id == *branch)
        {
            previews.retain(|preview| match preview.id {
                Some(id) => !items.iter().any(|item| item.id == id),
                None => paused.is_none(),
            });
        }
        if !safe.is_empty() {
            if let Some(session) = &self.session {
                self.attachments.restore(
                    session.id,
                    safe.iter()
                        .flat_map(|item| item.attachments.iter().cloned())
                        .map(Attachment::stored)
                        .collect(),
                );
            }
            let ordinary: Vec<_> = safe
                .into_iter()
                .map(|item| QueuedInput {
                    id: item.id,
                    kind: item.kind,
                    text: item.text.clone(),
                    expanded: None,
                    attachments: Vec::new(),
                })
                .collect();
            self.restore_queue_text(&ordinary, paused.is_some());
        }
        self.discard_public_input();
        true
    }

    /// An explicit take keeps whitespace in the draft. After a pause a
    /// whitespace-only draft gives way to the queue, as in the size check.
    pub(super) fn restore_queue_text(&mut self, items: &[QueuedInput], after_pause: bool) {
        let queued = items
            .iter()
            .map(|input| input.text.complete().expect("verified queue reply"))
            .collect::<Vec<_>>()
            .join("\n\n");
        let (draft, _) = self.editor.unfinished_draft();
        let text = [queued.as_str(), draft]
            .into_iter()
            .filter(|part| {
                if after_pause {
                    !part.trim().is_empty()
                } else {
                    !part.is_empty()
                }
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let source = Some(QueuedText::restored(items, draft));
        if self.editor.set_draft(&text, source).is_err() {
            // The take already committed. The queue alone fits even if
            // the draft changed since the request reserved its space.
            let source = Some(QueuedText::restored(items, ""));
            self.editor.record_recovered(&queued, source);
            self.status = "Restored queued messages to input history.".into();
            return;
        }
        self.input.menu.close();
        if after_pause {
            self.status.clear();
        } else {
            let count = items.len();
            self.status = format!(
                "Restored {count} queued message{} to editor",
                if count == 1 { "" } else { "s" }
            );
        }
    }

    /// Puts the queue taken after a pause in the editor, above the draft.
    /// An empty queue leaves the editor and the status alone.
    pub(super) fn restore_after_pause(&mut self, branch: BranchId, items: Vec<QueuedInput>) {
        if self.restore_filtered_queue(&items, Some(branch)) {
            return;
        }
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
        self.restore_queue_text(&items, true);
        // A pause restores only messages the agent has yet to answer.
        if let Some((queued, previews)) = &mut self.input_queue
            && *queued == branch
        {
            previews.retain(|item| item.reply_during_tool.is_some());
        }
    }
}

#[cfg(test)]
#[path = "interrupt_tests.rs"]
mod tests;
