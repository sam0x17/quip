//! The traced pass (performance design 4.11 and 4.13).
//!
//! The gated attach and keystroke scenarios run untraced. This pass runs a
//! daemon and one terminal per fixture with `QUIP_PERF_TRACE` naming
//! `trace/<fixture>/` in the run directory, and reads what only their traces
//! show:
//!
//! - B2f, `frame.build` and `frame.build.<cause>`: from the receipt of the
//!   event that made a frame due to the frame on the terminal, for every
//!   frame of the pass. Gated at 50 ms p95 in full mode, reported in smoke.
//! - The idle-frame gate, `check.trace.idle_frames`: every frame drawn while
//!   the attached client sits idle. The fixtures' windows are saturated, so
//!   the logo is out of view and its frames count too.
//! - B4i: `ipc.attach_requests` and `ipc.attach_response_bytes` before the
//!   client's `attach_done` mark, and, against the first fixture, the
//!   largest response of each action during the attach and 2 s after it
//!   (`ipc.attach_independence`) and the most bytes of stored records the
//!   daemon read for one request of each action the attach sent
//!   (`ipc.record_independence`). `get_session_stats` reads the whole
//!   session by design, so its record bytes are only reported. The
//!   worker's own requests are sent before the mark, but three that the
//!   attach starts on other connections are not ordered before it: the
//!   extension command listing, a durable chat's inventory read and the MCP
//!   watch's first view. Each counts in the first two figures, and in what
//!   `ipc.record_independence` compares, only when it was sent before the
//!   mark, so a slow run can count up to three fewer requests than a fast
//!   one; `ipc.attach_independence` covers them either way.
//! - The timing turn's breakdown (design 4.10, [`timing`]): a
//!   `turn.<fixture>` row of the report's timings from the daemon's
//!   executor spans, `timing.residual_pct` and `timing.generate_agreement`
//!   against the fake backend's timestamps (gated in full mode), and
//!   `check.trace.timing`, the span kinds or served requests the turn's
//!   trace lacks. In smoke the streaming turn on `tail` is the timing
//!   turn; in full mode it runs on `long-active` (design Q12: 900K active
//!   tokens and no checkpoint, the context projection, request building and
//!   the turn's harness time are measured on), with a traced daemon and
//!   terminal of its own after the fixtures, which attaches, starts the turn
//!   and detaches. That run is checked as the others are, but adds no frames
//!   or attach figures.
//! - `check.trace`: traces that are missing or incomplete, including any
//!   with dropped records, traces holding a path, a fixture's content
//!   marker or the chat's ID, steps that failed, and record bytes that
//!   cannot be trusted: none for `bind_session` or `read_branch`, under half
//!   of `read_branch`'s page, or a journal job tagged `executor` that was
//!   queued and ran while the daemon handled an attach request.
//!
//! Each fixture's run attaches with `quip resume <target>`, waits until the
//! screen has been quiet for 2 s (which covers B4i's 2 s), samples the idle
//! window, types keys into the editor and, on the streaming fixture, types
//! more while a turn streams text and calls tools. It then detaches and
//! stops the daemon, which ends both traces, and checks the turn completed.
//! A timing fixture that is not one of them only starts its turn.

use super::{
    Bench, BenchOptions, Case, Collected, Keys, Kind, Measured, PREDICATE_TIMEOUT, Recorder, SIZE,
    TuiMode,
    attach::{Failure, close, detach, fail},
    check_measurement, file_label, keys, timing,
};
use crate::{
    Error, daemon,
    fixtures::FixtureCache,
    report::{IpcAction, IpcWindow, Measurement, Report},
    screen,
    synth::Profile,
    trace_read::{self, AttachIpc, TraceFile},
};
use quip_runtime::perf_trace::{self, Frame};
use serde_json::json;
use std::{collections::BTreeMap, path::Path, time::Duration};

