//! Idle footprint and CPU (B3, B3a, B3c; design 3 and 4.7).
//!
//! The terminal attaches to the target, whose window is full and scrolled to
//! the end, so the logo is out of view. Once no output has arrived for 2 s,
//! the daemon and the terminal are sampled once a second: the gated sum of
//! their footprints (macOS physical footprint, Linux PSS) and their CPU
//! time. The daemon's descendants are reported as excluded. `rss.idle_after_activity`
//! first runs three turns with a tool call, opens and closes the picker and
//! the session tree, shows `/session` and waits 5 s.
//!
//! An idle screen draws nothing. These cases run untraced, so the terminal's
//! output during the window is the redraw measure: every fullscreen frame is
//! one synchronized update and writes at least the cursor's state (ratatui
//! hides or places it after each frame), and every regular-mode update that
//! writes is one too. Any output in the window counts against the case's
//! check, a frame's brackets included. The traced pass (`traced`) counts the
//! frames themselves.

use super::{
    Bench, Case, Collected, Kind, PREDICATE_TIMEOUT, Recorder,
    attach::{Failure, SETTLE_LIMIT, SETTLE_QUIET, close, detach, fail},
};
use crate::{
    fake_backend::Response,
    metrics::{self, ProcessSample},
    report::{CpuShare, IdleFootprint, Measurement, Report},
    screen,
};
use quip_test_support::pty::{Activity, Predicate, Terminal, keys};
use quip_types::RunState;
use serde_json::json;
use std::time::{Duration, Instant};

/// No output for this long before sampling starts.
const IDLE_QUIET: Duration = Duration::from_secs(2);
/// How long the screen may take to go quiet; a screen that does not is
/// sampled anyway and reported.
const QUIET_LIMIT: Duration = Duration::from_secs(15);
const MIB: f64 = 1_048_576.0;
/// Turns before `rss.idle_after_activity`.
const ACTIVITY_TURNS: usize = 3;
/// The wait after the activity, before the window.
const AFTER_ACTIVITY: Duration = Duration::from_secs(5);
/// How long an activity turn may take.
const TURN_LIMIT: Duration = Duration::from_secs(60);
/// How long `/tree` and `/session` may take on a long chat.
const SLOW_LIMIT: Duration = Duration::from_secs(120);

pub(super) fn run(
    bench: &Bench,
    case: &Case,
    recorder: &Recorder,
    report: &mut Report,
) -> Collected {
    let mut collected = Collected::new("MiB");
    if let Err(failure) = idle(bench, case, recorder, report, &mut collected) {
        fail(recorder, case, "setup", failure, &mut collected);
    }
    collected
}

fn idle(
    bench: &Bench,
    case: &Case,
    recorder: &Recorder,
    report: &mut Report,
    collected: &mut Collected,
) -> Result<(), Failure> {
    let target = bench.target.to_string();
    let mut terminal = bench.terminal(&["resume", &target], case.size, case.mode, None)?;
    if let Err(timeout) = terminal.wait_for(screen::attached(&bench.marker), PREDICATE_TIMEOUT) {
        close(terminal);
        return Err(timeout.into());
    }
    let fresh = case.kind == Kind::IdleFresh;
    if fresh {
        // The terminal's peak so far is the attach's.
        report.resources.attach_peak = metrics::sample(terminal.pid())
            .ok()
            .and_then(|sample| sample.peak);
    } else {
        activity(bench, &terminal)?;
        std::thread::sleep(AFTER_ACTIVITY);
    }
    let quiet = terminal.quiet(IDLE_QUIET, QUIET_LIMIT).is_ok();
    let daemon = bench
        .daemon_pid()
        .ok_or_else(|| Failure::new("the daemon is not running", None))?;
    let before = terminal.activity();
    let window = sample_window(daemon, terminal.pid(), case.samples)
        .map_err(|error| Failure::new(format!("sampling: {error}"), None))?;
    let after = terminal.activity();
    recorder.keep(&case.id, "window", || terminal.contents());
    collected.samples = window.gated_mib.clone();
    collected.breakdown.insert(
        "max_mib",
        vec![window.gated_mib.iter().copied().fold(0.0, f64::max)],
    );
    let (chunks, bytes) = redraws(case, before, after, collected);
    for (second, mib) in window.gated_mib.iter().enumerate() {
        collected.rows.push(json!({
            "second": second + 1,
            "gated_mib": mib,
            "cpu_pct": window.cpu_pct.get(second),
        }));
    }
    collected.rows.push(json!({
        "quiet_before_window": quiet,
        "output_chunks_in_window": chunks,
        "output_bytes_in_window": bytes,
    }));
    let footprint = IdleFootprint {
        daemon: window.last_daemon.memory(),
        tui: window.last_tui.memory(),
        gated_total_mib: crate::stats::summarize(&window.gated_mib)
            .map(|summary| crate::report::tidy(summary.p50)),
        excluded: metrics::excluded(daemon),
    };
    if fresh {
        report.resources.idle_fresh = Some(footprint);
        report.resources.idle_cpu_pct = Some(CpuShare {
            daemon: window.daemon_cpu_pct,
            tui: window.tui_cpu_pct,
        });
        collected.extra.push(Measurement::from_samples(
            "cpu.idle",
            "%",
            &window.cpu_pct,
            None,
        ));
    } else {
        report.resources.idle_after_activity = Some(footprint);
    }
    detach(&mut terminal, false)
}

