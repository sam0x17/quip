//! The upstream automatic-retry screens: the dock's countdown while a failed model
//! request waits to be retried, and the error shown when retrying ends
//! without an accepted response. The daemon owns the retry; this only reads
//! the run's `model_retry` record. A run that blocks with no saved attempt to
//! show why, such as one stopped before its first request, gets the same
//! kind of error line with the run's reason.

use super::App;
use quip_types::{
    ConversationNode, ENGINE_DISABLED_RUN_REASON, ModelRetry, ModelRetryStatus, NodeId,
    NodePayload, Run, RunId, RunState, TimestampMs, TransientCause, TurnPhase, memory_wait_label,
};

/// The upstream reason for a retry ended by the user (`_finishCancelledRetry`).
const RETRY_CANCELLED: &str = "Retry cancelled";

/// The upstream retry-end error, or a blocked run's reason, until the next
/// live History. The client reads the branch before the run, so the run's end
/// can arrive before the History holding the attempt the run saved last.
pub(super) struct RetryEnd {
    run: RunId,
    /// The newest entry when the error was added.
    after: Option<NodeId>,
    message: String,
    /// The run's reason for a block with no retry: a saved attempt that
    /// arrives later shows its own error, so this one goes.
    blocked: bool,
}

/// The backoff a waiting run sleeps through, with its delay and start.
fn scheduled(run: &Run) -> Option<(&ModelRetry, u64, TimestampMs)> {
    if run.state != RunState::Waiting {
        return None;
    }
    let retry = run.model_retry.as_ref()?;
    match retry.status {
        ModelRetryStatus::Scheduled {
            delay_ms,
            scheduled_at,
            ..
        } => Some((retry, delay_ms, scheduled_at)),
        _ => None,
    }
}

/// Whether the run is waiting out a model-retry backoff.
pub(super) fn backing_off(run: &Run) -> bool {
    scheduled(run).is_some()
}

/// The upstream `CountdownTimer`: `ceil(delay / 1000)` seconds, one fewer for each
/// whole second elapsed, or `None` once the delay has passed. Upstream's retry
/// starts then, and its turn puts the `Working` row in place of the countdown,
/// so its timer's `in 0s` shows for a few frames at most, when the timer fires
/// first. The daemon's retry starts then too, but the client sees it only at
/// its next read. A clock behind the daemon's shows the whole delay.
fn seconds_left(delay_ms: u64, scheduled_at: TimestampMs, now: TimestampMs) -> Option<u64> {
    let elapsed = now.saturating_sub(scheduled_at);
    (elapsed < delay_ms).then(|| delay_ms.div_ceil(1000) - elapsed / 1000)
}

/// The upstream `auto_retry_end` with `success: false`: the attempt count and the
/// final error of a retry that ended when `next` left the running states.
fn retry_end(previous: Option<&Run>, next: &Run) -> Option<String> {
    let previous = previous?;
    if previous.id != next.id
        || !matches!(previous.state, RunState::Running | RunState::Waiting)
        || matches!(next.state, RunState::Running | RunState::Waiting)
    {
        return None;
    }
    let retry = next
        .model_retry
        .as_ref()
        .filter(|retry| retry.attempt > 0)?;
    let error = match retry.status {
        ModelRetryStatus::Failed { .. } if retry.error.is_empty() => "Unknown error",
        ModelRetryStatus::Failed { .. } => &retry.error,
        ModelRetryStatus::Cancelled => RETRY_CANCELLED,
        _ => return None,
    };
    Some(format!(
        "Error: Retry failed after {} attempts: {error}",
        retry.attempt
    ))
}

/// The error for a watched run that `next` blocked without a retry: its
/// reason, as the upstream `showError` prints a prompt that fails before its
/// request. The engine's own stop is the user's doing and adds no line.
fn block_end(previous: Option<&Run>, next: &Run) -> Option<String> {
    let previous = previous?;
    if previous.id != next.id || !matches!(previous.state, RunState::Running | RunState::Waiting) {
        return None;
    }
    block_message(next)
}

fn block_message(next: &Run) -> Option<String> {
    if next.state != RunState::Blocked {
        return None;
    }
    let reason = super::engine::load_failure(next)
        .map(|(cause, _)| cause)
        .unwrap_or(next.reason.as_deref()?.trim());
    (!reason.is_empty() && reason != ENGINE_DISABLED_RUN_REASON).then(|| format!("Error: {reason}"))
}

/// Whether `node` is the attempt `run` saved last before it blocked, which
/// shows its own error. An automatic recovery does not report any failure
/// of the subsequent request or compaction, even without a retry number.
fn shows_its_block(node: &ConversationNode, run: RunId) -> bool {
    matches!(
        &node.payload,
        NodePayload::InterruptedAssistant { run_id, failure, .. }
            if *run_id == run
                && crate::transcript::recovery(node).is_none()
                && failure.as_ref().is_none_or(|failure| failure.retry_attempt.is_none())
    )
}

impl App {
    /// A recovery attempt at the tip has no final error of its own. When
    /// reopening a blocked chat, include the outcome of that exact run so
    /// a failed recovery doesn't look like a retry still in progress.
    pub(super) fn restore_recovery_block(&mut self) {
        self.retry_end = None;
        if let (Some(run), Some(node)) = (&self.run, self.nodes.last())
            && let NodePayload::InterruptedAssistant { run_id, .. } = &node.payload
            && *run_id == run.id
            && crate::transcript::recovery(node).is_some()
            && let Some(message) = block_message(run)
        {
            self.transcript.add_error(message);
        }
    }

    /// A killed daemon may have streamed words that never reached the journal.
    /// Keep the visible text only on this terminal. Never turn provisional
    /// reasoning or a proposed tool call into a saved assistant message.
    pub(super) fn observe_interruption(&mut self, next: Option<&Run>) {
        let (Some(previous), Some(run), Some(preview)) =
            (self.run.as_ref(), next, self.preview.as_ref())
        else {
            return;
        };
        if run.state != RunState::Interrupted
            || run.reason.as_deref() != Some("daemon_interrupted")
            || preview.lease != previous.lease()
            || run.id != previous.id
            || run.branch_id != previous.branch_id
            || previous.epoch.checked_add(1) != Some(run.epoch)
            || preview.phase != TurnPhase::Generating
            || self.older
            || self.preview_head != self.transcript.latest_id()
        {
            return;
        }
        if !preview.text.trim().is_empty() {
            self.transcript.interrupted_preview(&preview.text);
        }
        self.transcript.add_error(
            "Error: Reply interrupted by a daemon restart. The preview was not saved.".into(),
        );
    }

