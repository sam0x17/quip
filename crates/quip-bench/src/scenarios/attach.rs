//! Attach scenarios (B1, design 4.6.3).
//!
//! Each cycle starts `quip` on a new terminal (t0 just before the spawn, or
//! just before the Enter that selects or switches a chat), waits for the
//! case's predicate (t1), records when anything was first drawn and when
//! the output settled (no output for 200 ms), then detaches with Ctrl-D on
//! the empty draft (Esc in a picker), waits for the client to exit and
//! checks that it restored line editing and echo.

use super::{Bench, Case, Collected, Kind, PREDICATE_TIMEOUT, Recorder, SETUP_TIMEOUT, millis};
use crate::screen;
use quip_test_support::pty::{Predicate, Terminal, keys};
use quip_types::SessionId;
use serde_json::json;
use std::time::{Duration, Instant};

/// No output for this long means the screen has settled.
pub(super) const SETTLE_QUIET: Duration = Duration::from_millis(200);
/// How long settling may take before it is reported as not settled.
pub(super) const SETTLE_LIMIT: Duration = Duration::from_secs(5);
/// How long a detached client may take to exit.
pub(super) const EXIT_LIMIT: Duration = Duration::from_secs(5);

/// One timed cycle.
struct Sample {
    ms: f64,
    first_frame_ms: f64,
    settled_ms: f64,
}

/// What a cycle needs to know about the chats.
struct Chats {
    target: SessionId,
    marker: String,
    /// The target's name, typed into the picker to select it.
    target_name: String,
}

pub(super) fn run(bench: &Bench, case: &Case, recorder: &Recorder) -> Collected {
    let mut collected = Collected::new("ms");
    let chats = match chats(bench) {
        Ok(chats) => chats,
        Err(error) => {
            collected.problem(format!("listing the chats failed: {error}"));
            return collected;
        }
    };
    if case.kind == Kind::InTuiSwitch {
        switch(bench, case, recorder, &chats, &mut collected);
        return collected;
    }
    for index in 0..case.warmups + case.samples {
        let timed = index >= case.warmups;
        let label = if timed {
            format!("{}", index - case.warmups + 1)
        } else {
            format!("warmup-{}", index + 1)
        };
        match cycle(bench, case, &chats, recorder, &label) {
            Ok(sample) => {
                if timed {
                    collected.samples.push(sample.ms);
                    collected
                        .breakdown
                        .entry("first_frame_ms")
                        .or_default()
                        .push(sample.first_frame_ms);
                    collected
                        .breakdown
                        .entry("settled_ms")
                        .or_default()
                        .push(sample.settled_ms);
                    collected.rows.push(json!({
                        "sample": label,
                        "ms": sample.ms,
                        "first_frame_ms": finite(sample.first_frame_ms),
                        "settled_ms": finite(sample.settled_ms),
                    }));
                }
            }
            Err(failure) => {
                if timed {
                    collected.samples.push(f64::INFINITY);
                    collected.rows.push(json!({"sample": label, "ms": null}));
                }
                fail(recorder, case, &label, failure, &mut collected);
            }
        }
    }
    collected
}

fn finite(value: f64) -> Option<f64> {
    value.is_finite().then_some(value)
}

/// A cycle that failed: what happened and the screen at the time.
pub(super) struct Failure {
    pub message: String,
    pub screen: Option<String>,
}

impl Failure {
    pub(super) fn new(message: impl Into<String>, screen: Option<String>) -> Self {
        Self {
            message: message.into(),
            screen,
        }
    }
}

impl From<std::io::Error> for Failure {
    fn from(error: std::io::Error) -> Self {
        Self::new(format!("terminal: {error}"), None)
    }
}

impl From<quip_test_support::pty::Timeout> for Failure {
    fn from(timeout: quip_test_support::pty::Timeout) -> Self {
        let screen = Some(timeout.screen.clone());
        Self::new(timeout.to_string(), screen)
    }
}