/// Records the output between `before` and `after`, the redraws of an idle
/// window (see the module's comment), and fails the case on any; returns
/// the chunks and bytes.
fn redraws(
    case: &Case,
    before: Activity,
    after: Activity,
    collected: &mut Collected,
) -> (u64, u64) {
    let chunks = after.chunks.saturating_sub(before.chunks);
    let bytes = after.bytes.saturating_sub(before.bytes);
    collected
        .breakdown
        .insert("output_chunks", vec![chunks as f64]);
    collected
        .breakdown
        .insert("output_bytes", vec![bytes as f64]);
    if chunks > 0 {
        collected.problem(format!(
            "{}: {bytes} bytes of output in {chunks} chunks during the {} s idle window; \
             an idle screen draws nothing",
            case.id, case.samples
        ));
    }
    (chunks, bytes)
}

/// What one idle window measured.
struct Window {
    /// The gated footprint of the daemon and terminal, once a second.
    gated_mib: Vec<f64>,
    /// Their CPU over each second, in percent of one core.
    cpu_pct: Vec<f64>,
    daemon_cpu_pct: Option<f64>,
    tui_cpu_pct: Option<f64>,
    last_daemon: ProcessSample,
    last_tui: ProcessSample,
}

fn sample_window(daemon: u32, tui: u32, seconds: usize) -> Result<Window, crate::Error> {
    let first_daemon = metrics::sample(daemon)?;
    let first_tui = metrics::sample(tui)?;
    let started = Instant::now();
    let (mut previous_daemon, mut previous_tui) = (first_daemon.clone(), first_tui.clone());
    let mut previous_at = started;
    let mut gated_mib = Vec::with_capacity(seconds);
    let mut cpu_pct = Vec::with_capacity(seconds);
    for second in 1..=seconds {
        let due = started + Duration::from_secs(second as u64);
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        let daemon_sample = metrics::sample(daemon)?;
        let tui_sample = metrics::sample(tui)?;
        let now = Instant::now();
        if let (Some(daemon_bytes), Some(tui_bytes)) = (daemon_sample.gated(), tui_sample.gated()) {
            gated_mib.push((daemon_bytes + tui_bytes) as f64 / MIB);
        }
        let wall = now - previous_at;
        if let (Some(daemon_cpu), Some(tui_cpu)) = (
            metrics::cpu_percent(&previous_daemon, &daemon_sample, wall),
            metrics::cpu_percent(&previous_tui, &tui_sample, wall),
        ) {
            cpu_pct.push(daemon_cpu + tui_cpu);
        }
        (previous_daemon, previous_tui, previous_at) = (daemon_sample, tui_sample, now);
    }
    let wall = previous_at - started;
    Ok(Window {
        gated_mib,
        cpu_pct,
        daemon_cpu_pct: metrics::cpu_percent(&first_daemon, &previous_daemon, wall),
        tui_cpu_pct: metrics::cpu_percent(&first_tui, &previous_tui, wall),
        last_daemon: previous_daemon,
        last_tui: previous_tui,
    })
}