/// B4i's window after `attach_done`.
pub const AFTER_ATTACH: Duration = Duration::from_secs(2);
/// B4i's bounds (design 3).
pub const MAX_ATTACH_REQUESTS: f64 = 16.0;
pub const MAX_ATTACH_RESPONSE_BYTES: f64 = 2.5 * 1_048_576.0;
pub const RESPONSE_ALLOWANCE_BYTES: f64 = 1_024.0;
pub const RECORD_ALLOWANCE_BYTES: f64 = 65_536.0;
/// B2f's budget.
pub const FRAME_BUDGET_MS: f64 = 50.0;
/// The frame interval of B2f's parity target; reported, not gated.
pub const PARITY_FRAME_MS: f64 = 16.0;
/// Record bytes reported but not compared.
const WHOLE_SESSION_READS: &[&str] = &["get_session_stats"];
/// Attach actions the daemon answers from stored records. A traced attach
/// that counts no record bytes for them has lost the attribution that
/// `ipc.record_independence` compares.
const RECORD_READS: &[&str] = &["bind_session", "read_branch"];
/// The attach action whose response is a page of stored nodes, so its
/// records make up at least half of its largest response.
const PAGE_READ: &str = "read_branch";
/// Quiet before the idle window, as the untraced idle cases wait.
const IDLE_QUIET: Duration = Duration::from_secs(2);
const QUIET_LIMIT: Duration = Duration::from_secs(15);

/// What the traced pass runs.
#[derive(Clone, Debug, PartialEq)]
pub struct Traced {
    /// Fixtures, smallest first; B4i compares each later one with the first.
    pub fixtures: Vec<Profile>,
    /// The fixture whose run also streams a turn; it must run turns.
    pub streaming: Option<Profile>,
    /// The fixture whose turn the timing breakdown reads; it must run
    /// turns. The streaming fixture's own turn when they match, otherwise
    /// a run of its own after the fixtures, which only runs the turn.
    pub timing: Option<Profile>,
    /// The idle window.
    pub idle: Duration,
    /// Keys typed while idle, and again while the turn streams.
    pub keys: usize,
}

impl Traced {
    /// CI's: `tail` against `small`, a 5 s idle window, 20 keys idle and 20
    /// while a turn streams on `tail`, the timing turn.
    pub fn smoke() -> Self {
        Self {
            fixtures: vec![Profile::Tail, Profile::Small],
            streaming: Some(Profile::Tail),
            timing: Some(Profile::Tail),
            idle: Duration::from_secs(5),
            keys: 20,
        }
    }

    /// Full mode's: `medium`, `long` and `xl`, a 10 s idle window and 100
    /// keys each way, the streaming turn on `long` and the timing turn on
    /// `long-active`.
    pub fn full() -> Self {
        Self {
            fixtures: vec![Profile::Medium, Profile::Long, Profile::Xl],
            streaming: Some(Profile::Long),
            timing: Some(Profile::LongActive),
            idle: Duration::from_secs(10),
            keys: 100,
        }
    }
}

/// When each step of a fixture's run began, on the trace clock.
#[derive(Clone, Copy, Debug, Default)]
struct Steps {
    idle: Option<(u64, u64)>,
    keys: Option<u64>,
    streaming: Option<u64>,
    detach: Option<u64>,
}

impl Steps {
    /// The step a frame that started at `t_us` belongs to.
    fn of(&self, t_us: u64, attach_done: Option<u64>) -> &'static str {
        let after = |start: Option<u64>| start.is_some_and(|start| t_us >= start);
        if after(self.detach) {
            "detach"
        } else if after(self.streaming) {
            "streaming"
        } else if after(self.keys) {
            "keys"
        } else if self
            .idle
            .is_some_and(|(from, to)| (from..=to).contains(&t_us))
        {
            "idle"
        } else if after(attach_done) {
            "settle"
        } else {
            "attach"
        }
    }
}

