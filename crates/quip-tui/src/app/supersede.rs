//! What Enter does with a prompt in a chat that has an unfinished turn: it
//! steers the turn while it works and starts a new turn in place of a
//! stopped one. A goal on hold stays on hold.

use super::App;
use crate::editor::QueuedText;
use crate::network::{Action, GOAL_RESUME, QueueTarget, queues_for_goal};
use quip_runtime::prompt::Attachment;
use quip_types::{Branch, GoalStatusKind, QueuedInputKind, RunState, Session};

/// The status when the chat's unfinished turn can only be continued.
pub(super) const UNFINISHED: &str =
    "Use /run-resume to continue the unfinished turn. Your draft is preserved.";

/// The status while the turn the user paused is still stopping.
pub(super) const PAUSING: &str = "The turn is still pausing. Your draft is preserved.";

impl App {
    /// Queue input during a turn or start a fresh turn after it stops.
    /// The worker delivers a sub-agent's prompt as guidance mail. When
    /// a goal is on hold, an ordinary turn can run without resuming it.
    pub(super) fn prompt_action(
        &self,
        session: Session,
        branch: Branch,
        kind: QueuedInputKind,
        text: String,
        attachments: Vec<Attachment>,
        from_queue: Option<QueuedText>,
    ) -> Result<Action, &'static str> {
        // A restored queue can contain a different snapshot of the same
        // path. Even one remaining label would select both versions.
        if attachments.iter().enumerate().any(|(index, file)| {
            attachments[..index].iter().any(|other| {
                other.item.label == file.item.label && other.item.source != file.item.source
            })
        }) {
            return Err(
                "Two versions of one attachment share a label. Remove its labels and paste the file again.",
            );
        }
        let literal = from_queue == Some(QueuedText::Literal);
        if let Some(draft) = from_queue.and_then(QueuedText::id) {
            if !self.can_send_draft(branch.id, draft) {
                return Err(super::queued_draft::STALE);
            }
            if kind == QueuedInputKind::FollowUp {
                return Err("Press Enter to send this queued message while the goal is on hold.");
            }
        }
        // A goal can start another attempt while this message is in
        // flight. Use its stable ID even if there is no current lease.
        // While held, Enter chats and Alt+Enter leaves a follow-up.
        if self.agent.is_none()
            && session.parent_id.is_none()
            && let Some(id) = self.displayed_goal_id()
            && (self.started_goal.is_some()
                || self
                    .goal
                    .as_ref()
                    .is_some_and(|card| queues_for_goal(card.status, kind, self.is_working())))
        {
            return Ok(Action::QueueInput {
                session_id: session.id,
                branch_id: branch.id,
                target: QueueTarget::Goal(id),
                literal,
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
            let check_goal = (!self.goal_loaded
                && !self.ephemeral
                && self.agent.is_none()
                && session.parent_id.is_none()
                && from_queue.and_then(QueuedText::id).is_none())
            .then_some(kind);
            return Ok(Action::Submit {
                #[cfg(test)]
                review: None,
                check_goal,
                session,
                branch,
                text,
                attachments,
                from_queue,
                supersede: None,
            });
        };
        match run.state {
            RunState::Running | RunState::Waiting if !run.pause_requested => {
                Ok(Action::QueueInput {
                    session_id: session.id,
                    branch_id: branch.id,
                    target: QueueTarget::Run(run.lease()),
                    literal,
                    kind,
                    text,
                    attachments,
                })
            }
            RunState::Running | RunState::Waiting if self.can_chat(&session, &branch) => {
                Err(PAUSING)
            }
            RunState::Paused | RunState::Interrupted | RunState::Blocked
                if self.can_chat(&session, &branch) =>
            {
                // Tool summaries describe just the visible history window.
                // Let the daemon check the lease and close interrupted calls
                // in the same transaction as the new message.
                Ok(Action::Submit {
                    #[cfg(test)]
                    review: None,
                    session,
                    branch,
                    text,
                    attachments,
                    from_queue,
                    check_goal: None,
                    supersede: Some(run.lease()),
                })
            }
            _ if self.ephemeral && self.visible_unknown(run.id) => Err(
                "Check what the tool did before starting a new chat with /new. Your draft is preserved.",
            ),
            _ if self.live_goal().is_some() => Err(GOAL_RESUME),
            _ => Err(UNFINISHED),
        }
    }

    /// A stopped turn in a saved root chat can yield even when its last
    /// tool has no result. Ephemeral chats keep their separate effect log.
    pub(super) fn can_chat(&self, session: &Session, branch: &Branch) -> bool {
        self.agent.is_none()
            && session.parent_id.is_none()
            && session.active_branch == branch.id
            && branch.session_id == session.id
            && self.started_goal.is_none()
            && self.live_goal().is_none_or(|card| {
                card.id.is_some()
                    && matches!(
                        card.status,
                        GoalStatusKind::Paused | GoalStatusKind::Blocked
                    )
            })
            && self.run.as_ref().is_none_or(|run| {
                run.state.is_terminal()
                    || (run.session_id == session.id
                        && run.branch_id == branch.id
                        && !(self.ephemeral
                            && (run.state == RunState::Blocked || self.visible_unknown(run.id))))
            })
    }

    /// The daemon checks the full run even if its summaries are offscreen.
    pub(super) fn visible_unknown(&self, run: quip_types::RunId) -> bool {
        self.tool_summaries.values().any(|tool| {
            tool.run_id == Some(run) && tool.state == quip_types::ToolState::OutcomeUnknown
        })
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

    #[test]
    fn enter_before_the_first_goal_card_keeps_the_input_kind() {
        for (modifiers, kind) in [
            (KeyModifiers::NONE, QueuedInputKind::Steering),
            (KeyModifiers::ALT, QueuedInputKind::FollowUp),
        ] {
            let mut app = attached();
            let (tx, mut rx) = mpsc::channel(2);
            app.editor.set_text("consider this").unwrap();
            assert!(!app.key(key(KeyCode::Enter, modifiers), &tx));
            assert!(matches!(rx.try_recv(), Ok(Action::Submit {
                check_goal: Some(check),
                text,
                ..
            }) if check == kind && text == "consider this"));

            let mut app = attached();
            app.goal_loaded = true;
            assert!(matches!(
                enter(&mut app, "next"),
                Some(Action::Submit {
                    check_goal: None,
                    ..
                })
            ));
        }
    }

    /// A stopped chat turn yields under the lease the client last read,
    /// including on older pages without the last tool's summary.
    #[test]
    fn enter_replaces_a_stopped_turn() {
        for state in [RunState::Paused, RunState::Interrupted, RunState::Blocked] {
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

    /// Ephemeral chats keep their own effect log. A visible unknown keeps
    /// the draft here. Missing summaries still need the daemon's decision.
    #[test]
    fn ephemeral_supersede_checks_visible_unknowns_only_in_the_current_run() {
        use quip_types::{ToolInvocationId, ToolState, ToolSummary};
        for state in [RunState::Paused, RunState::Interrupted] {
            for (ephemeral, visible) in [(true, true), (true, false), (false, true)] {
                let mut app = attached();
                app.ephemeral = ephemeral;
                let mut run = running(&app);
                run.state = state;
                let lease = run.lease();
                app.run = Some(run);
                if visible {
                    app.tool_summaries.insert(
                        "one".into(),
                        ToolSummary {
                            call_id: "one".into(),
                            tool_id: ToolInvocationId::new(),
                            run_id: Some(lease.run_id),
                            name: "edit".into(),
                            state: ToolState::OutcomeUnknown,
                            is_error: None,
                            uncertain: true,
                            exit_code: None,
                            wall_ms: None,
                            lines: None,
                            diff: None,
                            created: None,
                            has_patch: false,
                            job: None,
                        },
                    );
                }
                if ephemeral && visible {
                    assert!(enter(&mut app, "next").is_none());
                    assert_eq!(app.editor.text(), "next");
                    assert!(app.status.contains("/new"));
                    app.tool_summaries.get_mut("one").unwrap().run_id =
                        Some(quip_types::RunId::new());
                }
                assert!(matches!(enter(&mut app, "next"),
                    Some(Action::Submit { supersede: Some(replaced), .. }) if replaced == lease));
            }
        }
    }

    /// A blocked ephemeral turn, a goal without an ID and a turn on
    /// another branch keep the prompt. A turn still pausing says so.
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
            unfinished(&|app, run| {
                app.ephemeral = true;
                run.state = RunState::Blocked;
            }),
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
            unfinished(&|app, run| {
                run.state = RunState::Blocked;
                app.session.as_mut().unwrap().parent_id = Some(quip_types::SessionId::new());
            }),
            kept(UNFINISHED)
        );
        assert_eq!(
            unfinished(&|app, run| {
                run.state = RunState::Blocked;
                app.session.as_mut().unwrap().active_branch = quip_types::BranchId::new();
            }),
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