/// Three turns with a tool call each, the picker, the session tree and
/// `/session`, in the attached terminal.
fn activity(bench: &Bench, terminal: &Terminal) -> Result<(), Failure> {
    for turn in 1..=ACTIVITY_TURNS {
        bench.script([
            Response::text("Checking.").with_tool_call(
                &format!("call_activity_{turn}"),
                "bash",
                &json!({"command": format!("echo activity-{turn}")}),
            ),
            Response::text(&format!("Turn {turn} is done.")),
        ]);
        let prompt = format!("perf activity turn {turn}");
        command(terminal, &prompt, screen::working())?;
        let run = bench
            .active_run(bench.target)
            .map_err(|error| Failure::new(format!("GetActiveRun: {error}"), None))?;
        if let Some(run) = run {
            let run = bench
                .wait_run(run.id, TURN_LIMIT)
                .map_err(|error| Failure::new(format!("GetRun: {error}"), None))?;
            if run.state != RunState::Completed {
                return Err(Failure::new(
                    format!("activity turn {turn} ended {:?}", run.state),
                    Some(terminal.contents()),
                ));
            }
        }
        terminal.wait_for(!screen::working(), PREDICATE_TIMEOUT)?;
    }
    command(terminal, "/resume", screen::picker_open())?;
    escape_to_chat(terminal, screen::PICKER_TITLE)?;
    // The tree holds further commands until its first page arrives, which
    // takes a while on a long chat.
    command_within(terminal, "/tree", screen::tree_open(), SLOW_LIMIT)?;
    escape_to_chat(terminal, screen::TREE_TITLE)?;
    // `/session` reads the whole history's statistics, which takes a
    // while on a long chat; it is not what this case measures.
    command_within(
        terminal,
        "/session",
        Predicate::contains(screen::SESSION_TITLE),
        SLOW_LIMIT,
    )?;
    terminal.quiet(SETTLE_QUIET, SETTLE_LIMIT)?;
    Ok(())
}

/// Types `text` into the empty editor, presses Enter and waits for `then`.
fn command(terminal: &Terminal, text: &str, then: Predicate) -> Result<(), Failure> {
    command_within(terminal, text, then, PREDICATE_TIMEOUT)
}

fn command_within(
    terminal: &Terminal,
    text: &str,
    then: Predicate,
    limit: Duration,
) -> Result<(), Failure> {
    terminal.wait_for(screen::editor_empty(), PREDICATE_TIMEOUT)?;
    terminal.write(text.as_bytes())?;
    terminal.wait_for(screen::editor_text(text), PREDICATE_TIMEOUT)?;
    let shown = terminal.expect(then);
    terminal.write(keys::ENTER)?;
    shown.wait(limit)?;
    Ok(())
}

/// Esc closes the overlay showing `title` and returns to the chat's empty
/// editor.
fn escape_to_chat(terminal: &Terminal, title: &str) -> Result<(), Failure> {
    let back = terminal.expect(Predicate::all([
        !Predicate::contains(title),
        screen::editor_empty(),
    ]));
    terminal.write(keys::ESCAPE)?;
    back.wait(PREDICATE_TIMEOUT)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_output_in_an_idle_window_fails_the_case() {
        let case = Case::new("rss.idle_fresh", Kind::IdleFresh, 0, 30);
        let before = Activity {
            chunks: 40,
            bytes: 9_000,
            ..Activity::default()
        };
        let mut quiet = Collected::new("MiB");
        assert_eq!(redraws(&case, before, before, &mut quiet), (0, 0));
        assert!(quiet.problems.is_empty(), "{:?}", quiet.problems);
        assert_eq!(quiet.breakdown["output_chunks"], [0.0]);
        // One redraw writes at least the cursor's state.
        let after = Activity {
            chunks: 41,
            bytes: 9_006,
            ..before
        };
        let mut drawn = Collected::new("MiB");
        assert_eq!(redraws(&case, before, after, &mut drawn), (1, 6));
        assert_eq!(drawn.breakdown["output_bytes"], [6.0]);
        let [problem] = drawn.problems.as_slice() else {
            panic!("{:?}", drawn.problems);
        };
        assert!(
            problem.starts_with("rss.idle_fresh: 6 bytes of output in 1 chunks during"),
            "{problem}"
        );
    }
}
