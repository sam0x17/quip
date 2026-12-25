//! The states print mode reports while its turn waits: the daemon updating,
//! restarting or starting, the turn queued or waiting for its model, and a
//! retry's backoff. At a terminal, or with `--verbose`, each new state is
//! one line on stderr. `--json` writes the daemon's states as `status`
//! records; a turn's waits and retries already reach it in its `preview`
//! records and runs.

use super::Output;
use quip_runtime::daemon_state::DaemonTransition;
use quip_types::*;
use serde_json::{Value, json};
use std::io::{self, Write};

/// A state print mode reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum State {
    /// No daemon answers, and its user service is doing this.
    Daemon(DaemonTransition),
    /// A daemon answers again after one went away.
    Reconnected,
    /// The turn waits before its model request.
    Wait(TurnWait),
    /// A model request failed, and the next attempt is scheduled.
    Retry {
        attempt: u32,
        max_attempts: u32,
        seconds: u64,
        cause: Option<TransientCause>,
        error: String,
    },
}

impl State {
    /// The state as one stderr line, or `None` for a wait from a newer
    /// daemon.
    pub(super) fn line(&self) -> Option<String> {
        Some(match self {
            Self::Daemon(transition) => format!("quip: {}…", transition.label()),
            Self::Reconnected => "quip: Reconnected to the daemon.".into(),
            Self::Wait(TurnWait::Queued { ahead, waiting_for }) => {
                format!("quip: {}…", queue_wait_label(*ahead, *waiting_for))
            }
            Self::Wait(TurnWait::Engine) => "quip: Waiting for the engine…".into(),
            Self::Wait(TurnWait::Model) => "quip: Loading the model…".into(),
            Self::Wait(TurnWait::CodexCalibration) => "quip: Checking Codex compatibility…".into(),
            Self::Wait(TurnWait::Unknown) => return None,
            // The engine had no room for the model: say so, with its figures.
            Self::Retry {
                attempt,
                max_attempts,
                seconds,
                cause: Some(TransientCause::Memory),
                error,
            } => format!(
                "quip: {}; retrying ({attempt}/{max_attempts}) in {seconds}s",
                memory_wait_label(error)
            ),
            Self::Retry {
                attempt,
                max_attempts,
                seconds,
                error,
                ..
            } => {
                let mut line = format!("quip: Retrying ({attempt}/{max_attempts}) in {seconds}s");
                if !error.is_empty() {
                    line.push_str(": ");
                    line.push_str(error);
                }
                line
            }
        })
    }

    /// The state as a JSONL `status` record, for the states no other record
    /// carries.
    pub(super) fn record(&self) -> Option<Value> {
        let (state, revision) = match self {
            Self::Daemon(DaemonTransition::Updating { revision }) => {
                ("daemon_updating", revision.as_deref())
            }
            Self::Daemon(DaemonTransition::Restarting) => ("daemon_restarting", None),
            Self::Daemon(DaemonTransition::Starting) => ("daemon_starting", None),
            Self::Daemon(DaemonTransition::Stopped | DaemonTransition::NoService) => {
                ("daemon_reconnecting", None)
            }
            Self::Reconnected => ("daemon_reconnected", None),
            // An operator must activate this update. Report the error
            // immediately without announcing a wait.
            Self::Daemon(DaemonTransition::AwaitingActivation)
            | Self::Wait(_)
            | Self::Retry { .. } => return None,
        };
        let mut record = json!({"version": 1, "type": "status", "state": state});
        if let Some(revision) = revision {
            record["revision"] = json!(revision);
        }
        Some(record)
    }

    /// What the attached run waits for, from the run and the wait its
    /// latest preview named.
    pub(super) fn of_turn(run: &Run, wait: Option<TurnWait>) -> Option<Self> {
        if let Some(retry) = &run.model_retry
            && let ModelRetryStatus::Scheduled { delay_ms, .. } = retry.status
        {
            return Some(Self::Retry {
                attempt: retry.attempt,
                max_attempts: retry.max_attempts,
                seconds: delay_ms.div_ceil(1000),
                cause: retry.cause,
                error: retry.error.clone(),
            });
        }
        wait.map(Self::Wait)
    }
}

/// Where print mode reports states, and the state reported last, so each
/// is said once.
pub(super) struct StatusLines {
    lines: bool,
    records: bool,
    last: Option<State>,
}

impl StatusLines {
    /// Lines go to stderr at a terminal in text mode, and with `--verbose`
    /// in either mode; records go to stdout in JSON mode.
    pub(super) fn new(json: bool, verbose: bool, stderr_terminal: bool) -> Self {
        Self {
            lines: verbose || (!json && stderr_terminal),
            records: json,
            last: None,
        }
    }

    /// Whether the turn's waits are reported as lines, which needs its
    /// previews.
    pub(super) fn follows_turn(&self) -> bool {
        self.lines
    }

