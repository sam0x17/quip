//! An explicit second clear in the chat can stop its work. Disconnects,
//! EOF, /close and ordinary exit keys never enter this path. Keep the
//! worker alive for the exact receipts, but allow a bounded local exit
//! if the worker or connection stalls.
use super::{App, Screen, goal_commands::Mutation, interrupt::GoalPause};
use crate::network::{Action, Timer, Update};
use quip_types::{RunLease, SessionId};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub(super) const RECEIPT_WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Default)]
pub(super) enum Target {
    #[default]
    Idle,
    Turn(RunLease),
    Requested(RunLease),
    Timer(Timer),
    CancellingTimer(Timer),
    CancellingAgents(SessionId),
    Goal,
    Confirmed,
}

pub(super) struct Agents {
    session_id: SessionId,
    assignments: Option<Vec<(SessionId, u64)>>,
}

impl App {
    pub(super) fn shown_agents(&self, selected: Option<SessionId>) -> Option<Agents> {
        let session_id = self.session.as_ref()?.id;
        let assignments = self
            .active_agents()
            .iter()
            .filter(|agent| selected.is_none_or(|id| agent.agent_id == id))
            .map(|agent| Some((agent.agent_id, agent.assignment_event?)))
            .collect::<Option<Vec<_>>>();
        if assignments.as_ref().is_some_and(Vec::is_empty) {
            return None;
        }
        Some(Agents {
            session_id,
            assignments,
        })
    }

    pub(super) fn cancel_shown_agents(
        &mut self,
        actions: &mpsc::Sender<Action>,
        selected: Option<SessionId>,
    ) -> bool {
        self.shown_agents(selected)
            .is_some_and(|agents| self.stop_assignments(actions, agents))
    }

    pub(super) fn stop_assignments(
        &mut self,
        actions: &mpsc::Sender<Action>,
        agents: Agents,
    ) -> bool {
        let Agents {
            session_id,
            assignments,
        } = agents;
        if self.pending
            || self.switching
            || self
                .session
                .as_ref()
                .is_none_or(|chat| chat.id != session_id)
        {
            self.status =
                "Waiting for the current command. Check /agents before cancelling.".into();
            return false;
        }
        let Some(assignments) = assignments else {
            self.status = "Update the Quip daemon or use /agents cancel NAME.".into();
            return false;
        };
        if !self.send(
            actions,
            Action::CancelAgents {
                session_id,
                assignments,
            },
        ) {
            return false;
        }
        self.pending = true;
        self.status = "Cancelling agents…".into();
        true
    }

    pub(super) fn standalone_timer(&self) -> Option<Timer> {
        let session = self.session.as_ref()?;
        if self.ephemeral
            || session.parent_id.is_some()
            || self.is_working()
            || self.active_goal()
            || self.started_goal.is_some()
            || self.switching
        {
            return None;
        }
        Some(Timer {
            session_id: session.id,
            invocation: self.mailbox.as_ref()?.timer?,
        })
    }

    pub(super) fn cancel_timer(&mut self, actions: &mpsc::Sender<Action>, timer: Timer) -> bool {
        if self.pending {
            self.status = "Waiting for the command receipt.".into();
            return false;
        }
        if !self.send(actions, Action::CancelTimer(timer)) {
            return false;
        }
        self.pending = true;
        self.status = "Cancelling timer…".into();
        true
    }

    pub(super) fn clear_chat(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        self.clear_for_exit(actions, true)
    }

    /// A dialog that already supports double clear can disappear between
    /// the two presses. Pin the same target without touching the draft.
    pub(super) fn clear_dialog(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        if self.screen == Screen::Picker {
            return self.input.press_clear(Instant::now());
        }
        self.clear_for_exit(actions, false)
    }

