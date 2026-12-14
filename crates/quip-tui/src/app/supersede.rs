//! What Enter does with a prompt in a chat that has an unfinished turn: it
//! steers the turn while it works, and once the user paused the turn or a
//! restart or an internal error interrupted it, it starts a new turn in its
//! place, as a turn starts after an abort.

use super::App;
use crate::network::{Action, GOAL_RESUME, QueueTarget};
use quip_runtime::prompt::Attachment;
use quip_types::{Branch, GoalStatusKind, QueuedInputKind, Run, RunState, Session, ToolState};

/// The status when the chat's unfinished turn can only be continued.
pub(super) const UNFINISHED: &str =
    "Use /run-resume to continue the unfinished turn. Your draft is preserved.";

/// The status while the turn the user paused is still stopping.
pub(super) const PAUSING: &str = "The turn is still pausing. Your draft is preserved.";

impl App {
    /// The action that sends `text` to the chat shown as a prompt: input
    /// queued for the turn working there, a new turn in place of the one
    /// the user paused or a restart or an internal error interrupted, or a
    /// new turn, which in a sub-agent's chat the worker sends as guidance
    /// mail. When a goal is on hold, an ordinary turn can run without
    /// resuming it. The daemon checks the lease and the goal again.
    pub(super) fn prompt_action(
        &self,
        session: Session,
        branch: Branch,
        kind: QueuedInputKind,
        text: String,
        attachments: Vec<Attachment>,
    ) -> Result<Action, &'static str> {
        // A goal can start another attempt while this message is in
        // flight. Use its stable ID even if there is no current lease.
        // While held, Enter chats and Alt+Enter leaves a follow-up.
        if self.agent.is_none()
            && session.parent_id.is_none()
            && let Some(id) = self.displayed_goal_id()
            && (self.started_goal.is_some()
                || self.live_goal().is_some_and(|card| {
                    matches!(
                        card.status,
                        GoalStatusKind::Running | GoalStatusKind::Waiting
                    )
                })
                || (kind == QueuedInputKind::FollowUp && !self.is_working()))
        {
            return Ok(Action::QueueInput {
                session_id: session.id,
                branch_id: branch.id,
                target: QueueTarget::Goal(id),
                kind,
                text,
                attachments,
            });
        }
        let Some(run) = self
            .run
            .as_ref()
            .filter(|run| self.agent.is_none() && !run.state.is_terminal())
        else {
            return Ok(Action::Submit {
                session,
                branch,
                text,
                attachments,
                supersede: None,
            });
        };
        let replaceable = self.starts_over(&session, &branch, run);
        match run.state {
            RunState::Running | RunState::Waiting if !run.pause_requested => {
                Ok(Action::QueueInput {
                    session_id: session.id,
                    branch_id: branch.id,
                    target: QueueTarget::Run(run.lease()),
                    kind,
                    text,
                    attachments,
                })
            }
            RunState::Running | RunState::Waiting if replaceable => Err(PAUSING),
            RunState::Blocked | RunState::Paused | RunState::Interrupted
                if !self.ephemeral
                    && session.parent_id.is_none()
                    && self.tool_summaries.values().any(|tool| {
                        tool.run_id == Some(run.id) && tool.state == ToolState::OutcomeUnknown
                    }) =>
            {
                if self.live_goal().is_some() {
                    Err(
                        "Check the tool outcome. Use /reconcile, then /goal resume. Draft preserved.",
                    )
                } else {
                    Err(
                        "Check the tool outcome. Use /reconcile, then /run-resume. Draft preserved.",
                    )
                }
            }
            RunState::Paused | RunState::Interrupted | RunState::Blocked
                if session.parent_id.is_none()
                    && run.branch_id == branch.id
                    && self.live_goal().is_some_and(|card| {
                        card.id.is_some()
                            && matches!(
                                card.status,
                                GoalStatusKind::Paused | GoalStatusKind::Blocked
                            )
                    }) =>
            {
                Ok(Action::Submit {
                    session,
                    branch,
                    text,
                    attachments,
                    supersede: Some(run.lease()),
                })
            }
            _ if self.live_goal().is_some() => Err(GOAL_RESUME),
            RunState::Paused | RunState::Interrupted if replaceable => Ok(Action::Submit {
                session,
                branch,
                text,
                attachments,
                supersede: Some(run.lease()),
            }),
            _ => Err(UNFINISHED),
        }
    }

    /// Whether the user can start the chat's unfinished turn `run` over: a
    /// root chat's turn on the branch shown, which no goal that has not ended
    /// holds. Once it stopped, Enter replaces it, and Escape brings the input
    /// queued for it back to the editor. A sub-agent's turn, a goal's and one
    /// on another branch keep their queue. Goals use `/goal resume`.
    pub(super) fn starts_over(&self, session: &Session, branch: &Branch, run: &Run) -> bool {
        self.agent.is_none()
            && session.parent_id.is_none()
            && run.branch_id == branch.id
            && self.started_goal.is_none()
            && self.live_goal().is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{attached, key, running};
    use super::*;
    use crossterm::event::{KeyCode, KeyModifiers};
    use quip_types::{GoalCard, GoalStatusKind, RunLease};
    use tokio::sync::mpsc;

    fn enter(app: &mut App, text: &str) -> Option<Action> {
        let (tx, mut rx) = mpsc::channel(2);
        app.editor.set_text(text).unwrap();
        assert!(!app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx));
        rx.try_recv().ok()
    }

    /// Enter in a chat whose turn the user paused, or a restart interrupted,
    /// sends a turn that replaces it under the lease the client last read.
    #[test]
    fn enter_replaces_a_paused_or_interrupted_turn() {
        for state in [RunState::Paused, RunState::Interrupted] {
            let mut app = attached();
            let mut run = running(&app);
            run.state = state;
            run.pause_requested = state == RunState::Paused;
            app.run = Some(run.clone());
            let Some(Action::Submit {
                text, supersede, ..
            }) = enter(&mut app, "start over")
            else {
                panic!("expected a new turn");
            };
            assert_eq!(text, "start over");
            assert_eq!(
                supersede,
                Some(RunLease {
                    run_id: run.id,
                    epoch: run.epoch,
                })
            );
            assert!(app.editor.is_empty());
            assert_eq!(app.status, "Submitting prompt...");
        }
    }

    /// A turn that works takes the prompt as steering, and a chat with no
    /// unfinished turn starts a plain one.
    #[test]
    fn enter_steers_a_working_turn_and_starts_a_plain_one_otherwise() {
        let mut app = attached();
        assert!(matches!(
            enter(&mut app, "first"),
            Some(Action::Submit {
                supersede: None,
                ..
            })
        ));
        let mut app = attached();
        let run = running(&app);
        app.run = Some(run.clone());
        assert!(matches!(
            enter(&mut app, "steer"),
            Some(Action::QueueInput { target: QueueTarget::Run(lease), .. }) if lease == run.lease()
        ));
        let mut app = attached();
        let mut done = running(&app);
        done.state = RunState::Cancelled;
        app.run = Some(done);
        assert!(matches!(
            enter(&mut app, "next"),
            Some(Action::Submit {
                supersede: None,
                ..
            })
        ));
    }

    /// A blocked turn, a goal's turn and one on another branch keep the
    /// prompt with the applicable resume command, and a turn still
    /// pausing says so.
    #[test]
    fn enter_keeps_the_draft_when_the_turn_cannot_be_replaced_yet() {
        let unfinished = |configure: &dyn Fn(&mut App, &mut quip_types::Run)| {
            let mut app = attached();
            let mut run = running(&app);
            run.state = RunState::Paused;
            run.pause_requested = true;
            configure(&mut app, &mut run);
            app.run = Some(run);
            let sent = enter(&mut app, "start over");
            (
                sent.is_none(),
                app.status.clone(),
                app.editor.text().to_owned(),
            )
        };
        let kept = |status: &str| (true, status.to_owned(), "start over".to_owned());
        assert_eq!(
            unfinished(&|_, run| run.state = RunState::Blocked),
            kept(UNFINISHED)
        );
        assert_eq!(
            unfinished(&|app, _| {
                app.goal = Some(GoalCard {
                    id: None,
                    objective: "ship it".into(),
                    status: GoalStatusKind::Paused,
                    blocked_on: None,
                })
            }),
            kept(GOAL_RESUME)
        );
        assert_eq!(
            unfinished(&|_, run| run.branch_id = quip_types::BranchId::new()),
            kept(UNFINISHED)
        );
        assert_eq!(
            unfinished(&|_, run| run.state = RunState::Running),
            kept(PAUSING)
        );
        // A goal that ended no longer holds the chat's turns.
        let (unsent, _, _) = unfinished(&|app, _| {
            app.goal = Some(GoalCard {
                id: None,
                objective: "shipped".into(),
                status: GoalStatusKind::Complete,
                blocked_on: None,
            })
        });
        assert!(!unsent, "the prompt stayed in the editor");
    }
}