    /// Reports `state` unless it was reported last. `None` reports nothing,
    /// and lets the same state be reported again later.
    pub(super) async fn report(
        &mut self,
        state: Option<State>,
        output: &mut Output,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if let Some(record) = self.line_and_record(state) {
            output.json(record).await?;
        }
        Ok(())
    }

    /// Reports `state` as [`report`](Self::report) does, for a launch step
    /// that runs before print mode writes anything else, so its record goes
    /// to stdout at once.
    pub(super) fn report_now(&mut self, state: State) -> io::Result<()> {
        if let Some(record) = self.line_and_record(Some(state)) {
            let mut stdout = io::stdout().lock();
            serde_json::to_writer(&mut stdout, &record)?;
            stdout.write_all(b"\n")?;
            stdout.flush()?;
        }
        Ok(())
    }

    /// Writes the line for `state` unless it was reported last, and returns
    /// the record to write.
    fn line_and_record(&mut self, state: Option<State>) -> Option<Value> {
        if state == self.last {
            return None;
        }
        self.last.clone_from(&state);
        let state = state?;
        if self.lines
            && let Some(line) = state.line()
        {
            eprintln!("{line}");
        }
        self.records.then(|| state.record()).flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_state_has_one_line_and_the_daemons_states_a_record() {
        let updating = State::Daemon(DaemonTransition::Updating {
            revision: Some("1e0240e8".into()),
        });
        assert_eq!(updating.line().unwrap(), "quip: Updating Quip to 1e0240e8…");
        assert_eq!(
            updating.record().unwrap(),
            json!({"version": 1, "type": "status", "state": "daemon_updating", "revision": "1e0240e8"})
        );
        assert_eq!(
            State::Daemon(DaemonTransition::Restarting).line().unwrap(),
            "quip: Restarting the daemon…"
        );
        assert_eq!(
            State::Daemon(DaemonTransition::Stopped).record().unwrap()["state"],
            "daemon_reconnecting"
        );
        assert_eq!(
            State::Reconnected.record().unwrap()["state"],
            "daemon_reconnected"
        );
        assert_eq!(
            State::Wait(TurnWait::queued(2)).line().unwrap(),
            "quip: Queued (2 ahead)…"
        );
        assert_eq!(
            State::Wait(TurnWait::queued(0)).line().unwrap(),
            "quip: Queued…"
        );
        for (ahead, reason, line) in [
            (
                2,
                PoolWait::SharedContext,
                "quip: Queued (2 ahead) · waiting for shared context…",
            ),
            (
                0,
                PoolWait::BatchMemory,
                "quip: Queued · waiting for enough memory to run together…",
            ),
            (
                1,
                PoolWait::Unknown,
                "quip: Queued (1 ahead) · waiting for pool capacity…",
            ),
        ] {
            let state = State::Wait(TurnWait::Queued {
                ahead,
                waiting_for: Some(reason),
            });
            assert_eq!(state.line().unwrap(), line);
            assert_eq!(state.record(), None);
        }
        assert_eq!(
            State::Wait(TurnWait::Model).line().unwrap(),
            "quip: Loading the model…"
        );
        assert_eq!(
            State::Wait(TurnWait::CodexCalibration).line().unwrap(),
            "quip: Checking Codex compatibility…"
        );
        assert_eq!(State::Wait(TurnWait::Unknown).line(), None);
        assert_eq!(State::Wait(TurnWait::Engine).record(), None);
        let retry = State::Retry {
            attempt: 1,
            max_attempts: 3,
            seconds: 5,
            cause: Some(TransientCause::Connect),
            error: "connection refused".into(),
        };
        assert_eq!(
            retry.line().unwrap(),
            "quip: Retrying (1/3) in 5s: connection refused"
        );
        assert_eq!(retry.record(), None);
        let memory = State::Retry {
            attempt: 1,
            max_attempts: 2,
            seconds: 2,
            cause: Some(TransientCause::Memory),
            error: "Model 'qwen' (60.68GB) does not fit under the dynamic memory ceiling (35.73GB). Close other apps to free RAM.".into(),
        };
        assert_eq!(
            memory.line().unwrap(),
            "quip: Waiting for memory: the model needs 60.68GB, and 35.73GB is available; retrying (1/2) in 2s"
        );
    }

    #[test]
    fn lines_go_to_a_terminal_or_with_verbose_and_records_in_json_mode() {
        let at = |json, verbose, terminal| {
            let status = StatusLines::new(json, verbose, terminal);
            (status.lines, status.records)
        };
        assert_eq!(at(false, false, true), (true, false));
        assert_eq!(at(false, false, false), (false, false));
        assert_eq!(at(false, true, false), (true, false));
        assert_eq!(at(true, false, true), (false, true));
        assert_eq!(at(true, true, false), (true, true));
    }
}