    fn clear_for_exit(&mut self, actions: &mpsc::Sender<Action>, editor: bool) -> bool {
        if self.input.closing {
            // A further clear detaches locally. Never send a second request.
            return true;
        }
        let now = Instant::now();
        if self.input.press_clear(now) {
            if matches!(self.input.close_target, Target::Idle | Target::Confirmed)
                && self.input.close_agents.is_none()
            {
                return true;
            }
            self.input.closing = true;
            self.input.close_deadline = Some(now + RECEIPT_WAIT);
            // Never consume saved input into an editor about to close.
            self.pause_restore = None;
            return self.finish_close(actions);
        }
        self.input.close_agents = self.shown_agents(None);
        if self.pause_goal(actions) {
            self.input.close_target = match self.input.goal_pause {
                Some(GoalPause::BeforeCard(lease)) => Target::Turn(lease),
                Some(GoalPause::TurnSent(lease)) => Target::Requested(lease),
                Some(_) => Target::Goal,
                None => {
                    // No safe target for a pause. A second
                    // press must not silently detach after a failed pause.
                    self.input.close_deadline = None;
                    Target::Idle
                }
            };
        } else {
            if editor {
                self.input.menu.close();
                // A later Enter may have been blocked by the previous send.
                // Keep that draft available until the user commits to leaving.
                if !self.unconfirmed_input() {
                    self.editor.clear();
                }
            }
            if self.is_working()
                && let Some(run) = &self.run
            {
                self.input.close_target = Target::Turn(run.lease());
            } else if let Some(timer) = self.standalone_timer() {
                self.input.close_target = Target::Timer(timer);
            }
        }
        false
    }

    pub(super) fn unconfirmed_input(&self) -> bool {
        self.prompt_in_transit.is_some() || self.fresh.has_first_turn()
    }

    /// Compute this before the exit frame clears the close state. Never
    /// put prompt text or attachment names in terminal diagnostics.
    pub(super) fn exit_warning(&self) -> Option<String> {
        let goals = &self.input.goal_commands;
        // A fresh chat stages its first goal locally until the trust and
        // settings checks finish. It is not a separate pending message.
        let first_goal = self.fresh.has_first_turn() && goals.in_flight.is_some();
        let message = self.unconfirmed_input() && !first_goal;
        let mut warnings = Vec::new();
        match (self.input.closing, message) {
            (true, true) => warnings.push("Stop and message delivery unconfirmed. Work may still be running. Check the chat and queue before resending."),
            (true, false) if self.needs_close_slot() => warnings.push("Stop unconfirmed. The client queue was full. Work may still be running. Reopen the chat to check."),
            (true, false) => warnings.push("Stop unconfirmed. Work may still be running. Reopen the chat to check."),
            (false, true) => warnings.push("Message delivery unconfirmed. Check the chat and queue before resending."),
            (false, false) => {}
        }
        let staged = first_goal && !self.fresh.submitting;
        let in_flight = goals.in_flight.filter(|_| !staged);
        if let Some(change) = in_flight {
            warnings.push(match change {
                Mutation::Cancel => "Goal cancellation unconfirmed.",
                Mutation::Other => "Goal change unconfirmed.",
            });
        }
        let cancel = goals.has_unsent(Mutation::Cancel);
        if cancel {
            warnings.push("A queued goal cancellation was not sent.");
        }
        if staged || goals.has_unsent(Mutation::Other) {
            warnings.push("Local goal changes were not sent.");
        }
        if cancel || in_flight.is_some() {
            warnings.push("Check /goal list when you reconnect.");
        }
        if warnings.is_empty() {
            return None;
        }
        if !self.editor.is_empty() {
            warnings.push("Your local draft was discarded.");
        }
        Some(warnings.join(" "))
    }

    pub(super) fn interrupt_signal(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        if self.input.close_deadline.is_some()
            || self.unconfirmed_input()
            || self.is_working()
            || !self.active_agents().is_empty()
            || self.standalone_timer().is_some()
            || self.started_goal.is_some()
            || self.input.goal_pause.is_some()
            || self.active_goal()
        {
            self.clear_chat(actions)
        } else {
            true
        }
    }