    /// The upstream `RetryStatusIndicator` text while the attached run backs
    /// off, until its delay has passed and the dock shows `Working`.
    pub(super) fn retry_progress(&self) -> Option<String> {
        let (retry, delay_ms, scheduled_at) = scheduled(self.run.as_ref()?)?;
        // The countdown reads the wall clock. The daemon and the client share
        // a host, so the daemon's `scheduled_at` is comparable with it.
        let seconds = seconds_left(delay_ms, scheduled_at, self.clock.now_ms())?;
        // The engine had no room for the model; say so, with its figures.
        let wait = match retry.cause {
            Some(TransientCause::Memory) => format!("{}. ", memory_wait_label(&retry.error)),
            _ => String::new(),
        };
        Some(format!(
            "{wait}Retrying ({}/{}) in {seconds}s...{}",
            retry.attempt,
            retry.max_attempts,
            self.cancel_hint()
        ))
    }

    /// Show the upstream error when the attached run's retries end without an
    /// accepted response, and the run's reason when it blocks with no retry
    /// and no saved attempt that says why. Attach handles an unresolved
    /// recovery separately in `restore_recovery_block`.
    pub(super) fn observe_retry_end(&mut self, next: Option<&Run>) {
        // Every History the client reads before a run update reaches the
        // transcript first, so a later run update ends the wait.
        self.retry_end = None;
        let Some(next) = next else {
            return;
        };
        let (message, blocked) = match retry_end(self.run.as_ref(), next) {
            Some(message) => (message, false),
            None => match block_end(self.run.as_ref(), next) {
                Some(_)
                    if self
                        .nodes
                        .last()
                        .is_some_and(|node| shows_its_block(node, next.id)) =>
                {
                    return;
                }
                Some(message) => (message, true),
                None => return,
            },
        };
        self.transcript.add_error(message.clone());
        self.retry_end = Some(RetryEnd {
            run: next.id,
            after: self.transcript.latest_id(),
            message,
            blocked,
        });
    }

    /// Follow a live History of the attached chat before it replaces
    /// `self.nodes`: a newly saved interrupted reply of the attached run ends
    /// the generating stream it came from, and the retry-end error moves
    /// below the run's newest attempt.
    pub(super) fn observe_history(&mut self, nodes: &[ConversationNode], older: bool) {
        if older {
            return;
        }
        self.drop_saved_stream(nodes);
        self.place_retry_end(nodes);
    }

    /// The executor saves a failed or cut-off attempt before it publishes
    /// the cleared stream. The client reads the branch before the run and
    /// its stream, so the History holding the attempt can arrive while the
    /// client still holds the generating stream it was cut from; drawn
    /// beside the saved reply, its text showed twice until the next read.
    ///
    /// Only a generating stream draws text, so no other is dropped. Any
    /// other phase keeps the dock's row and the running call: the worker
    /// fetches a stream again only once the executor publishes a newer one,
    /// and a capacity recovery saves its attempt and compacts without
    /// clearing the stream. A generating stream held now is the attempt's,
    /// read before the save or after it but before the cleared stream was
    /// published; a retried request generates only after a backoff, and a
    /// recovered one after a compaction, which one poll's reads do not span.
    ///
    /// Only nodes after the last one of the previous live page are new.
    /// Nothing is new after an `/older` page, and another branch's tip is not
    /// on this one, so the attempts they bring back end no stream.
    fn drop_saved_stream(&mut self, nodes: &[ConversationNode]) {
        let Some(run) = self.run.as_ref().map(|run| run.id) else {
            return;
        };
        if self.older
            || self
                .preview
                .as_ref()
                .is_none_or(|preview| preview.phase != TurnPhase::Generating)
        {
            return;
        }
        let Some(last) = self.nodes.last().map(|node| node.id) else {
            return;
        };
        let Some(seen) = nodes.iter().position(|node| node.id == last) else {
            return;
        };
        if nodes[seen + 1..].iter().any(|node| {
            matches!(
                node.payload,
                NodePayload::InterruptedAssistant { run_id, .. } if run_id == run
            )
        }) {
            self.clear_stream();
        }
    }

