//! An explicit second clear in the chat can stop its work. Disconnects,
//! EOF, /close and ordinary exit keys never enter this path. Keep the
//! worker alive until the daemon confirms the exact pause.
use super::{App, Screen, interrupt::GoalPause};
use crate::network::{Action, Timer, Update};
use quip_types::RunLease;
use std::time::Instant;
use tokio::sync::mpsc;

#[derive(Clone, Copy, Default)]
pub(super) enum Target {
    #[default]
    Idle,
    Turn(RunLease),
    Requested(RunLease),
    Timer(Timer),
    CancellingTimer(Timer),
    Goal,
    Confirmed,
}

impl App {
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
            return false;
        }
        if self.input.press_clear(Instant::now()) {
            if matches!(self.input.close_target, Target::Idle | Target::Confirmed) {
                return true;
            }
            self.input.closing = true;
            // Never consume saved input into an editor about to close.
            self.pause_restore = None;
            return self.finish_close(actions);
        }
        if self.pause_goal(actions) {
            self.input.close_target = match self.input.goal_pause {
                Some(GoalPause::BeforeCard(lease)) => Target::Turn(lease),
                Some(GoalPause::TurnSent(lease)) => Target::Requested(lease),
                Some(_) => Target::Goal,
                None => {
                    // A full worker channel or a missing identity. A second
                    // press must not silently detach after a failed pause.
                    self.input.close_hint_until = None;
                    Target::Idle
                }
            };
        } else {
            if editor {
                self.input.menu.close();
                self.editor.clear();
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

    pub(super) fn interrupt_signal(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        if self.input.closing
            || self.input.close_hint_until.is_some()
            || self.is_working()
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
        match update {
            Update::Attached {
                session,
                ephemeral: false,
                ..
            } if self.fresh.saving(session.id) => {}
            Update::Attached { .. } | Update::Picker(_) => {
                self.input.disarm_close();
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
            Update::Error { .. }
                if matches!(
                    self.input.close_target,
                    Target::Requested(_) | Target::CancellingTimer(_)
                ) || matches!(self.input.goal_pause, Some(GoalPause::Sent)) =>
            {
                self.input.disarm_close();
            }
            _ => {}
        }
    }

    pub(super) fn finish_close(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        if !self.input.closing {
            return false;
        }
        match self.input.close_target {
            Target::Idle | Target::Confirmed => true,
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
                    return true;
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
