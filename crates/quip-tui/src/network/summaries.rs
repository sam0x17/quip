//! Display facts for the attached chat's tool calls. The worker asks for the
//! calls of a history window before the update that paints it, so rows are
//! complete at first paint. Every failure is quiet: rows show without facts.

use super::{Update, Worker};
use crate::TuiError;
use quip_runtime::RuntimeError;
use quip_types::{
    ClientAction, ContentBlock, ConversationNode, ErrorCode, MAX_TOOL_SUMMARY_IDS, NodePayload,
    Role, ServerResult, SessionId, ToolState, ToolSummary,
};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// A refresh asks again about calls whose facts may still change at most
/// this often, well inside the daemon's four requests a second.
const RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// The daemon records no call whose ID is longer than this.
const MAX_CALL_ID_BYTES: usize = 1024;

/// The facts known for the calls in the window the worker last emitted.
#[derive(Default)]
pub(super) struct Summaries {
    session: Option<SessionId>,
    /// The window's call IDs, oldest first.
    window: Vec<String>,
    /// Calls with a result in the window.
    answered: HashSet<String>,
    /// `None`: the daemon has no invocation for the call.
    known: HashMap<String, Option<ToolSummary>>,
    asked_at: Option<Instant>,
    /// This connection's daemon answered `InvalidRequest`; it is too old.
    unsupported: bool,
}

impl Summaries {
    /// A new connection may reach a newer daemon. Returns whether the last
    /// one was too old.
    pub(super) fn reconnected(&mut self) -> bool {
        std::mem::take(&mut self.unsupported)
    }

    /// Let the next refresh ask again at once.
    #[cfg(test)]
    pub(super) fn ask_again_now(&mut self) {
        self.asked_at = None;
    }

    /// Forget the chat's facts, keeping what is known about the daemon.
    pub(super) fn forget(&mut self) {
        *self = Self {
            unsupported: self.unsupported,
            ..Self::default()
        };
    }

    /// Record the calls of the window about to be painted. A call answered
    /// since the last window may have changed in ways a refresh would not
    /// ask about: the executor records a call only when it starts it, so
    /// one asked about while it waited behind another had no invocation,
    /// and the result can follow within the second between two asks. So
    /// what is known about it is forgotten unless it is final.
    fn show(&mut self, session_id: SessionId, nodes: &[ConversationNode]) {
        if self.session != Some(session_id) {
            self.forget();
            self.session = Some(session_id);
        }
        self.window.clear();
        let before = std::mem::take(&mut self.answered);
        let mut seen = HashSet::new();
        for node in nodes {
            let NodePayload::Message(message) = &node.payload else {
                continue;
            };
            if message.role == Role::Tool
                && let Some(call_id) = &message.tool_call_id
            {
                self.answered.insert(call_id.clone());
            }
            if message.role != Role::Assistant {
                continue;
            }
            for block in &message.content {
                if let ContentBlock::ToolCall { call_id, .. } = block
                    && !call_id.is_empty()
                    && call_id.len() <= MAX_CALL_ID_BYTES
                    && seen.insert(call_id.as_str())
                {
                    self.window.push(call_id.clone());
                }
            }
        }
        let answered = &self.answered;
        self.known.retain(|call_id, known| {
            seen.contains(call_id.as_str())
                && (before.contains(call_id)
                    || !answered.contains(call_id)
                    || known
                        .as_ref()
                        .is_some_and(|summary| summary.state == ToolState::Settled))
        });
    }

    /// The window's calls to ask about, newest first. Facts never asked
    /// for, or left for later, are always wanted. A settled call is final.
    /// Other calls may still change: on new history they are always
    /// wanted, and on a refresh only while the chat has a run.
    fn wanted(&self, new_history: bool, run: bool) -> Vec<String> {
        self.window
            .iter()
            .rev()
            .filter(|call_id| match self.known.get(*call_id) {
                None => true,
                Some(Some(summary)) => summary.state != ToolState::Settled && (new_history || run),
                Some(None) => !self.answered.contains(*call_id) && (new_history || run),
            })
            .cloned()
            .collect()
    }