    /// Upstream prints the retry-end error after the failed reply. The first live
    /// History after the error holds every node the run saved, so the error
    /// moves below the run's newest attempt when that arrived after it. A
    /// blocked run's reason goes when that attempt shows its own error.
    fn place_retry_end(&mut self, nodes: &[ConversationNode]) {
        let Some(end) = self.retry_end.take() else {
            return;
        };
        let start = match end.after {
            Some(after) => match nodes.iter().position(|node| node.id == after) {
                Some(index) => index + 1,
                None => return,
            },
            None => 0,
        };
        let last = nodes[start..].iter().rev().find(|node| {
            matches!(
                node.payload,
                NodePayload::InterruptedAssistant { run_id, .. } if run_id == end.run
            )
        });
        match last {
            Some(last) if end.blocked && shows_its_block(last, end.run) => {
                self.transcript.remove_error(&end.message);
            }
            Some(last) => self.transcript.move_error(&end.message, last.id),
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{attached, running};
    use super::*;
    use crate::app::render::Clock;

    /// A stopped clock at `now_ms`, in Unix milliseconds.
    fn at(now_ms: TimestampMs) -> Clock {
        Clock::Fixed {
            since_start: std::time::Duration::ZERO,
            now_ms,
        }
    }
    use crate::network::{PickerRow, Update};
    use quip_types::{RunId, TransientCause, TurnPhase, TurnPreview};
    use ratatui::text::Line;

    const SCHEDULED_AT: TimestampMs = 1_800_000_000_000;

    fn retry(attempt: u32, status: ModelRetryStatus) -> Option<ModelRetry> {
        Some(ModelRetry {
            attempt,
            max_attempts: 2,
            cause: Some(TransientCause::ServerError),
            error: "Service Unavailable".into(),
            status,
        })
    }

    fn backoff(run: &Run, attempt: u32, delay_ms: u64) -> Run {
        Run {
            state: RunState::Waiting,
            reason: Some("model_retry".into()),
            model_retry: retry(
                attempt,
                ModelRetryStatus::Scheduled {
                    delay_ms,
                    scheduled_at: SCHEDULED_AT,
                    eligible_at: SCHEDULED_AT + delay_ms,
                },
            ),
            ..run.clone()
        }
    }

    /// The dock's status indicator row: a spinner frame between spaces.
    fn progress(app: &mut App) -> Option<Line<'static>> {
        const FRAMES: &str = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏";
        app.inline_document(100, 30).into_iter().rev().find(|line| {
            let text = line.to_string();
            let Some(message) = text.strip_prefix("──") else {
                return false;
            };
            let mut chars = message.chars();
            chars.next() == Some(' ')
                && chars.next().is_some_and(|frame| FRAMES.contains(frame))
                && chars.next() == Some(' ')
        })
    }

    fn progress_text(app: &mut App) -> Option<String> {
        progress(app).map(|line| {
            assert_eq!(line.width(), 100);
            let text = line.to_string();
            let (rule, mark) = text.split_once("╮ ").unwrap();
            assert_eq!(mark.chars().count(), 9);
            rule.strip_prefix("──")
                .unwrap()
                .trim_end_matches('─')
                .strip_suffix(' ')
                .unwrap()
                .to_owned()
        })
    }

    fn errors(app: &mut App) -> Vec<String> {
        app.inline_document(100, 30)
            .iter()
            .map(|line| line.to_string().trim().to_owned())
            .filter(|line| line.starts_with("Error:"))
            .collect()
    }

    #[test]
    fn a_wait_for_memory_names_what_the_model_needs() {
        let mut app = attached();
        let run = running(&app);
        let mut waiting = backoff(&run, 1, 2000);
        let retry = waiting.model_retry.as_mut().unwrap();
        retry.cause = Some(TransientCause::Memory);
        retry.error = "Model 'qwen' (60.68GB) does not fit under the dynamic memory ceiling (35.73GB). Close other apps to free RAM.".into();
        app.update(Update::Run(Some(waiting)));
        app.clock = at(SCHEDULED_AT);
        assert_eq!(
            app.retry_progress().unwrap(),
            "Waiting for memory: the model needs 60.68GB, and 35.73GB is available. Retrying (1/2) in 2s... (escape to cancel)"
        );
    }

    #[test]
    fn countdown_follows_upstream_timer_arithmetic() {
        let mut app = attached();
        app.clock = at(SCHEDULED_AT);
        let run = running(&app);
        app.update(Update::Run(Some(backoff(&run, 1, 2000))));
        for (elapsed, seconds) in [(0, 2), (999, 2), (1000, 1), (1999, 1)] {
            app.clock = at(SCHEDULED_AT + elapsed);
            let text = progress_text(&mut app).unwrap();
            assert!(
                text.ends_with(&format!(
                    "Retrying (1/2) in {seconds}s... (escape to cancel)"
                )),
                "at +{elapsed} ms: {text}"
            );
        }
        // Once the delay has passed the retry starts, as upstream's does when
        // its timer would show 0, and the dock shows Working until the client
        // reads the retried request.
        for elapsed in [2000, 9000] {
            app.clock = at(SCHEDULED_AT + elapsed);
            assert_eq!(
                progress_text(&mut app),
                Some(format!(
                    " ⠋ Working ({}s • esc to interrupt, ctrl+d to close without stopping)",
                    elapsed / 1000
                )),
                "at +{elapsed} ms"
            );
        }
        app.update(Update::Run(Some(backoff(&run, 2, 2500))));
        for (elapsed, seconds) in [(0, 3), (1000, 2), (2000, 1), (2499, 1)] {
            app.clock = at(SCHEDULED_AT + elapsed);
            let text = progress_text(&mut app).unwrap();
            assert!(
                text.ends_with(&format!(
                    "Retrying (2/2) in {seconds}s... (escape to cancel)"
                )),
                "at +{elapsed} ms: {text}"
            );
        }
        app.clock = at(SCHEDULED_AT + 2500);
        assert!(
            progress_text(&mut app)
                .unwrap()
                .ends_with(" Working (2s • esc to interrupt, ctrl+d to close without stopping)")
        );
        // A clock behind the daemon's shows the whole delay.
        app.clock = at(SCHEDULED_AT - 5_000);
        assert!(progress_text(&mut app).unwrap().contains("in 3s..."));
    }

    #[test]
    fn retry_row_uses_upstream_warning_spinner_and_muted_text() {
        let mut app = attached();
        let run = running(&app);
        app.update(Update::Run(Some(backoff(&run, 1, 2000))));
        app.clock = at(SCHEDULED_AT);
        let row = progress(&mut app).unwrap();
        let spans: Vec<_> = row
            .spans
            .iter()
            .take_while(|span| span.content != "╮")
            .filter(|span| !span.content.trim().is_empty())
            .collect();
        assert_eq!(spans.len(), 4, "{row:?}");
        assert_eq!(spans[0].content, "──");
        assert_eq!(spans[3].style, spans[0].style);
        assert_eq!(spans[1].style, crate::palette::role("warning"));
        assert_eq!(
            spans[2].content,
            "Retrying (1/2) in 2s... (escape to cancel)"
        );
        assert_eq!(spans[2].style, crate::palette::role("muted"));
        // The working row keeps its accent spinner.
        app.update(Update::Run(Some(run)));
        let row = progress(&mut app).unwrap();
        assert_eq!(row.spans[2].style, crate::palette::role("accent"));
    }

    #[test]
    fn requesting_or_unrecorded_runs_show_working_and_compaction_keeps_its_row() {
        let mut app = attached();
        let run = running(&app);
        app.clock = at(SCHEDULED_AT);
        app.update(Update::Run(Some(run.clone())));
        assert!(
            progress_text(&mut app)
                .unwrap()
                .ends_with("Working (0s • esc to interrupt, ctrl+d to close without stopping)")
        );
        let requesting = Run {
            model_retry: retry(
                1,
                ModelRetryStatus::Requesting {
                    started_at: SCHEDULED_AT,
                },
            ),
            ..run.clone()
        };
        app.update(Update::Run(Some(requesting)));
        assert!(
            progress_text(&mut app)
                .unwrap()
                .ends_with("Working (0s • esc to interrupt, ctrl+d to close without stopping)")
        );
        // A waiting run without a scheduled retry is still working.
        app.update(Update::Run(Some(Run {
            state: RunState::Waiting,
            ..run.clone()
        })));
        assert!(
            progress_text(&mut app)
                .unwrap()
                .ends_with("Working (0s • esc to interrupt, ctrl+d to close without stopping)")
        );

        app.update(Update::Run(Some(run.clone())));
        app.update(Update::Preview(TurnPreview {
            steerable: true,
            settled_tools: None,
            cache_apart: None,
            lease: run.lease(),
            stream_id: "stream".into(),
            revision: 1,
            phase: TurnPhase::Compacting,
            text: String::new(),
            thinking: String::new(),
            tools: Vec::new(),
            usage: Default::default(),
            truncated: false,
            notices: Vec::new(),
            text_offset: 0,
            thinking_offset: 0,
            settings_keys: None,
            summarized_bytes: None,
            prefill: None,
            wait: None,
        }));
        assert!(
            progress_text(&mut app)
                .unwrap()
                .ends_with("Auto-compacting... (escape to cancel)")
        );
        // A backoff replaces the automatic compaction row.
        app.update(Update::Run(Some(backoff(&run, 1, 2000))));
        assert!(progress_text(&mut app).unwrap().contains("Retrying (1/2)"));
        // Manual compaction progress comes first.
        app.update(Update::Run(None));
        let (actions, _requests) = tokio::sync::mpsc::channel(2);
        assert!(app.start_compaction("", &actions));
        app.update(Update::Run(Some(backoff(&run, 1, 2000))));
        assert!(
            progress_text(&mut app)
                .unwrap()
                .ends_with("Compacting context... (escape to cancel)")
        );
    }

    #[test]
    fn final_retry_failure_is_noticed_once_when_watched() {
        let mut app = attached();
        let run = running(&app);
        app.clock = at(SCHEDULED_AT);

        // A watched backoff that ends blocked after two retries.
        app.update(Update::Run(Some(backoff(&run, 2, 4000))));
        let blocked = Run {
            state: RunState::Blocked,
            reason: Some("Backend: Service Unavailable".into()),
            model_retry: retry(
                2,
                ModelRetryStatus::Failed {
                    retry_not_before: None,
                    final_transient: true,
                },
            ),
            ..run.clone()
        };
        app.update(Update::Run(Some(blocked.clone())));
        assert_eq!(
            errors(&mut app),
            ["Error: Retry failed after 2 attempts: Service Unavailable"]
        );
        // The same settled run again adds nothing.
        app.update(Update::Run(Some(blocked.clone())));
        assert_eq!(errors(&mut app).len(), 1);
        assert!(progress_text(&mut app).is_none());

        // Esc during a retried request: the upstream cancellation reason.
        let mut app = attached();
        let run = running(&app);
        app.update(Update::Run(Some(Run {
            model_retry: retry(
                1,
                ModelRetryStatus::Requesting {
                    started_at: SCHEDULED_AT,
                },
            ),
            ..run.clone()
        })));
        app.update(Update::Run(Some(Run {
            state: RunState::Paused,
            reason: Some(RETRY_CANCELLED.into()),
            model_retry: retry(1, ModelRetryStatus::Cancelled),
            ..run.clone()
        })));
        assert_eq!(
            errors(&mut app),
            ["Error: Retry failed after 1 attempts: Retry cancelled"]
        );

        // Esc during the countdown, and a final error without a diagnostic.
        let mut app = attached();
        let run = running(&app);
        app.update(Update::Run(Some(backoff(&run, 1, 2000))));
        app.update(Update::Run(Some(Run {
            state: RunState::Paused,
            model_retry: retry(1, ModelRetryStatus::Cancelled),
            ..run.clone()
        })));
        app.update(Update::Run(Some(backoff(&run, 1, 2000))));
        let mut failed = Run {
            state: RunState::Blocked,
            model_retry: retry(
                1,
                ModelRetryStatus::Failed {
                    retry_not_before: None,
                    final_transient: false,
                },
            ),
            ..run
        };
        failed.model_retry.as_mut().unwrap().error.clear();
        app.update(Update::Run(Some(failed)));
        assert_eq!(
            errors(&mut app),
            [
                "Error: Retry failed after 1 attempts: Retry cancelled",
                "Error: Retry failed after 1 attempts: Unknown error",
            ]
        );
    }

    fn saved(app: &App, payload: NodePayload) -> ConversationNode {
        let branch = app.branch.as_ref().unwrap();
        ConversationNode {
            step_ms: None,
            id: NodeId::new(),
            parent: None,
            session_id: branch.session_id,
            branch_id: branch.id,
            created_at: 1,
            payload,
        }
    }

    /// A failed attempt as the executor saves it; `scheduled` is the retry it
    /// scheduled, and the last attempt schedules none.
    fn attempt(app: &App, run: &Run, message: &str, scheduled: Option<u32>) -> ConversationNode {
        saved(
            app,
            NodePayload::InterruptedAssistant {
                run_id: run.id,
                content: Vec::new(),
                model: None,
                usage: None,
                reason: format!("Backend: {message}"),
                partial_response: serde_json::Value::Null,
                failure: Some(quip_types::AttemptFailure {
                    message: message.into(),
                    cause: Some(TransientCause::ServerError),
                    retry_attempt: scheduled,
                    ..Default::default()
                }),
            },
        )
    }

    fn history(app: &mut App, nodes: &[ConversationNode]) {
        let branch = app.branch.clone().unwrap();
        app.update(Update::History {
            branch,
            nodes: nodes.to_vec(),
            older: false,
            summaries: Vec::new(),
            names: Default::default(),
        });
    }

    fn retried(run: &Run) -> Run {
        Run {
            model_retry: retry(
                1,
                ModelRetryStatus::Requesting {
                    started_at: SCHEDULED_AT,
                },
            ),
            ..run.clone()
        }
    }

    fn rows(app: &mut App) -> Vec<String> {
        app.inline_document(100, 60)
            .iter()
            .map(|line| line.to_string().trim().to_owned())
            .collect()
    }

    #[test]
    fn retry_end_follows_the_last_attempt_even_when_the_run_arrives_first() {
        let mut app = attached();
        let run = running(&app);
        let prompt = saved(
            &app,
            NodePayload::Message(quip_types::Message::text(
                quip_types::Role::User,
                "Write it",
            )),
        );
        let first = attempt(&app, &run, "first failure", Some(1));
        history(&mut app, &[prompt.clone(), first.clone()]);
        app.update(Update::Run(Some(backoff(&run, 1, 2000))));
        app.update(Update::Run(Some(retried(&run))));
        // The client read the branch just before the last attempt was saved,
        // and the run just after it failed.
        let mut failed = Run {
            state: RunState::Blocked,
            model_retry: retry(
                1,
                ModelRetryStatus::Failed {
                    retry_not_before: None,
                    final_transient: true,
                },
            ),
            ..run.clone()
        };
        failed.model_retry.as_mut().unwrap().error = "last failure".into();
        app.update(Update::Run(Some(failed)));
        let notice = "Error: Retry failed after 1 attempts: last failure";
        assert_eq!(errors(&mut app), ["Error: first failure", notice]);
        let last = attempt(&app, &run, "last failure", None);
        history(&mut app, &[prompt.clone(), first.clone(), last]);
        assert_eq!(
            errors(&mut app),
            ["Error: first failure", "Error: last failure", notice]
        );

        // Esc during a retried request saves the interrupted reply after the
        // client read the pause.
        let mut app = attached();
        let run = running(&app);
        let first = attempt(&app, &run, "first failure", Some(1));
        history(&mut app, &[prompt.clone(), first.clone()]);
        app.update(Update::Run(Some(retried(&run))));
        app.update(Update::Run(Some(Run {
            state: RunState::Paused,
            model_retry: retry(1, ModelRetryStatus::Cancelled),
            ..run.clone()
        })));
        let cancelled = saved(
            &app,
            NodePayload::InterruptedAssistant {
                run_id: run.id,
                content: vec![quip_types::ContentBlock::text("Partial")],
                model: None,
                usage: None,
                reason: "request cancelled".into(),
                partial_response: serde_json::Value::Null,
                failure: None,
            },
        );
        history(&mut app, &[prompt, first, cancelled]);
        let rows = rows(&mut app);
        let reply = rows.iter().position(|row| row == "request cancelled");
        let notice = rows
            .iter()
            .position(|row| row == "Error: Retry failed after 1 attempts: Retry cancelled");
        assert!(reply.is_some() && notice > reply, "{rows:#?}");
    }

    /// How many transcript rows read `text`.
    fn shown(app: &mut App, text: &str) -> usize {
        rows(app).iter().filter(|row| *row == text).count()
    }

    /// The user's prompt, saved before the run's attempts.
    fn user_prompt(app: &App, text: &str) -> ConversationNode {
        saved(
            app,
            NodePayload::Message(quip_types::Message::text(quip_types::Role::User, text)),
        )
    }

    /// The attempt's streamed reply as the client last read it.
    fn streamed(run: &Run, text: &str) -> TurnPreview {
        TurnPreview {
            steerable: true,
            settled_tools: None,
            cache_apart: None,
            lease: run.lease(),
            stream_id: "attempt".into(),
            revision: 3,
            phase: TurnPhase::Generating,
            text: text.into(),
            thinking: String::new(),
            tools: Vec::new(),
            usage: Default::default(),
            truncated: false,
            notices: Vec::new(),
            text_offset: 0,
            thinking_offset: 0,
            settings_keys: None,
            summarized_bytes: None,
            prefill: None,
            wait: None,
        }
    }

    fn restarted(run: &Run) -> Run {
        Run {
            state: RunState::Interrupted,
            epoch: run.epoch + 1,
            reason: Some("daemon_interrupted".into()),
            ..run.clone()
        }
    }

    #[test]
    fn restart_keeps_only_visible_words_once_and_out_of_history() {
        let mut app = attached();
        let run = running(&app);
        let prompt = user_prompt(&app, "Answer it");
        history(&mut app, std::slice::from_ref(&prompt));
        app.update(Update::Run(Some(run.clone())));
        app.update(Update::Preview(TurnPreview {
            thinking: "private thoughts".into(),
            tools: vec![quip_types::PreviewToolCall {
                index: 0,
                call_id: "call-1".into(),
                name: "bash".into(),
                arguments: "private arguments".into(),
                arguments_offset: 0,
            }],
            ..streamed(&run, "Only this partial")
        }));
        for _ in 0..2 {
            app.update(Update::Run(Some(restarted(&run))));
            history(&mut app, std::slice::from_ref(&prompt));
        }
        let screen = rows(&mut app).join("\n");
        assert_eq!(screen.matches("Only this partial").count(), 1, "{screen}");
        assert_eq!(screen.matches("Error: Reply interrupted").count(), 1);
        assert!(!screen.contains("private"));
        assert!(app.preview.is_none());
        assert_eq!(app.nodes, [prompt]);
    }

    #[test]
    fn restart_does_not_restore_a_stale_stream() {
        for case in ["history", "lease", "run", "branch", "phase", "reason"] {
            let mut app = attached();
            let run = running(&app);
            let prompt = user_prompt(&app, "Question");
            history(&mut app, std::slice::from_ref(&prompt));
            app.update(Update::Run(Some(run.clone())));
            let mut preview = streamed(&run, "Stale answer");
            if case == "phase" {
                preview.phase = TurnPhase::ExecutingTool;
            }
            app.update(Update::Preview(preview));
            let mut stop = restarted(&run);
            match case {
                "history" => {
                    let later = user_prompt(&app, "Subsequent message");
                    history(&mut app, &[prompt, later]);
                }
                "lease" => stop.epoch += 1,
                "run" => stop.id = RunId::new(),
                "branch" => stop.branch_id = quip_types::BranchId::new(),
                "phase" => {}
                "reason" => stop.reason = None,
                _ => unreachable!(),
            }
            app.update(Update::Run(Some(stop)));
            let screen = rows(&mut app).join("\n");
            assert!(!screen.contains("Stale answer"), "{case}: {screen}");
            assert!(!screen.contains("Reply interrupted"), "{case}: {screen}");
        }
    }

    #[test]
    fn a_saved_attempt_replaces_the_stream_it_was_cut_from() {
        const PARTIAL: &str = "Partial answer before the cut";
        let mut app = attached();
        let run = running(&app);
        app.clock = at(SCHEDULED_AT);
        let prompt = saved(
            &app,
            NodePayload::Message(quip_types::Message::text(
                quip_types::Role::User,
                "Answer it",
            )),
        );
        history(&mut app, std::slice::from_ref(&prompt));
        app.update(Update::Run(Some(run.clone())));
        app.update(Update::Preview(streamed(&run, PARTIAL)));
        assert_eq!(shown(&mut app, PARTIAL), 1);

        // The stream was cut and the attempt saved. A poll reads the branch
        // first: its History arrives before the run waiting to retry and
        // before the stream the executor cleared.
        let mut cut = attempt(&app, &run, "stream ended", Some(1));
        let NodePayload::InterruptedAssistant { content, .. } = &mut cut.payload else {
            unreachable!()
        };
        content.push(quip_types::ContentBlock::text(PARTIAL));
        history(&mut app, &[prompt.clone(), cut.clone()]);
        let screen = rows(&mut app);
        assert_eq!(
            screen.iter().filter(|row| *row == PARTIAL).count(),
            1,
            "{screen:#?}"
        );
        let partial = screen.iter().position(|row| row == PARTIAL);
        let error = screen.iter().position(|row| row == "Error: stream ended");
        assert!(partial.is_some() && error > partial, "{screen:#?}");
        app.update(Update::Run(Some(backoff(&run, 1, 2000))));
        assert_eq!(shown(&mut app, PARTIAL), 1);
        assert!(progress_text(&mut app).unwrap().contains("Retrying (1/2)"));
        app.update(Update::Preview(TurnPreview {
            stream_id: "cleared".into(),
            revision: 4,
            phase: TurnPhase::WaitingForModel,
            ..streamed(&run, "")
        }));
        assert_eq!(shown(&mut app, PARTIAL), 1);

        // The retried request streams, and a History without a new attempt
        // keeps its stream.
        app.update(Update::Run(Some(retried(&run))));
        app.update(Update::Preview(TurnPreview {
            stream_id: "retry".into(),
            revision: 5,
            ..streamed(&run, "The retried answer")
        }));
        assert_eq!(shown(&mut app, "The retried answer"), 1);
        history(&mut app, &[prompt, cut]);
        assert_eq!(shown(&mut app, "The retried answer"), 1);
        assert_eq!(shown(&mut app, PARTIAL), 1);
    }

    #[test]
    fn a_return_to_the_live_page_keeps_the_stream() {
        const STREAM: &str = "The retried answer so far";
        let mut app = attached();
        let run = running(&app);
        app.clock = at(SCHEDULED_AT);
        let earlier = user_prompt(&app, "An earlier question");
        let question = user_prompt(&app, "Answer it");
        // The run saved a failed attempt and its retried request streams.
        let first = attempt(&app, &run, "stream ended", Some(1));
        history(&mut app, &[question.clone(), first.clone()]);
        app.update(Update::Run(Some(retried(&run))));
        app.update(Update::Preview(TurnPreview {
            stream_id: "retry".into(),
            revision: 7,
            ..streamed(&run, STREAM)
        }));
        assert_eq!(shown(&mut app, STREAM), 1);
        let live = app.preview.clone();

        // `/older`, then `/latest`: the live page brings back the attempt
        // saved before, which ends no stream the client holds.
        let branch = app.branch.clone().unwrap();
        app.update(Update::History {
            branch,
            nodes: vec![earlier],
            older: true,
            summaries: Vec::new(),
            names: Default::default(),
        });
        history(&mut app, &[question, first]);
        assert_eq!(app.preview, live);
        assert_eq!(shown(&mut app, STREAM), 1);
    }

    #[test]
    fn a_saved_attempt_keeps_a_stream_that_draws_no_text() {
        const PARTIAL: &str = "Partial answer before the cut";
        let tool = quip_types::PreviewToolCall {
            index: 0,
            call_id: "call-1".into(),
            name: "bash".into(),
            arguments: r#"{"command":"ls"}"#.into(),
            arguments_offset: 0,
        };
        for phase in [
            TurnPhase::Compacting,
            TurnPhase::WaitingForModel,
            TurnPhase::ExecutingTool,
        ] {
            let mut app = attached();
            let run = running(&app);
            app.clock = at(SCHEDULED_AT);
            let question = user_prompt(&app, "Answer it");
            history(&mut app, std::slice::from_ref(&question));
            app.update(Update::Run(Some(run.clone())));
            let partial = TurnPreview {
                phase,
                ..streamed(&run, PARTIAL)
            };
            let (row, preview) = match phase {
                // Capacity recovery saves the partial and compacts without
                // clearing the stream first.
                TurnPhase::Compacting => ("Auto-compacting... (escape to cancel)", partial),
                TurnPhase::WaitingForModel => (
                    "Queued (2 ahead)… (0s • esc to interrupt, ctrl+d to close without stopping)",
                    TurnPreview {
                        text: String::new(),
                        wait: Some(quip_types::TurnWait::queued(2)),
                        ..partial
                    },
                ),
                // A call whose effect is uncertain saves a note to reconcile.
                _ => (
                    "Working (0s • esc to interrupt, ctrl+d to close without stopping)",
                    TurnPreview {
                        text: String::new(),
                        tools: vec![tool.clone()],
                        ..partial
                    },
                ),
            };
            app.update(Update::Preview(preview.clone()));
            assert!(progress_text(&mut app).unwrap().ends_with(row), "{row}");

            // A poll read the branch before the save, and the stream after
            // it: the History bringing the attempt arrives last.
            let mut cut = attempt(&app, &run, "stream ended", Some(1));
            let NodePayload::InterruptedAssistant { content, .. } = &mut cut.payload else {
                unreachable!()
            };
            content.push(quip_types::ContentBlock::text(PARTIAL));
            history(&mut app, &[question, cut]);
            assert_eq!(app.preview.as_ref(), Some(&preview), "{row}");
            assert!(progress_text(&mut app).unwrap().ends_with(row), "{row}");
            assert_eq!(shown(&mut app, PARTIAL), 1, "{row}");
        }
    }

    #[test]
    fn retry_end_stays_put_once_the_run_moves_on() {
        let mut app = attached();
        let run = running(&app);
        let first = attempt(&app, &run, "first failure", Some(1));
        let last = attempt(&app, &run, "last failure", None);
        history(&mut app, &[first.clone(), last.clone()]);
        app.update(Update::Run(Some(retried(&run))));
        let mut failed = Run {
            state: RunState::Blocked,
            model_retry: retry(
                1,
                ModelRetryStatus::Failed {
                    retry_not_before: None,
                    final_transient: true,
                },
            ),
            ..run.clone()
        };
        failed.model_retry.as_mut().unwrap().error = "last failure".into();
        app.update(Update::Run(Some(failed)));
        let notice = "Error: Retry failed after 1 attempts: last failure";
        assert_eq!(
            errors(&mut app),
            ["Error: first failure", "Error: last failure", notice]
        );
        // The run is resumed and fails again: that attempt follows the error.
        app.update(Update::Run(Some(run.clone())));
        let again = attempt(&app, &run, "another failure", Some(1));
        history(&mut app, &[first, last, again]);
        assert_eq!(
            errors(&mut app),
            [
                "Error: first failure",
                "Error: last failure",
                notice,
                "Error: another failure",
            ]
        );
    }

    #[test]
    fn unwatched_or_unretried_failures_add_no_notice() {
        let failed = |run: &Run, attempt| Run {
            state: RunState::Blocked,
            model_retry: retry(
                attempt,
                ModelRetryStatus::Failed {
                    retry_not_before: None,
                    final_transient: true,
                },
            ),
            ..run.clone()
        };

        // Attaching to a run that already failed.
        let existing = attached();
        let run = failed(&running(&existing), 2);
        let mut app = App::default();
        app.update(Update::Attached {
            ephemeral: false,
            session: Box::new(existing.session.clone().unwrap()),
            branch: existing.branch.clone().unwrap(),
            nodes: Vec::new(),
            run: Some(run.clone()),
            summaries: Vec::new(),
            names: Default::default(),
        });
        app.update(Update::Run(Some(run)));
        assert!(errors(&mut app).is_empty());

        // A failure with retries disabled or none scheduled.
        let mut app = attached();
        let run = running(&app);
        app.update(Update::Run(Some(run.clone())));
        app.update(Update::Run(Some(failed(&run, 0))));
        assert!(errors(&mut app).is_empty());

        // A different run.
        let mut app = attached();
        let run = running(&app);
        app.update(Update::Run(Some(backoff(&run, 1, 2000))));
        let other = Run {
            id: RunId::new(),
            ..failed(&run, 1)
        };
        app.update(Update::Run(Some(other)));
        assert!(errors(&mut app).is_empty());

        // A daemon restart interrupts the retry.
        let mut app = attached();
        let run = running(&app);
        app.update(Update::Run(Some(backoff(&run, 1, 2000))));
        app.update(Update::Run(Some(Run {
            state: RunState::Interrupted,
            model_retry: retry(1, ModelRetryStatus::Interrupted),
            ..run
        })));
        assert!(errors(&mut app).is_empty());
    }

    /// The run blocked with `reason`.
    fn blocked(run: &Run, reason: &str) -> Run {
        Run {
            state: RunState::Blocked,
            reason: Some(reason.into()),
            ..run.clone()
        }
    }

    #[test]
    fn a_run_blocked_before_its_first_request_shows_its_reason_once() {
        const REASON: &str = "the 32768-token context cannot hold the system prompt and tools";
        let notice = format!("Error: {REASON}");
        let mut app = attached();
        let run = running(&app);
        let prompt = user_prompt(&app, "Answer it");
        history(&mut app, std::slice::from_ref(&prompt));
        app.update(Update::Run(Some(run.clone())));
        app.update(Update::Run(Some(blocked(&run, REASON))));
        assert_eq!(errors(&mut app), [notice.as_str()]);
        // Below the prompt that started the run.
        let rows = rows(&mut app);
        let question = rows.iter().position(|row| row == "Answer it");
        assert!(
            question < rows.iter().position(|row| *row == notice),
            "{rows:#?}"
        );
        // The same blocked run again, and a History without a new attempt,
        // add and remove nothing.
        app.update(Update::Run(Some(blocked(&run, REASON))));
        history(&mut app, std::slice::from_ref(&prompt));
        assert_eq!(errors(&mut app), [notice.as_str()]);

        // `/run-resume` blocks it again: the reason shows again.
        app.update(Update::Run(Some(run.clone())));
        app.update(Update::Run(Some(blocked(&run, REASON))));
        assert_eq!(errors(&mut app), [notice.as_str(), notice.as_str()]);

        // A block from a backoff, as when the retried request's compaction
        // fails, follows the attempt that scheduled the retry.
        let mut app = attached();
        let run = running(&app);
        let first = attempt(&app, &run, "first failure", Some(1));
        history(&mut app, &[prompt.clone(), first]);
        app.update(Update::Run(Some(backoff(&run, 1, 2000))));
        app.update(Update::Run(Some(Run {
            model_retry: retry(1, ModelRetryStatus::Requesting { started_at: 1 }),
            ..blocked(&run, "summary was empty")
        })));
        assert_eq!(
            errors(&mut app),
            ["Error: first failure", "Error: summary was empty"]
        );
    }

    #[test]
    fn a_recovery_attempt_never_hides_a_later_block_in_either_update_order() {
        for (marker, empty_output) in [
            ("output_recovery", true),
            ("output_recovery", false),
            ("capacity_recovery", false),
        ] {
            for history_first in [true, false] {
                let mut app = attached();
                let run = running(&app);
                let prompt = user_prompt(&app, "Answer it");
                let mut saved = attempt(&app, &run, "discarded attempt", None);
                if let NodePayload::InterruptedAssistant {
                    partial_response,
                    failure,
                    ..
                } = &mut saved.payload
                {
                    partial_response[marker] = true.into();
                    if empty_output {
                        *failure = None;
                    }
                }
                history(&mut app, std::slice::from_ref(&prompt));
                app.update(Update::Run(Some(run.clone())));
                let nodes = [prompt, saved];
                if history_first {
                    history(&mut app, &nodes);
                    assert!(errors(&mut app).is_empty());
                }
                app.update(Update::Run(Some(blocked(&run, "summary failed"))));
                history(&mut app, &nodes);
                assert_eq!(errors(&mut app), ["Error: summary failed"]);
                if marker == "capacity_recovery" {
                    let rows = rows(&mut app);
                    let recovery = rows
                        .iter()
                        .position(|row| row.contains("requested compaction"))
                        .unwrap();
                    let block = rows
                        .iter()
                        .position(|row| row == "Error: summary failed")
                        .unwrap();
                    assert!(recovery < block, "{rows:?}");
                }
            }
        }
    }

    #[test]
    fn reconnect_shows_only_the_block_for_the_recovering_run_once() {
        let existing = attached();
        let run = running(&existing);
        let prompt = user_prompt(&existing, "Answer it");
        let mut saved = attempt(&existing, &run, "discarded attempt", None);
        if let NodePayload::InterruptedAssistant {
            partial_response, ..
        } = &mut saved.payload
        {
            partial_response["capacity_recovery"] = true.into();
        }
        let mut app = App::default();
        for (current, count) in [
            (blocked(&run, "summary failed"), 1),
            (blocked(&run, "summary failed"), 1),
            (blocked(&running(&existing), "another request"), 0),
            (blocked(&run, ENGINE_DISABLED_RUN_REASON), 0),
            (run.clone(), 0),
        ] {
            app.update(Update::Attached {
                ephemeral: false,
                session: Box::new(existing.session.clone().unwrap()),
                branch: existing.branch.clone().unwrap(),
                nodes: vec![prompt.clone(), saved.clone()],
                run: Some(current.clone()),
                summaries: Vec::new(),
                names: Default::default(),
            });
            app.update(Update::Run(Some(current)));
            assert_eq!(errors(&mut app), vec!["Error: summary failed"; count]);
        }
    }

    #[test]
    fn a_block_shows_nothing_its_saved_attempt_says_or_the_user_did() {
        // A failure with retries off saves its attempt first: that error
        // line says it, and the run's reason adds nothing.
        let mut app = attached();
        let run = running(&app);
        let prompt = user_prompt(&app, "Answer it");
        let last = attempt(&app, &run, "connection refused", None);
        history(&mut app, &[prompt.clone(), last.clone()]);
        app.update(Update::Run(Some(run.clone())));
        app.update(Update::Run(Some(blocked(
            &run,
            "Backend: connection refused",
        ))));
        assert_eq!(errors(&mut app), ["Error: connection refused"]);

        // The run's end arrives before the History holding that attempt:
        // the reason shows until the attempt does.
        let mut app = attached();
        let run = running(&app);
        history(&mut app, std::slice::from_ref(&prompt));
        app.update(Update::Run(Some(run.clone())));
        app.update(Update::Run(Some(blocked(
            &run,
            "Backend: connection refused",
        ))));
        assert_eq!(errors(&mut app), ["Error: Backend: connection refused"]);
        let last = attempt(&app, &run, "connection refused", None);
        history(&mut app, &[prompt.clone(), last]);
        assert_eq!(errors(&mut app), ["Error: connection refused"]);

        // A rejected reply is kept as interrupted output with the reason.
        let mut app = attached();
        let run = running(&app);
        let rejected = saved(
            &app,
            NodePayload::InterruptedAssistant {
                run_id: run.id,
                content: vec![quip_types::ContentBlock::text("Too long")],
                model: None,
                usage: None,
                reason: "assistant message exceeds the record limit".into(),
                partial_response: serde_json::json!({"tool_calls": []}),
                failure: None,
            },
        );
        history(&mut app, &[prompt.clone(), rejected]);
        app.update(Update::Run(Some(run.clone())));
        app.update(Update::Run(Some(blocked(
            &run,
            "assistant message exceeds the record limit",
        ))));
        assert!(errors(&mut app).is_empty());

        // Stopping the engine, a pause, a block with no reason, and a block
        // this client did not watch add no line.
        for (previous, next) in [
            (RunState::Running, blocked(&run, ENGINE_DISABLED_RUN_REASON)),
            (RunState::Running, blocked(&run, "  ")),
            (
                RunState::Running,
                Run {
                    state: RunState::Paused,
                    ..blocked(&run, "requested pause")
                },
            ),
            (RunState::Paused, blocked(&run, "summary was empty")),
        ] {
            let mut app = attached();
            history(&mut app, std::slice::from_ref(&prompt));
            app.update(Update::Run(Some(Run {
                state: previous,
                ..run.clone()
            })));
            app.update(Update::Run(Some(next.clone())));
            assert!(errors(&mut app).is_empty(), "{next:?}");
        }
        let existing = attached();
        let run = running(&existing);
        let mut app = App::default();
        app.update(Update::Attached {
            ephemeral: false,
            session: Box::new(existing.session.clone().unwrap()),
            branch: existing.branch.clone().unwrap(),
            nodes: vec![prompt],
            run: Some(blocked(&run, "summary was empty")),
            summaries: Vec::new(),
            names: Default::default(),
        });
        app.update(Update::Run(Some(blocked(&run, "summary was empty"))));
        assert!(errors(&mut app).is_empty());
    }

    #[test]
    fn picker_marks_a_backoff_as_retrying() {
        let existing = attached();
        let session = existing.session.clone().unwrap();
        let run = running(&existing);
        let mut app = App {
            screen: super::super::Screen::Picker,
            ..App::default()
        };
        let row = |run: Run| PickerRow {
            ephemeral: false,
            shell: None,
            session: session.clone(),
            run: Some(run),
            goal: None,
            first_prompt: Some("first prompt".into()),
            message_count: 1,
            coordination: Default::default(),
        };
        let listing = |app: &mut App| {
            app.inline_document(100, 30)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };
        app.update(Update::Picker(vec![row(backoff(&run, 1, 2000))]));
        let text = listing(&mut app);
        assert!(text.contains(" retrying"), "{text}");
        assert!(!text.contains(" waiting"), "{text}");
        app.update(Update::Picker(vec![row(Run {
            state: RunState::Waiting,
            ..run
        })]));
        let text = listing(&mut app);
        assert!(
            text.contains(" waiting") && !text.contains(" retrying"),
            "{text}"
        );
    }
}
