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

    pub(super) fn progress(&self, hints: &crate::keymap::Hints, now: Duration) -> String {
        let label = crate::transcript::timed_label(
            "Compacting context",
            Some(now.saturating_sub(self.started)),
        );
        let cancel = || hints.instruction(crate::keymap::Action::AppInterrupt, "cancel");
        match (self.reconnecting, self.cancelling) {
            (true, true) => "Reconnecting to cancel compaction...".into(),
            (true, false) => format!("Reconnecting to compaction...{}", cancel()),
            (false, true) => "Cancelling compaction...".into(),
            (false, false) => format!("{label}{}", cancel()),
        }
    }
}

impl App {
    pub(super) fn start_compaction(
        &mut self,
        instructions: &str,
        actions: &mpsc::Sender<Action>,
    ) -> bool {
        if self
            .run
            .as_ref()
            .is_some_and(|run| !run.state.is_terminal())
        {
            self.status = "Finish the current turn before compacting.".into();
            return false;
        }
        let (Some(session), Some(branch)) = (&self.session, &self.branch) else {
            self.status = "Open a chat before compacting.".into();
            return false;
        };
        if session.active_branch != branch.id {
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
            SummaryUpdate::Finished(message) => message.into(),
        };
        self.compaction = None;
        self.pending = false;
        self.status.clear();
        self.notice(message);
    }
}
