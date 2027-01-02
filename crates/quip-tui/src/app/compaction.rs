use super::{Action, App};
use crate::{network::SummaryUpdate, transcript::safe_text};
use quip_types::{CommandId, CompactionRequest, MAX_COMPACTION_INSTRUCTIONS_BYTES, NodeId};
use std::time::Duration;
use tokio::sync::mpsc;

pub(super) struct State {
    id: CommandId,
    node: NodeId,
    started: Duration,
    reconnecting: bool,
    cancelling: bool,
}

impl State {
    pub(super) fn finished(&self, node: NodeId, now: Duration) -> Option<Duration> {
        (node == self.node).then(|| now.saturating_sub(self.started))
    }

    pub(super) fn progress(&self, cancel: &str, now: Duration) -> String {
        let label = crate::transcript::timed_label(
            "Compacting context",
            Some(now.saturating_sub(self.started)),
        );
        match (self.reconnecting, self.cancelling) {
            (true, true) => "Reconnecting to cancel compaction...".into(),
            (true, false) => format!("Reconnecting to compaction...{cancel}"),
            (false, true) => "Cancelling compaction...".into(),
            (false, false) => format!("{label}{cancel}"),
        }
    }
}

impl App {
    pub(super) fn start_compaction(
        &mut self,
        instructions: &str,
        actions: &mpsc::Sender<Action>,
    ) -> bool {
        // A stopped turn can need a smaller context before it can resume.
        // The daemon checks the full journal for unresolved tool effects.
        if self.is_working() || self.active_goal() || self.started_goal.is_some() {
            self.status = "Pause or finish active work before compacting.".into();
            return false;
        }
        let (Some(session), Some(branch)) = (&self.session, &self.branch) else {
            self.status = "Open a chat before compacting.".into();
            return false;
        };
        if session.active_branch != branch.id
            || branch.session_id != session.id
            || self.run.as_ref().is_some_and(|run| {
                !run.state.is_terminal()
                    && (run.session_id != session.id || run.branch_id != branch.id)
            })
        {
            self.status = "The active branch changed. Wait for it to refresh and retry.".into();
            return false;
        }
        if instructions.len() > MAX_COMPACTION_INSTRUCTIONS_BYTES || instructions.contains('\0') {
            self.status = format!(
                "Compaction instructions must be valid text up to {MAX_COMPACTION_INSTRUCTIONS_BYTES} bytes."
            );
            return false;
        }
        let request = CompactionRequest {
            id: CommandId::new(),
            session_id: session.id,
            expected_revision: session.metadata_revision,
            expected_context_revision: branch.context_revision,
            summary_node_id: NodeId::new(),
            instructions: (!instructions.is_empty()).then(|| instructions.to_owned()),
        };
        let id = request.id;
        let node = request.summary_node_id;
        if !self.send(actions, Action::Compact(request)) {
            return false;
        }
        self.compaction = Some(State {
            id,
            node,
            started: self.clock.since(self.started),
            reconnecting: false,
            cancelling: false,
        });
        self.pending = true;
        self.status.clear();
        true
    }

    pub(super) fn cancel_compaction(&mut self, actions: &mpsc::Sender<Action>) {
        let Some(state) = self.compaction.as_ref().filter(|state| !state.cancelling) else {
            return;
        };
        if self.send(actions, Action::CancelSummary(state.id))
            && let Some(state) = &mut self.compaction
        {
            state.cancelling = true;
        }
    }