/// One fixture's traces and figures.
struct Run {
    profile: Profile,
    attach: Option<AttachIpc>,
    frames: Vec<(&'static str, Frame)>,
}

/// Runs the pass and adds its results to `report` and its notes to
/// `notes`; returns why it stopped early when the measured binary changed.
#[allow(clippy::too_many_arguments)]
pub(super) fn run(
    traced: &Traced,
    cache: &FixtureCache,
    options: &BenchOptions,
    directory: &Path,
    recorder: &Recorder,
    report: &mut Report,
    measured: &mut Measured,
    notes: &mut Vec<String>,
) -> Result<Option<String>, Error> {
    let mut profiles = traced.fixtures.clone();
    profiles.extend(traced.timing.filter(|timing| !profiles.contains(timing)));
    eprintln!("quip-perf: traced pass ({} fixtures)", profiles.len());
    let traces = directory.join("trace");
    daemon::private_directory(&traces)?;
    let mut problems = Vec::new();
    let mut idle_frames = 0_usize;
    let mut runs = Vec::new();
    let mut rows = Vec::new();
    let mut turns = Vec::new();
    let mut refused = None;
    for &profile in &profiles {
        // A timing fixture of its own only runs the turn.
        let ui = traced.fixtures.contains(&profile);
        if let Some(change) = measured.changed() {
            refused = Some(change);
            break;
        }
        eprintln!("quip-perf:   trace.{profile}");
        let label = file_label(profile);
        let trace_directory = traces.join(&label);
        daemon::private_directory(&trace_directory)?;
        // QUIP_PERF_TRACE must be absolute; `--out` may not be.
        let trace_directory = std::fs::canonicalize(&trace_directory)?;
        let options = BenchOptions {
            trace: Some(trace_directory.clone()),
            ..options.clone()
        };
        let mut bench = match Bench::start(cache, profile, &options, true) {
            Ok(bench) => bench,
            Err(error) => {
                problems.push(format!(
                    "trace.{profile}: the daemon did not start: {error}"
                ));
                continue;
            }
        };
        let target = bench.target.to_string();
        let fixture = (&bench.fixture.manifest).into();
        if !report.environment.fixtures.contains(&fixture) {
            report.environment.fixtures.push(fixture);
        }
        let case = Case::new(
            &format!("trace.{label}"),
            Kind::Keys(Keys::Idle),
            0,
            traced.keys,
        );
        let mut collected = Collected::new("ms");
        let mut steps = Steps::default();
        if let Err(failure) = fixture_steps(
            &bench,
            traced,
            &case,
            ui,
            recorder,
            &mut collected,
            &mut steps,
        ) {
            fail(recorder, &case, "setup", failure, &mut collected);
        }
        bench.stop();
        let served = timing::served(&bench.backend().records(), timing::Clock::now());
        drop(bench);
        problems.extend(collected.problems);

        let files = trace_read::read_directory(&trace_directory)?;
        let private = [trace_read::PRIVATE, &[("the chat's ID", target.as_str())]].concat();
        for file in &files {
            problems.extend(
                file.leaks(&private)?
                    .into_iter()
                    .map(|leak| format!("trace.{profile}: {leak}")),
            );
        }
        let mut run = Run {
            profile,
            attach: None,
            frames: Vec::new(),
        };
        match analyze(&files, &steps, &mut run) {
            Ok(idle) => {
                idle_frames += idle.len();
                for frame in idle {
                    rows.push(json!({
                        "fixture": profile.to_string(),
                        "idle_frame": frame.cause,
                        "t_us": frame.t_us,
                    }));
                }
            }
            Err(found) => problems.extend(
                found
                    .into_iter()
                    .map(|problem| format!("trace.{profile}: {problem}")),
            ),
        }
        for (step, frame) in &run.frames {
            rows.push(json!({
                "fixture": profile.to_string(),
                "step": step,
                "cause": frame.cause,
                "ms": trace_read::frame_ms(frame),
                "event_us": frame.event_us,
                "build_us": frame.build_us,
                "draw_us": frame.draw_us,
                "rows_total": frame.rows_total,
                "transcript_rerenders": frame.transcript_rerenders,
                "logo_visible": frame.logo_visible,
            }));
        }
        if let Some(attach) = &run.attach {
            rows.push(json!({"fixture": profile.to_string(), "attach": attach}));
        }
        if traced.timing == Some(profile) {
            let turn = timing::turn(&format!("turn.{label}"), &files, &served);
            rows.push(json!({
                "fixture": profile.to_string(),
                "timing": turn.timing,
                "residual_pct": turn.residual_pct,
                "generate_agreement": turn.agreement,
            }));
            turns.push(turn);
        }
        if ui {
            runs.push(run);
        }
    }
    frames(&runs, report);
    attach_figures(&runs, report);
    let expected = usize::from(traced.timing.is_some() && refused.is_none());
    let (timings, results) = timing::results(&turns, expected);
    if !timings.is_empty() {
        notes.push(timing::OVERLAP.into());
    }
    report.timings.extend(timings);
    report.results.extend(results);
    let timing_problems: Vec<String> = turns
        .iter()
        .flat_map(|turn| &turn.problems)
        .map(|problem| format!("timing: {problem}"))
        .collect();
    for problem in &timing_problems {
        eprintln!("quip-perf:     {problem}");
    }
    rows.extend(
        timing_problems
            .iter()
            .map(|problem| json!({"problem": recorder.redactor.text(problem)})),
    );
    report
        .results
        .push(check_measurement("check.trace.idle_frames", idle_frames));
    for problem in &problems {
        eprintln!("quip-perf:     {problem}");
    }
    report
        .results
        .push(check_measurement("check.trace", problems.len()));
    rows.extend(
        problems
            .iter()
            .map(|problem| json!({"problem": recorder.redactor.text(problem)})),
    );
    recorder.rows("trace", &rows)?;
    Ok(refused)
}

/// Attach, idle, keys, the streaming turn and detach, on one terminal;
/// without `ui`, only attach, start the turn and detach.
fn fixture_steps(
    bench: &Bench,
    traced: &Traced,
    case: &Case,
    ui: bool,
    recorder: &Recorder,
    collected: &mut Collected,
    steps: &mut Steps,
) -> Result<(), Failure> {
    let target = bench.target.to_string();
    let mut terminal = bench.terminal(&["resume", &target], SIZE, TuiMode::Fullscreen, None)?;
    if let Err(timeout) = terminal.wait_for(screen::attached(&bench.marker), PREDICATE_TIMEOUT) {
        close(terminal);
        return Err(timeout.into());
    }
    // At least B4i's 2 s after the attach.
    std::thread::sleep(AFTER_ATTACH);
    if terminal.quiet(IDLE_QUIET, QUIET_LIMIT).is_err() {
        collected.problem(format!(
            "{}: the screen did not stay quiet for {} s within {} s",
            case.id,
            IDLE_QUIET.as_secs(),
            QUIET_LIMIT.as_secs()
        ));
    }
    if ui {
        let from = perf_trace::now_us();
        std::thread::sleep(traced.idle);
        steps.idle = Some((from, perf_trace::now_us()));

        steps.keys = Some(perf_trace::now_us());
        keys::type_into_editor(&terminal, case, recorder, collected)?;
    }
    let mut run = None;
    let streaming = traced.streaming == Some(bench.profile) || !ui;
    let streaming_case = Case::new(
        &format!("{}.streaming", case.id),
        Kind::Keys(Keys::StreamingTools),
        0,
        traced.keys,
    );
    if streaming {
        steps.streaming = Some(perf_trace::now_us());
        run = keys::start_turn(bench, &terminal, Keys::StreamingTools, traced.keys)?;
        if ui {
            keys::type_into_editor(&terminal, &streaming_case, recorder, collected)?;
        }
    }
    steps.detach = Some(perf_trace::now_us());
    detach(&mut terminal, false)?;
    match run {
        Some(run) => keys::finish_turn(bench, &streaming_case, run, collected),
        None if streaming => collected.problem(format!(
            "{}: no run was active after the prompt",
            streaming_case.id
        )),
        None => {}
    }
    Ok(())
}

/// Checks one fixture's traces and fills `run`; returns the idle frames.
fn analyze(files: &[TraceFile], steps: &Steps, run: &mut Run) -> Result<Vec<Frame>, Vec<String>> {
    let mut problems = Vec::new();
    for file in files {
        for problem in &file.problems {
            problems.push(format!("{}: {problem}", file.name()));
        }
    }
    let one = |role: &str| {
        let found: Vec<&TraceFile> = files.iter().filter(|file| file.role == role).collect();
        match found.as_slice() {
            [file] => Ok(*file),
            _ => Err(format!(
                "{} {role} traces, where one was expected",
                found.len()
            )),
        }
    };
    let (daemon, client) = match (one("daemon"), one("tui")) {
        (Ok(daemon), Ok(client)) => (daemon, client),
        (daemon, client) => {
            problems.extend(daemon.err());
            problems.extend(client.err());
            return Err(problems);
        }
    };
    if !daemon.complete() || !client.complete() {
        return Err(problems);
    }
    let done = client.mark(trace_read::ATTACH_DONE);
    run.frames = client
        .frames()
        .map(|frame| (steps.of(frame.t_us, done), frame.clone()))
        .collect();
    match trace_read::attach_ipc(client, daemon, AFTER_ATTACH.as_micros() as u64) {
        Ok(attach) => {
            problems.extend(attribution(&attach));
            run.attach = Some(attach);
        }
        Err(problem) => problems.push(problem),
    }
    let idle = match steps.idle {
        Some((from, to)) => trace_read::idle_frames(client, from, to, false)
            .into_iter()
            .cloned()
            .collect(),
        None => Vec::new(),
    };
    if problems.is_empty() {
        Ok(idle)
    } else {
        Err(problems)
    }
}

/// Why `attach`'s record bytes do not measure what its requests read.
fn attribution(attach: &AttachIpc) -> Vec<String> {
    let mut problems = Vec::new();
    for &action in RECORD_READS {
        let Some(counts) = attach.actions.get(action) else {
            problems.push(format!(
                "the attach sent no {action}, whose record bytes B4i compares"
            ));
            continue;
        };
        match counts.record_bytes {
            None | Some(0) => problems.push(format!(
                "the daemon counted no record bytes for {action}, which reads stored records"
            )),
            Some(bytes)
                if action == PAGE_READ && bytes.saturating_mul(2) < counts.largest_response =>
            {
                problems.push(format!(
                    "the daemon counted {bytes} record bytes for a {} byte {action} page, under half of it",
                    counts.largest_response
                ));
            }
            Some(_) => {}
        }
    }
    for (action, jobs) in &attach.untagged_jobs {
        problems.push(format!(
            "{jobs} journal jobs tagged executor were queued and ran while the daemon handled \
             {action}, so its record bytes leave them out"
        ));
    }
    problems
}

/// B2f over every frame of the pass, and per cause.
fn frames(runs: &[Run], report: &mut Report) {
    let all: Vec<&Frame> = runs
        .iter()
        .flat_map(|run| run.frames.iter().map(|(_, frame)| frame))
        .collect();
    if all.is_empty() {
        return;
    }
    let measure = |id: String, frames: &[&Frame]| {
        let samples: Vec<f64> = frames
            .iter()
            .map(|frame| trace_read::frame_ms(frame))
            .collect();
        let mut measurement = Measurement::from_samples(id, "ms", &samples, Some(FRAME_BUDGET_MS));
        let over = samples.iter().filter(|ms| **ms > PARITY_FRAME_MS).count();
        measurement.breakdown.insert(
            "over_16ms_pct".into(),
            Some(crate::report::tidy(
                over as f64 * 100.0 / samples.len() as f64,
            )),
        );
        let median =
            |values: Vec<f64>| crate::stats::summarize(&values).map(|s| crate::report::tidy(s.p50));
        measurement.breakdown.insert(
            "build_ms_p50".into(),
            median(frames.iter().map(|f| f.build_us as f64 / 1e3).collect()),
        );
        measurement.breakdown.insert(
            "draw_ms_p50".into(),
            median(frames.iter().map(|f| f.draw_us as f64 / 1e3).collect()),
        );
        measurement
    };
    report.results.push(measure("frame.build".into(), &all));
    let mut causes: BTreeMap<&str, Vec<&Frame>> = BTreeMap::new();
    for frame in &all {
        causes.entry(frame.cause.as_ref()).or_default().push(frame);
    }
    for (cause, frames) in causes {
        report
            .results
            .push(measure(format!("frame.build.{cause}"), &frames));
    }
}

/// B4i: each fixture's attach, and the later fixtures against the first.
fn attach_figures(runs: &[Run], report: &mut Report) {
    let attaches: Vec<(Profile, &AttachIpc)> = runs
        .iter()
        .filter_map(|run| Some((run.profile, run.attach.as_ref()?)))
        .collect();
    if attaches.is_empty() {
        return;
    }
    for (profile, attach) in &attaches {
        report.ipc.insert(
            format!("attach.{}", file_label(*profile)),
            IpcWindow {
                requests_before_attach_done: attach.requests,
                bytes: attach.response_bytes,
                actions: attach
                    .actions
                    .iter()
                    .map(|(action, counts)| {
                        (
                            action.clone(),
                            IpcAction {
                                requests: counts.requests,
                                max_response_bytes: counts.largest_response,
                                record_bytes: counts.record_bytes,
                            },
                        )
                    })
                    .collect(),
            },
        );
    }
    let per_fixture = |value: fn(&AttachIpc) -> u64| -> Vec<f64> {
        attaches
            .iter()
            .map(|(_, attach)| value(attach) as f64)
            .collect()
    };
    let labelled = |mut measurement: Measurement, values: &[f64]| {
        for ((profile, _), value) in attaches.iter().zip(values) {
            measurement
                .breakdown
                .insert(file_label(*profile), Some(*value));
        }
        measurement
    };
    let requests = per_fixture(|attach| attach.requests);
    report.results.push(labelled(
        Measurement::from_samples(
            "ipc.attach_requests",
            "requests",
            &requests,
            Some(MAX_ATTACH_REQUESTS),
        ),
        &requests,
    ));
    let bytes = per_fixture(|attach| attach.response_bytes);
    report.results.push(labelled(
        Measurement::from_samples(
            "ipc.attach_response_bytes",
            "bytes",
            &bytes,
            Some(MAX_ATTACH_RESPONSE_BYTES),
        ),
        &bytes,
    ));
    let Some(((_, smallest), larger)) = attaches.split_first() else {
        return;
    };
    if larger.is_empty() {
        return;
    }
    let mut responses = Measurement::from_samples(
        "ipc.attach_independence",
        "bytes",
        &larger
            .iter()
            .map(|(_, attach)| largest_excess(smallest, attach, false))
            .collect::<Vec<_>>(),
        Some(RESPONSE_ALLOWANCE_BYTES),
    );
    let mut records = Measurement::from_samples(
        "ipc.record_independence",
        "bytes",
        &larger
            .iter()
            .map(|(_, attach)| largest_excess(smallest, attach, true))
            .collect::<Vec<_>>(),
        Some(RECORD_ALLOWANCE_BYTES),
    );
    for (profile, attach) in larger {
        for (measurement, records) in [(&mut responses, false), (&mut records, true)] {
            measurement.breakdown.insert(
                file_label(*profile),
                Some(largest_excess(smallest, attach, records)),
            );
        }
    }
    report.results.push(responses);
    report.results.push(records);
}

/// The most `large` exceeds `small` by for one action: in its largest
/// response over the window, or (`records`) in the record bytes one
/// request of an attach action read, whole-session reads aside. Zero when
/// nothing is larger.
fn largest_excess(small: &AttachIpc, large: &AttachIpc, records: bool) -> f64 {
    let excess = if records {
        trace_read::excess(
            small,
            large,
            |action| action.record_bytes,
            |action| {
                large.attach_actions.contains(action) && !WHOLE_SESSION_READS.contains(&action)
            },
        )
    } else {
        trace_read::excess(
            small,
            large,
            |action| Some(action.largest_response),
            |_| true,
        )
    };
    excess.first().map_or(0, |(_, bytes)| (*bytes).max(0)) as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace_read::ActionIpc;

    fn attach(read_branch_records: u64, session_response: u64) -> AttachIpc {
        AttachIpc {
            requests: 9,
            response_bytes: 80_000,
            attach_actions: ["read_branch", "get_session_stats"]
                .map(String::from)
                .into(),
            actions: [
                (
                    "read_branch".to_owned(),
                    ActionIpc {
                        requests: 1,
                        largest_response: 74_000,
                        record_bytes: Some(read_branch_records),
                    },
                ),
                (
                    "get_session".to_owned(),
                    ActionIpc {
                        requests: 8,
                        largest_response: session_response,
                        record_bytes: Some(400),
                    },
                ),
                (
                    "get_session_stats".to_owned(),
                    ActionIpc {
                        requests: 1,
                        largest_response: 300,
                        record_bytes: Some(read_branch_records * 50),
                    },
                ),
            ]
            .into(),
            ..AttachIpc::default()
        }
    }

    fn report() -> Report {
        Report::new(
            crate::report::Mode::Smoke,
            time::OffsetDateTime::UNIX_EPOCH,
            Vec::new(),
            crate::report::Build::default(),
            crate::report::Hardware::default(),
        )
    }

    #[test]
    fn independence_compares_each_later_fixture_with_the_first() {
        let runs = [
            Run {
                profile: Profile::Tail,
                attach: Some(attach(70_000, 900)),
                frames: Vec::new(),
            },
            Run {
                profile: Profile::Small,
                attach: Some(attach(70_000 + 100_000, 900 + 2_000)),
                frames: Vec::new(),
            },
        ];
        let mut report = report();
        attach_figures(&runs, &mut report);
        report.settle();
        let result = |id: &str| {
            report
                .results
                .iter()
                .find(|result| result.id == id)
                .unwrap_or_else(|| panic!("{id}"))
                .clone()
        };
        assert_eq!(result("ipc.attach_requests").max, Some(9.0));
        assert_eq!(result("ipc.attach_requests").breakdown["small"], Some(9.0));
        assert_eq!(result("ipc.attach_independence").max, Some(2_000.0));
        // Only attach actions count, and whole-session reads never do.
        assert_eq!(result("ipc.record_independence").max, Some(100_000.0));
        for id in ["ipc.attach_independence", "ipc.record_independence"] {
            assert_eq!(
                result(id).judge(crate::report::Mode::Smoke, false),
                crate::report::Status::Fail,
                "{id}"
            );
        }
        assert_eq!(
            result("ipc.attach_requests").judge(crate::report::Mode::Smoke, false),
            crate::report::Status::Pass
        );
        assert_eq!(report.ipc["attach.small"].requests_before_attach_done, 9);
        assert_eq!(
            report.ipc["attach.small"].actions["read_branch"].record_bytes,
            Some(170_000)
        );
        // An unchanged history reads the same.
        let same = [
            Run {
                profile: Profile::Tail,
                attach: Some(attach(70_000, 900)),
                frames: Vec::new(),
            },
            Run {
                profile: Profile::Small,
                attach: Some(attach(70_000, 950)),
                frames: Vec::new(),
            },
        ];
        let mut report = super::tests::report();
        attach_figures(&same, &mut report);
        let max = |id: &str| report.results.iter().find(|r| r.id == id).unwrap().max;
        assert_eq!(max("ipc.attach_independence"), Some(50.0));
        assert_eq!(max("ipc.record_independence"), Some(0.0));
    }

    #[test]
    fn record_bytes_must_measure_the_reads_of_the_attach() {
        let reads = |bind_session: Option<u64>, read_branch: Option<u64>| AttachIpc {
            actions: [("bind_session", bind_session), ("read_branch", read_branch)]
                .into_iter()
                .map(|(action, record_bytes)| {
                    (
                        action.to_owned(),
                        ActionIpc {
                            requests: 1,
                            largest_response: 74_000,
                            record_bytes,
                        },
                    )
                })
                .collect(),
            ..AttachIpc::default()
        };
        assert_eq!(
            attribution(&reads(Some(454), Some(73_000))),
            Vec::<String>::new()
        );
        // A daemon that lost a request's slot counts nothing for it.
        let lost = attribution(&reads(Some(0), None));
        assert_eq!(lost.len(), 2, "{lost:?}");
        assert!(
            lost[0].contains("no record bytes for bind_session"),
            "{lost:?}"
        );
        assert!(
            lost[1].contains("no record bytes for read_branch"),
            "{lost:?}"
        );
        // A page whose records are under half of it was partly read
        // elsewhere.
        let partial = attribution(&reads(Some(454), Some(30_000)));
        assert_eq!(partial.len(), 1, "{partial:?}");
        assert!(partial[0].contains("under half"), "{partial:?}");
        let mut missing = reads(Some(454), Some(73_000));
        missing.actions.remove("bind_session");
        missing.untagged_jobs.insert("get_chat_models".into(), 2);
        let found = attribution(&missing);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].contains("sent no bind_session"), "{found:?}");
        assert!(found[1].contains("2 journal jobs"), "{found:?}");
        assert!(found[1].contains("get_chat_models"), "{found:?}");
    }

    #[test]
    fn frames_are_judged_together_and_per_cause() {
        let frame = |cause: &'static str, build_us| Frame {
            t_us: 1,
            cause: cause.into(),
            event_us: 10_000,
            build_us,
            draw_us: 1_000,
            ..Frame::default()
        };
        let runs = [Run {
            profile: Profile::Tail,
            attach: None,
            frames: vec![
                ("keys", frame("key", 2_000)),
                ("keys", frame("key", 3_000)),
                ("streaming", frame("update", 60_000)),
            ],
        }];
        let mut report = report();
        frames(&runs, &mut report);
        let ids: Vec<&str> = report.results.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            ids,
            ["frame.build", "frame.build.key", "frame.build.update"]
        );
        assert_eq!(report.results[1].max, Some(14.0));
        assert_eq!(report.results[2].max, Some(71.0));
        assert_eq!(
            report.results[0].breakdown["over_16ms_pct"],
            Some(33.333333)
        );
        assert!(
            report
                .results
                .iter()
                .all(|r| r.budget == Some(FRAME_BUDGET_MS))
        );
    }

    #[test]
    fn frames_are_placed_in_their_steps() {
        let steps = Steps {
            idle: Some((100, 200)),
            keys: Some(300),
            streaming: Some(400),
            detach: Some(500),
        };
        let at = |t_us| steps.of(t_us, Some(50));
        assert_eq!(steps.of(10, Some(50)), "attach");
        assert_eq!(at(60), "settle");
        assert_eq!(at(150), "idle");
        assert_eq!(at(250), "settle");
        assert_eq!(at(350), "keys");
        assert_eq!(at(450), "streaming");
        assert_eq!(at(550), "detach");
        assert_eq!(Steps::default().of(10, None), "attach");
    }
}