    // Called before update and follow_pause release the single pending
    // command. A goal receipt can precede the second key and a refresh of
    // its card can fail even after the daemon committed the pause.
    pub(super) fn observe_close(&mut self, update: &Update) {
        // Releasing the command slot after a rejected interruption must
        // not turn it into a child-only stop or hide the refusal.
        if matches!(
            update,
            Update::Error { .. }
                | Update::Upgrade { .. }
                | Update::TimerCancelled {
                    cancelled: false,
                    ..
                }
        ) {
            self.input.interrupt_agents = None;
        }
        match update {
            Update::Attached {
                session,
                ephemeral: false,
                ..
            } if self.fresh.saving(session.id) => {}
            Update::Attached { .. } | Update::Picker(_) => {
                self.input.disarm_close();
                self.input.interrupt_agents = None;
            }
            Update::AgentsCancelled { session_id, .. } if matches!(self.input.close_target, Target::CancellingAgents(id) if *session_id == id) =>
            {
                self.input.close_target = Target::Confirmed;
            }
            Update::Accepted
                if matches!(self.input.close_target, Target::Requested(lease)
                if self.run.as_ref().is_some_and(|run| run.lease() == lease && run.pause_requested)) =>
            {
                self.input.close_target = Target::Confirmed;
            }
            Update::TimerCancelled { timer, cancelled } if matches!(self.input.close_target, Target::CancellingTimer(expected) if expected == *timer) => {
                if *cancelled {
                    self.input.close_target = Target::Confirmed;
                } else {
                    self.input.disarm_close();
                }
            }
            Update::GoalNotice(_)
                if matches!(self.input.goal_pause, Some(GoalPause::Sent))
                    && matches!(self.input.close_target, Target::Goal) =>
            {
                self.input.close_target = Target::Confirmed;
            }
            // A refused prompt is about to return to the editor or input
            // history. Do not close over it when the command slot clears.
            Update::Error { draft: Some(_), .. } | Update::Upgrade { draft: Some(_) }
                if self.unconfirmed_input() =>
            {
                self.input.disarm_close();
            }
            Update::Error { .. } | Update::Upgrade { .. }
                if matches!(
                    self.input.close_target,
                    Target::Requested(_) | Target::CancellingTimer(_) | Target::CancellingAgents(_)
                ) || matches!(self.input.goal_pause, Some(GoalPause::Sent)) =>
            {
                self.input.disarm_close();
            }
            _ => {}
        }
    }

    /// Wait for a channel slot only for a stop that has not yet been
    /// sent. Never retry a request awaiting its receipt.
    pub(super) fn needs_close_slot(&self) -> bool {
        self.input.closing
            && !self.pending
            && !self.switching
            && match self.input.close_target {
                Target::Turn(_) | Target::Timer(_) => true,
                Target::Idle | Target::Confirmed => self.input.close_agents.is_some(),
                _ => false,
            }
    }

    pub(super) fn finish_close(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        if !self.input.closing {
            return false;
        }
        if self.needs_close_slot() && actions.capacity() == 0 {
            // Preserve the original lease, timer or assignments and the
            // same deadline until the worker takes another action.
            self.status = "Client queue busy. Waiting to send the stop request…".into();
            return false;
        }
        match self.input.close_target {
            Target::Idle | Target::Confirmed => {
                if self.input.close_agents.is_none() {
                    self.input.disarm_close();
                    return true;
                }
                if self.pending || self.switching {
                    return false;
                }
                let agents = self.input.close_agents.take().unwrap();
                let id = agents.session_id;
                if self.stop_assignments(actions, agents) {
                    self.input.close_target = Target::CancellingAgents(id);
                } else {
                    self.input.disarm_close();
                }
                false
            }
            Target::Goal if self.input.goal_pause.is_none() => {
                // A deferred pause lost its target or could not be submitted.
                self.input.disarm_close();
                if self.status.is_empty() {
                    self.status = "Goal pause unconfirmed. The chat is still open.".into();
                }
                false
            }
            _ if self.pending || self.switching => false,
            Target::Goal => false,
            Target::CancellingAgents(_) => {
                self.input.disarm_close();
                self.status = "Agent cancellation unconfirmed. The chat is still open.".into();
                false
            }
            Target::Timer(timer) => {
                if self.cancel_timer(actions, timer) {
                    self.input.close_target = Target::CancellingTimer(timer);
                } else {
                    self.input.disarm_close();
                }
                false
            }
            Target::Requested(_) | Target::CancellingTimer(_) => {
                self.input.disarm_close();
                self.status = "Pause unconfirmed. The chat is still open.".into();
                false
            }
            Target::Turn(lease) => {
                // A new epoch can belong to a resumed turn. Do not pause
                // that lease or an unrelated answer in the same chat.
                if !self.is_working()
                    || self
                        .run
                        .as_ref()
                        .is_none_or(|run| run.lease() != lease || run.pause_requested)
                {
                    self.input.close_target = Target::Confirmed;
                    return self.finish_close(actions);
                }
                // When the first goal card is late, the exact displayed
                // lease is safe for either a goal or an ordinary turn.
                if matches!(self.input.goal_pause, Some(GoalPause::BeforeCard(_))) {
                    self.input.goal_pause = None;
                }
                self.pause(actions);
                if self.pending {
                    self.input.close_target = Target::Requested(lease);
                    self.status = "Pausing before closing…".into();
                } else {
                    self.input.disarm_close();
                }
                false
            }
        }
    }
}