    pub(super) fn update_compaction(&mut self, id: CommandId, state: SummaryUpdate) {
        let Some(active) = self.compaction.as_mut().filter(|active| active.id == id) else {
            return;
        };
        let message = match state {
            SummaryUpdate::Running | SummaryUpdate::Reconnecting => {
                active.reconnecting = matches!(state, SummaryUpdate::Reconnecting);
                return;
            }
            SummaryUpdate::Opening => unreachable!("opening applies to branch summaries"),
            SummaryUpdate::Cancelled => "Compaction cancelled".into(),
            SummaryUpdate::Interrupted => "Compaction interrupted. Run /compact to retry.".into(),
            SummaryUpdate::Failed(error) => format!("Compaction failed. {}", safe_text(&error)),
            SummaryUpdate::Finished(message)
                if !self.is_working() && !self.active_goal() && self.started_goal.is_none() =>
            {
                // A paused goal can coexist with an ordinary stopped turn.
                // Resuming the goal directly would abandon that turn.
                match self.run.as_ref().filter(|run| !run.state.is_terminal()) {
                    Some(run) if !self.visible_unknown(run.id) => {
                        format!("{message}. Use /run-resume to continue.")
                    }
                    None if self.live_goal().is_some() => {
                        format!("{message}. Use /goal resume to continue.")
                    }
                    _ => message.into(),
                }
            }
            SummaryUpdate::Finished(message) => message.into(),
        };
        self.compaction = None;
        self.pending = false;
        self.status.clear();
        self.notice(message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{
        Update,
        tests::{attached, drawn_screen, key, running},
    };
    use crossterm::event::{KeyCode, KeyModifiers};
    use quip_types::{BranchId, RunState};

    #[test]
    fn manual_compaction_leaves_stopped_turns_available_for_explicit_resume() {
        for state in [RunState::Blocked, RunState::Interrupted, RunState::Paused] {
            let mut app = attached();
            let mut run = running(&app);
            run.state = state;
            if state == RunState::Blocked {
                run.reason = Some("executor invariant: summary was empty".into());
            }
            app.update(Update::Run(Some(run.clone())));
            let (tx, mut rx) = mpsc::channel(4);
            app.editor
                .set_text("/compact Keep the test results")
                .unwrap();
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            let Action::Compact(request) = rx.try_recv().unwrap() else {
                panic!("expected manual compaction for {state:?}");
            };
            assert_eq!(request.session_id, run.session_id);
            assert_eq!(
                request.expected_context_revision,
                app.branch.as_ref().unwrap().context_revision
            );
            assert_eq!(
                request.instructions.as_deref(),
                Some("Keep the test results")
            );
            assert!(app.pending && app.editor.is_empty());

            app.editor.set_text("/run-resume").unwrap();
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            assert_eq!(app.editor.text(), "/run-resume");
            assert!(rx.try_recv().is_err());
            app.update(Update::Compaction {
                id: request.id,
                state: SummaryUpdate::Finished("Context compacted"),
            });
            assert!(!app.pending);
            assert_eq!(app.run.as_ref(), Some(&run));
            assert!(rx.try_recv().is_err());
            let screen = drawn_screen(&mut app, 120, 24);
            assert!(screen.contains("Use /run-resume to continue."), "{screen}");
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            assert!(matches!(rx.try_recv(), Ok(Action::Resume(current)) if current == run));
        }
    }

    #[test]
    fn manual_compaction_prefers_a_stopped_chat_over_a_paused_goal() {
        for with_chat in [false, true] {
            let mut app = attached();
            app.goal = Some(quip_types::GoalCard {
                id: Some(quip_types::GoalId::new()),
                objective: "Finish the fixture".into(),
                status: quip_types::GoalStatusKind::Paused,
                blocked_on: None,
            });
            app.goal_loaded = true;
            if with_chat {
                let mut run = running(&app);
                run.state = RunState::Interrupted;
                app.update(Update::Run(Some(run)));
            }
            let (tx, mut rx) = mpsc::channel(4);
            assert!(app.start_compaction("", &tx));
            let Action::Compact(request) = rx.try_recv().unwrap() else {
                panic!("expected compaction");
            };
            app.update_compaction(request.id, SummaryUpdate::Finished("Context compacted"));
            let screen = drawn_screen(&mut app, 120, 24);
            let command = if with_chat {
                "/run-resume"
            } else {
                "/goal resume"
            };
            assert!(
                screen.contains(&format!("Use {command} to continue.")),
                "{screen}"
            );
        }
    }

    #[test]
    fn manual_compaction_refuses_active_work_and_a_stale_run_without_losing_the_draft() {
        for state in [RunState::Running, RunState::Waiting, RunState::Interrupted] {
            let mut app = attached();
            let mut run = running(&app);
            run.state = state;
            if state == RunState::Interrupted {
                run.branch_id = BranchId::new();
            }
            app.update(Update::Run(Some(run)));
            let (tx, mut rx) = mpsc::channel(4);
            app.editor.set_text("/compact Keep the result").unwrap();
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            assert!(rx.try_recv().is_err());
            assert!(app.compaction.is_none() && !app.pending);
            assert_eq!(app.editor.text(), "/compact Keep the result");
        }
    }
}