/// Records a failure and saves its screen.
pub(super) fn fail(
    recorder: &Recorder,
    case: &Case,
    label: &str,
    failure: Failure,
    collected: &mut Collected,
) {
    let mut message = format!("{} {label}: {}", case.id, failure.message);
    if let Some(screen) = &failure.screen
        && let Some(path) = recorder.screen(&case.id, label, screen)
        && let Some(name) = path.file_name()
    {
        message.push_str(&format!(" (screen in samples/{})", name.to_string_lossy()));
    }
    collected.problem(message);
}

fn chats(bench: &Bench) -> Result<Chats, crate::Error> {
    let target = bench.session(bench.target)?;
    Ok(Chats {
        target: bench.target,
        marker: bench.marker.clone(),
        target_name: target.name,
    })
}

/// Starts `quip` for `case` and waits until it shows what the case waits
/// for, returning the terminal and the two instants the latency runs
/// between.
fn open(
    bench: &Bench,
    case: &Case,
    chats: &Chats,
) -> Result<(Terminal, Instant, Instant, f64), Failure> {
    let target = chats.target.to_string();
    let (args, predicate): (Vec<&str>, Predicate) = match case.kind {
        Kind::ResumeDirect | Kind::ResumeUnderLoad => {
            (vec!["resume", &target], screen::attached(&chats.marker))
        }
        Kind::Continue => (vec!["continue"], screen::attached(&chats.marker)),
        Kind::PickerOpen => (vec!["resume"], screen::picker_open()),
        Kind::PickerSelect => (vec!["resume"], screen::picker_open()),
        _ => unreachable!("not a spawning attach"),
    };
    // Opening the picker is setup for picker_select, which times the
    // Enter that attaches.
    let limit = if case.kind == Kind::PickerSelect {
        SETUP_TIMEOUT
    } else {
        PREDICATE_TIMEOUT
    };
    let terminal = bench.terminal(&args, case.size, case.mode, None)?;
    let t0 = terminal.spawned_at();
    let drawn = terminal.expect(screen::drawn());
    let ready = terminal.expect(predicate);
    let t1 = match ready.wait(limit) {
        Ok(t1) => t1,
        Err(timeout) => {
            let failure = Failure::from(timeout);
            close(terminal);
            return Err(failure);
        }
    };
    let first = drawn
        .wait(Duration::ZERO)
        .map_or(f64::INFINITY, |at| millis(t0, at));
    Ok((terminal, t0, t1, first))
}

fn cycle(
    bench: &Bench,
    case: &Case,
    chats: &Chats,
    recorder: &Recorder,
    label: &str,
) -> Result<Sample, Failure> {
    let (mut terminal, mut t0, mut t1, first_frame_ms) = open(bench, case, chats)?;
    if case.kind == Kind::PickerSelect {
        (t0, t1) = select(&terminal, chats)?;
    }
    recorder.keep(&case.id, label, || terminal.contents());
    let settled_ms = terminal
        .quiet(SETTLE_QUIET, SETTLE_LIMIT)
        .map_or(f64::INFINITY, |last| millis(t0, last.max(t1)));
    let in_picker = case.kind == Kind::PickerOpen;
    detach(&mut terminal, in_picker)?;
    Ok(Sample {
        ms: millis(t0, t1),
        first_frame_ms,
        settled_ms,
    })
}

/// Types the target's name into the open picker and presses Enter; returns
/// when Enter was written and when the target's marker showed.
fn select(terminal: &Terminal, chats: &Chats) -> Result<(Instant, Instant), Failure> {
    let anchor = terminal
        .screen(|screen| screen::cursor_in(screen, 0..=u16::MAX))
        .ok_or_else(|| {
            Failure::new(
                "the picker shows no query cursor",
                Some(terminal.contents()),
            )
        })?;
    let query = &chats.target_name;
    terminal.write(query.as_bytes())?;
    terminal.wait_for(
        Predicate::all([
            screen::input_text(anchor, query),
            screen::row_starting(&format!("› {}", chats.target_name)),
        ]),
        PREDICATE_TIMEOUT,
    )?;
    let attached = terminal.expect(screen::attached(&chats.marker));
    let t0 = terminal.write(keys::ENTER)?;
    let t1 = attached.wait(PREDICATE_TIMEOUT)?;
    Ok((t0, t1))
}

