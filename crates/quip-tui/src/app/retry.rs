//! Pi's automatic-retry screen: the dock's countdown while a failed model
//! request waits to be retried. The daemon owns the retry; this only reads
//! the run's `model_retry` record.

use super::App;
use quip_types::{ModelRetry, ModelRetryStatus, Run, RunState, TimestampMs};

/// What Pi prints for its default `app.interrupt` binding. themes-keybindings
/// replaces this with the keymap's text for that action.
pub(super) const INTERRUPT_KEY_LABEL: &str = "escape";

/// The wall clock the countdown reads. The daemon and the client share a
/// host, so the daemon's `scheduled_at` is comparable with it.
#[derive(Clone, Copy, Debug, Default)]
pub(super) enum Clock {
    #[default]
    System,
    #[cfg(test)]
    Fixed(TimestampMs),
}

impl Clock {
    fn now_ms(self) -> TimestampMs {
        match self {
            Self::System => quip_runtime::now_ms(),
            #[cfg(test)]
            Self::Fixed(now) => now,
        }
    }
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

/// Pi's `CountdownTimer`: `ceil(delay / 1000)` seconds, one fewer for each
/// whole second elapsed. A clock that jumps cannot leave the delay's range.
fn seconds_left(delay_ms: u64, scheduled_at: TimestampMs, now: TimestampMs) -> u64 {
    let elapsed = now.saturating_sub(scheduled_at).min(delay_ms);
    delay_ms.div_ceil(1000).saturating_sub(elapsed / 1000)
}

impl App {
    /// Pi's `RetryStatusIndicator` text while the attached run backs off.
    pub(super) fn retry_progress(&self) -> Option<String> {
        let (retry, delay_ms, scheduled_at) = scheduled(self.run.as_ref()?)?;
        let seconds = seconds_left(delay_ms, scheduled_at, self.clock.now_ms());
        Some(format!(
            "Retrying ({}/{}) in {seconds}s... ({INTERRUPT_KEY_LABEL} to cancel)",
            retry.attempt, retry.max_attempts
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{attached, running};
    use super::*;
    use crate::network::{PickerRow, Update};
    use quip_types::{TransientCause, TurnPhase, TurnPreview};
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
            let mut chars = text.chars();
            chars.next() == Some(' ')
                && chars.next().is_some_and(|frame| FRAMES.contains(frame))
                && chars.next() == Some(' ')
        })
    }

    fn progress_text(app: &mut App) -> Option<String> {
        progress(app).map(|line| line.to_string())
    }

    #[test]
    fn countdown_follows_pi_timer_arithmetic() {
        let mut app = attached();
        let run = running(&app);
        app.update(Update::Run(Some(backoff(&run, 1, 2000))));
        for (elapsed, seconds) in [(0, 2), (999, 2), (1000, 1), (1999, 1), (2000, 0), (9000, 0)] {
            app.clock = Clock::Fixed(SCHEDULED_AT + elapsed);
            let text = progress_text(&mut app).unwrap();
            assert!(
                text.ends_with(&format!(
                    "Retrying (1/2) in {seconds}s... (escape to cancel)"
                )),
                "at +{elapsed} ms: {text}"
            );
        }
        app.update(Update::Run(Some(backoff(&run, 2, 2500))));
        for (elapsed, seconds) in [(0, 3), (1000, 2), (2000, 1)] {
            app.clock = Clock::Fixed(SCHEDULED_AT + elapsed);
            let text = progress_text(&mut app).unwrap();
            assert!(
                text.ends_with(&format!(
                    "Retrying (2/2) in {seconds}s... (escape to cancel)"
                )),
                "at +{elapsed} ms: {text}"
            );
        }
        // A clock behind the daemon's shows the whole delay.
        app.clock = Clock::Fixed(SCHEDULED_AT - 5_000);
        assert!(progress_text(&mut app).unwrap().contains("in 3s..."));
    }

    #[test]
    fn retry_row_uses_pi_warning_spinner_and_muted_text() {
        let mut app = attached();
        let run = running(&app);
        app.update(Update::Run(Some(backoff(&run, 1, 2000))));
        app.clock = Clock::Fixed(SCHEDULED_AT);
        let row = progress(&mut app).unwrap();
        let spans: Vec<_> = row
            .spans
            .iter()
            .filter(|span| !span.content.trim().is_empty())
            .collect();
        assert_eq!(spans.len(), 2, "{row:?}");
        assert_eq!(spans[0].style, crate::palette::role("warning"));
        assert_eq!(
            spans[1].content,
            "Retrying (1/2) in 2s... (escape to cancel)"
        );
        assert_eq!(spans[1].style, crate::palette::role("muted"));
        // The working row keeps its accent spinner.
        app.update(Update::Run(Some(run)));
        let row = progress(&mut app).unwrap();
        assert_eq!(row.spans[1].style, crate::palette::role("accent"));
    }

    #[test]
    fn requesting_or_unrecorded_runs_show_working_and_compaction_keeps_its_row() {
        let mut app = attached();
        let run = running(&app);
        app.clock = Clock::Fixed(SCHEDULED_AT);
        app.update(Update::Run(Some(run.clone())));
        assert!(progress_text(&mut app).unwrap().ends_with("Working"));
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
        assert!(progress_text(&mut app).unwrap().ends_with("Working"));
        // A waiting run without a scheduled retry is still working.
        app.update(Update::Run(Some(Run {
            state: RunState::Waiting,
            ..run.clone()
        })));
        assert!(progress_text(&mut app).unwrap().ends_with("Working"));

        app.update(Update::Run(Some(run.clone())));
        app.update(Update::Preview(TurnPreview {
            lease: run.lease(),
            stream_id: "stream".into(),
            revision: 1,
            phase: TurnPhase::Compacting,
            text: String::new(),
            thinking: String::new(),
            tools: Vec::new(),
            usage: Default::default(),
            truncated: false,
        }));
        assert!(
            progress_text(&mut app)
                .unwrap()
                .ends_with("Auto-compacting... (esc to cancel)")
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
                .ends_with("Compacting context... (esc to cancel)")
        );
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