    /// Every fact known for the window, oldest call first.
    fn shown(&self) -> Vec<ToolSummary> {
        self.window
            .iter()
            .filter_map(|call_id| self.known.get(call_id).cloned().flatten())
            .collect()
    }
}

impl Worker {
    /// Ask for the facts of the calls in `nodes` that may have changed, and
    /// return every fact known for them, for the update that paints them.
    pub(super) async fn summaries_for(
        &mut self,
        session_id: SessionId,
        nodes: &[ConversationNode],
    ) -> Vec<ToolSummary> {
        self.tool_summaries.show(session_id, nodes);
        let wanted = self.tool_summaries.wanted(true, false);
        self.ask_summaries(session_id, wanted).await;
        self.tool_summaries.shown()
    }

    /// On a refresh, ask again about the painted calls whose facts may
    /// still change, and send those that did.
    pub(super) async fn retry_summaries(&mut self) {
        let Some(session_id) = self.tool_summaries.session else {
            return;
        };
        if self
            .tool_summaries
            .asked_at
            .is_some_and(|at| at.elapsed() < RETRY_INTERVAL)
        {
            return;
        }
        let wanted = self.tool_summaries.wanted(false, self.run.is_some());
        let changed = self.ask_summaries(session_id, wanted).await;
        if !changed.is_empty() {
            self.emit(Update::ToolSummaries(changed)).await;
        }
    }

    /// Returns the summaries that changed. IDs the daemon left in `more`,
    /// or did not reach because it was busy or unreachable, stay unknown and
    /// are asked for on a later refresh.
    async fn ask_summaries(
        &mut self,
        session_id: SessionId,
        wanted: Vec<String>,
    ) -> Vec<ToolSummary> {
        let mut changed = Vec::new();
        if wanted.is_empty() || self.tool_summaries.unsupported {
            return changed;
        }
        self.tool_summaries.asked_at = Some(Instant::now());
        for call_ids in wanted.chunks(MAX_TOOL_SUMMARY_IDS) {
            let (summaries, more) = match self
                .ask(ClientAction::GetToolSummaries {
                    session_id,
                    call_ids: call_ids.to_vec(),
                })
                .await
            {
                Ok(ServerResult::ToolSummaries { summaries, more }) => (summaries, more),
                Err(TuiError::Runtime(RuntimeError::Remote(error)))
                    if matches!(
                        error.code,
                        ErrorCode::InvalidRequest | ErrorCode::VersionMismatch
                    ) =>
                {
                    // A daemon without summaries has no patches either.
                    if !std::mem::replace(&mut self.tool_summaries.unsupported, true) {
                        self.emit(Update::ToolPatchSupport(false)).await;
                    }
                    break;
                }
                // Busy, a refusal, a lost connection or an odd reply: the
                // rows go without these facts until a later refresh.
                _ => break,
            };
            let cache = &mut self.tool_summaries;
            let asked = call_ids.iter().map(String::as_str).collect::<HashSet<_>>();
            let more = more.iter().map(String::as_str).collect::<HashSet<_>>();
            let mut found = HashSet::new();
            for summary in summaries {
                let call_id = summary.call_id.clone();
                if !asked.contains(call_id.as_str())
                    || more.contains(call_id.as_str())
                    || !found.insert(call_id.clone())
                {
                    continue;
                }
                if cache.known.get(&call_id) != Some(&Some(summary.clone())) {
                    changed.push(summary.clone());
                }
                cache.known.insert(call_id, Some(summary));
            }
            for call_id in call_ids {
                if !found.contains(call_id) && !more.contains(call_id.as_str()) {
                    cache.known.insert(call_id.clone(), None);
                }
            }
        }
        changed
    }
}