/// Detaches: Esc closes a picker started with no chat, Ctrl-D an attached
/// chat with an empty draft. Then the client must exit with success and
/// leave the terminal as it found it.
pub(super) fn detach(terminal: &mut Terminal, in_picker: bool) -> Result<(), Failure> {
    if !in_picker {
        terminal.wait_for(screen::editor_empty(), PREDICATE_TIMEOUT)?;
    }
    terminal.write(if in_picker {
        keys::ESCAPE
    } else {
        keys::CTRL_D
    })?;
    let finish = terminal.finish(EXIT_LIMIT)?;
    match finish.status {
        None => Err(Failure::new(
            format!("the client did not exit within {} s", EXIT_LIMIT.as_secs()),
            Some(finish.screen),
        )),
        Some(status) if !status.success() => Err(Failure::new(
            format!("the client exited with {status}"),
            Some(finish.screen),
        )),
        Some(_) if !finish.terminal_restored() => Err(Failure::new(
            format!(
                "the client left the terminal changed: local modes {:?} before, {:?} after",
                finish.modes_before, finish.modes_after
            ),
            Some(finish.screen),
        )),
        Some(_) => Ok(()),
    }
}

/// Ends a terminal whose cycle failed.
pub(super) fn close(mut terminal: Terminal) {
    let _ = terminal.finish(Duration::ZERO);
}

/// `/resume <ID>` and Enter, alternating between a chat in the project
/// directory and the target, in one terminal.
fn switch(
    bench: &Bench,
    case: &Case,
    recorder: &Recorder,
    chats: &Chats,
    collected: &mut Collected,
) {
    let other = match bench.sessions().map(|sessions| {
        sessions
            .into_iter()
            .find(|session| session.name == "Synthetic chat 1")
    }) {
        Ok(Some(other)) => other,
        Ok(None) => {
            collected.problem(format!(
                "{}: the fixture has no chat named \"Synthetic chat 1\"",
                case.id
            ));
            return;
        }
        Err(error) => {
            collected.problem(format!("{}: listing the chats failed: {error}", case.id));
            return;
        }
    };
    let other_marker = crate::synth::other_marker(1);
    let resume = Case {
        kind: Kind::ResumeDirect,
        ..case.clone()
    };
    let mut terminal = match open(bench, &resume, chats) {
        Ok((terminal, ..)) => terminal,
        Err(failure) => {
            fail(recorder, case, "open", failure, collected);
            return;
        }
    };
    let destinations = [
        (other.id, other_marker.as_str()),
        (chats.target, chats.marker.as_str()),
    ];
    for index in 0..case.warmups + case.samples {
        let timed = index >= case.warmups;
        let label = if timed {
            format!("{}", index - case.warmups + 1)
        } else {
            format!("warmup-{}", index + 1)
        };
        let (session, marker) = destinations[index % 2];
        match switch_once(&terminal, session, marker) {
            Ok(ms) => {
                recorder.keep(&case.id, &label, || terminal.contents());
                if timed {
                    collected.samples.push(ms);
                    collected.rows.push(json!({"sample": label, "ms": ms}));
                }
            }
            Err(failure) => {
                if timed {
                    collected.samples.push(f64::INFINITY);
                    collected.rows.push(json!({"sample": label, "ms": null}));
                }
                fail(recorder, case, &label, failure, collected);
                break;
            }
        }
    }
    if let Err(failure) = detach(&mut terminal, false) {
        fail(recorder, case, "detach", failure, collected);
    }
}

fn switch_once(terminal: &Terminal, session: SessionId, marker: &str) -> Result<f64, Failure> {
    terminal.quiet(SETTLE_QUIET, SETTLE_LIMIT)?;
    let command = format!("/resume {session}");
    terminal.write(command.as_bytes())?;
    terminal.wait_for(screen::editor_text(&command), PREDICATE_TIMEOUT)?;
    let attached = terminal.expect(Predicate::all([
        screen::attached(marker),
        screen::editor_empty(),
    ]));
    let t0 = terminal.write(keys::ENTER)?;
    let t1 = attached.wait(PREDICATE_TIMEOUT)?;
    Ok(millis(t0, t1))
}
