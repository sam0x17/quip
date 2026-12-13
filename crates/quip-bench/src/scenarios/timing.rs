//! Where the traced turn's time went (performance design 4.10).
//!
//! The daemon's executor spans (`span` records, `quip_agent::perf`) divide
//! each run's wall time, from its `run` span, by the spans directly inside
//! it, which follow one another:
//!
//! - backend: `generate` (the request's start to its stream's end) less
//!   its `request_send` and `preview` sums, `count_tokens`, and the part of
//!   a `compaction` the fake backend spent serving its summary request;
//! - harness: `load_context`, `context_costs`, `prepare_request`, each
//!   request's `request_send` (the executor serializing and writing it) and
//!   `preview` (its preview updates and flushes), `commit`, `tool_dispatch`
//!   (with the tool's dispatch check) and `tool_settle`, their journal
//!   writes included, and the rest of a compaction;
//! - queue: `admission`; retry: `retry_wait`; tool: `tool_execute`.
//!
//! `stream_cpu`, the executor's own time reading, decoding and assembling
//! its open streams, lies within the backend's `generate` time, so it is
//! shown beside the categories and not added to them. [`OVERLAP`] says so
//! in the report's notes. The residual is the wall time no span covers: the
//! executor's decisions between spans, the journal reads outside them, and
//! any wait for settings that cannot be read.
//!
//! Each `generate` span, from the end of its `request_send` sum, which
//! stands for the request written, is set against the request the fake
//! backend received during it, from the request's arrival to its last byte.
//! They agree when they differ by at most max(5 ms, 2%) of the backend's
//! time.
//! `timing.generate_agreement` is the largest difference as a share of that
//! allowance and `timing.residual_pct` the largest run's residual; both
//! are gated in full mode and reported in smoke. `check.trace.timing`
//! counts what the turn's trace lacks or cannot divide: a span kind a tool
//! round records, a served request for a `generate` span, and a span
//! directly inside a run that overlaps the one before it or lies outside
//! its run, as the spans of a tool that outlived a dropped run do. Such a
//! span counts only where it lies inside its run and after the one before
//! it, so the residual stays the share no span covers.

use crate::{
    fake_backend::{RequestRecord, Route},
    proxy::{Outcome, ProxyRecord},
    report::{Measurement, Timing, tidy},
    trace_read::TraceFile,
};
use quip_agent::perf::Kind;
use quip_runtime::perf_trace::{self, Span};
use std::{collections::BTreeMap, time::Instant};

/// The residual's budget, in percent of the turn's wall time.
pub const RESIDUAL_BUDGET_PCT: f64 = 5.0;
/// A `generate` span agrees with the backend within the larger of this
/// floor and this share of the backend's time.
pub const AGREEMENT_FLOOR_US: f64 = 5_000.0;
pub const AGREEMENT_SHARE: f64 = 0.02;
/// The agreement result's budget: the difference over its allowance.
pub const AGREEMENT_BUDGET: f64 = 1.0;
/// How far a served request's arrival may lie outside its `generate` span
/// on the shared clock.
const MATCH_SLACK_US: u64 = 1_000;
/// How far a span's ends may stray from their order: the daemon places its
/// spans on the trace clock from one reading of both clocks and rounds them
/// to whole microseconds.
const CLOCK_SLACK_US: u64 = 50;

/// The span kinds of a turn that counts tokens and calls a tool. The
/// daemon runs no model retries, and compaction only near its ceiling.
pub const TURN_KINDS: [Kind; 14] = [
    Kind::Run,
    Kind::LoadContext,
    Kind::ContextCosts,
    Kind::PrepareRequest,
    Kind::CountTokens,
    Kind::Admission,
    Kind::Generate,
    Kind::StreamCpu,
    Kind::RequestSend,
    Kind::Preview,
    Kind::Commit,
    Kind::ToolDispatch,
    Kind::ToolExecute,
    Kind::ToolSettle,
];

/// The report's note on what the timing categories still share.
pub const OVERLAP: &str = "Timing: backend `generate` time runs from a request's start to the end \
of its stream, less the executor's own time serializing and writing the request \
(`request_send`) and updating its preview (`preview`), which are harness. It still holds \
the executor reading, decoding and assembling the stream (`stream_cpu`, shown beside the \
categories) and any wait between writing the request and its arrival at the backend.";

/// The harness's monotonic clock against the trace's: an instant and the
/// trace time at it.
#[derive(Clone, Copy, Debug)]
pub struct Clock {
    instant: Instant,
    t_us: u64,
}

impl Clock {
    pub fn now() -> Self {
        Self {
            instant: Instant::now(),
            t_us: perf_trace::now_us(),
        }
    }

    /// `instant` on the trace clock.
    pub(super) fn at(&self, instant: Instant) -> u64 {
        if instant >= self.instant {
            self.t_us
                .saturating_add(perf_trace::micros(instant - self.instant))
        } else {
            self.t_us
                .saturating_sub(perf_trace::micros(self.instant - instant))
        }
    }
}

/// A completion request the fake backend answered, on the trace clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Served {
    /// The whole request had arrived.
    pub received_us: u64,
    /// The reply's last byte was written.
    pub last_us: u64,
}

impl Served {
    fn us(&self) -> u64 {
        self.last_us.saturating_sub(self.received_us)
    }
}

/// The completion requests of `records` that the backend finished.
pub fn served(records: &[RequestRecord], clock: Clock) -> Vec<Served> {
    let mut served: Vec<Served> = records
        .iter()
        .filter(|record| record.route == Route::Completion)
        .filter_map(|record| {
            Some(Served {
                received_us: clock.at(record.received),
                last_us: clock.at(record.last_byte?),
            })
        })
        .collect();
    served.sort_by_key(|served| served.received_us);
    served
}

/// The exchanges of `records` on the proxy's `route` that the engine
/// finished, from each request's arrival at the proxy to the end of its
/// reply.
pub fn served_by_proxy(records: &[ProxyRecord], route: usize, clock: Clock) -> Vec<Served> {
    let mut served: Vec<Served> = records
        .iter()
        .filter(|record| record.route == Some(route) && record.outcome == Outcome::Complete)
        .map(|record| Served {
            received_us: clock.at(record.received),
            last_us: clock.at(record.ended),
        })
        .collect();
    served.sort_by_key(|served| served.received_us);
    served
}

/// One turn's breakdown and its validation figures.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Breakdown {
    pub timing: Timing,
    /// Each run's uncovered share of its wall time, in percent.
    pub residual_pct: Vec<f64>,
    /// Each `generate` span's difference from its served request, as a
    /// share of the allowance.
    pub agreement: Vec<f64>,
    /// What the trace lacks.
    pub problems: Vec<String>,
}

#[derive(Clone, Copy)]
enum Category {
    Harness,
    Backend,
    Queue,
    Retry,
    Tool,
}

fn category(kind: Option<Kind>) -> Category {
    match kind {
        Some(Kind::Generate | Kind::CountTokens) => Category::Backend,
        Some(Kind::Admission) => Category::Queue,
        Some(Kind::RetryWait) => Category::Retry,
        Some(Kind::ToolExecute) => Category::Tool,
        _ => Category::Harness,
    }
}

/// The time the backend spent serving requests within `[from, to]`.
fn serving(served: &[Served], from: u64, to: u64) -> u64 {
    served
        .iter()
        .map(|served| {
            to.min(served.last_us)
                .saturating_sub(from.max(served.received_us))
        })
        .sum()
}

fn milliseconds(sums: BTreeMap<String, u64>) -> BTreeMap<String, Option<f64>> {
    sums.into_iter()
        .map(|(name, us)| (name, Some(tidy(us as f64 / 1e3))))
        .collect()
}

/// The breakdown of the daemon's runs in `spans`, against the requests the
/// backend `served`.
pub fn breakdown(scenario: &str, spans: &[&Span], served: &[Served]) -> Breakdown {
    breakdown_with(scenario, spans, served, &TURN_KINDS)
}

/// [`breakdown`], counting a problem for each kind of `required` that no
/// span of the runs has: a live engine decides itself whether a turn calls
/// a tool.
pub fn breakdown_with(
    scenario: &str,
    spans: &[&Span],
    served: &[Served],
    required: &[Kind],
) -> Breakdown {
    let mut result = Breakdown::default();
    let roots: Vec<&Span> = spans
        .iter()
        .copied()
        .filter(|span| span.run != 0 && span.parent.is_none() && span.name == Kind::Run.name())
        .collect();
    if roots.is_empty() {
        result
            .problems
            .push("the daemon recorded no run span".into());
    }
    let mut sums: [BTreeMap<String, u64>; 5] = Default::default();
    let (mut wall, mut covered, mut stream_cpu) = (0_u64, 0_u64, 0_u64);
    let mut used = vec![false; served.len()];
    let mut seen = Vec::new();
    for root in &roots {
        let run: Vec<&Span> = spans
            .iter()
            .copied()
            .filter(|span| span.run == root.run)
            .collect();
        // Each request's `request_send` and `preview` sums, by its seq.
        let mut harness_sums: BTreeMap<u64, [u64; 2]> = BTreeMap::new();
        for span in &run {
            let index = match Kind::named(&span.name) {
                Some(Kind::RequestSend) => 0,
                Some(Kind::Preview) => 1,
                _ => continue,
            };
            if let Some(parent) = span.parent {
                harness_sums.entry(parent).or_default()[index] += span.dur_us;
            }
        }
        let mut run_covered = 0;
        let root_end = root.t_us + root.dur_us;
        let mut children: Vec<&Span> = run
            .iter()
            .copied()
            .filter(|span| span.parent == Some(root.seq))
            .collect();
        children.sort_by_key(|span| (span.t_us, span.seq));
        let mut previous: Option<&Span> = None;
        for span in children {
            let kind = Kind::named(&span.name);
            let end = span.t_us + span.dur_us;
            let outside = root
                .t_us
                .saturating_sub(span.t_us)
                .max(end.saturating_sub(root_end));
            if outside > CLOCK_SLACK_US {
                result.problems.push(format!(
                    "{} span {} of run {} lies {outside} µs outside its run",
                    span.name, span.seq, span.run
                ));
            }
            let after = previous.map_or(root.t_us, |previous| previous.t_us + previous.dur_us);
            if let Some(previous) = previous
                && span.t_us + CLOCK_SLACK_US < after
            {
                result.problems.push(format!(
                    "{} span {} of run {} overlaps {} span {} by {} µs",
                    span.name,
                    span.seq,
                    span.run,
                    previous.name,
                    previous.seq,
                    after.min(end) - span.t_us
                ));
            }
            if previous.is_none_or(|previous| end > previous.t_us + previous.dur_us) {
                previous = Some(span);
            }
            // Only the part inside the run and after the span before it.
            let from = span.t_us.max(after).max(root.t_us);
            let to = end.min(root_end);
            let counted = to.saturating_sub(from);
            run_covered += counted;
            if kind == Some(Kind::Compaction) {
                let backend = serving(served, from, to).min(counted);
                *sums[Category::Backend as usize]
                    .entry(span.name.to_string())
                    .or_default() += backend;
                *sums[Category::Harness as usize]
                    .entry(span.name.to_string())
                    .or_default() += counted - backend;
                continue;
            }
            if kind == Some(Kind::Generate) {
                let [send, preview] = harness_sums.get(&span.seq).copied().unwrap_or_default();
                let send = send.min(counted);
                let preview = preview.min(counted - send);
                for (name, us) in [
                    (Kind::RequestSend.name(), send),
                    (Kind::Preview.name(), preview),
                ] {
                    *sums[Category::Harness as usize]
                        .entry(name.to_owned())
                        .or_default() += us;
                }
                *sums[Category::Backend as usize]
                    .entry(span.name.to_string())
                    .or_default() += counted - send - preview;
                continue;
            }
            *sums[category(kind) as usize]
                .entry(span.name.to_string())
                .or_default() += counted;
        }
        for span in &run {
            seen.push(span.name.as_ref());
            match Kind::named(&span.name) {
                Some(Kind::StreamCpu) => stream_cpu += span.dur_us,
                Some(Kind::Generate) => {
                    // The request is written when its `request_send` ends.
                    let [send, _] = harness_sums.get(&span.seq).copied().unwrap_or_default();
                    let send = send.min(span.dur_us);
                    let written = span.t_us + send;
                    let request = served
                        .iter()
                        .enumerate()
                        .filter(|(index, served)| {
                            !used[*index]
                                && served.received_us + MATCH_SLACK_US >= span.t_us
                                && served.received_us <= span.t_us + span.dur_us + MATCH_SLACK_US
                        })
                        .min_by_key(|(_, served)| served.received_us.abs_diff(written));
                    match request {
                        Some((index, request)) => {
                            used[index] = true;
                            let backend = request.us() as f64;
                            let allowance = AGREEMENT_FLOOR_US.max(AGREEMENT_SHARE * backend);
                            let generated = (span.dur_us - send) as f64;
                            result
                                .agreement
                                .push(tidy((generated - backend).abs() / allowance));
                        }
                        None => result.problems.push(format!(
                            "generate span {} of run {} has no request the backend served",
                            span.seq, span.run
                        )),
                    }
                }
                _ => {}
            }
        }
        if root.dur_us > 0 {
            result.residual_pct.push(tidy(
                root.dur_us.saturating_sub(run_covered) as f64 * 100.0 / root.dur_us as f64,
            ));
        }
        wall += root.dur_us;
        covered += run_covered;
    }
    if !roots.is_empty() {
        for &kind in required {
            if !seen.contains(&kind.name()) {
                result
                    .problems
                    .push(format!("the turn recorded no {} span", kind.name()));
            }
        }
    }
    let [harness, backend, queue, retry, tool] = sums;
    result.timing = Timing {
        scenario: scenario.into(),
        wall_ms: (wall > 0).then(|| tidy(wall as f64 / 1e3)),
        harness_ms: milliseconds(harness),
        backend_ms: milliseconds(backend),
        stream_cpu_ms: (stream_cpu > 0).then(|| tidy(stream_cpu as f64 / 1e3)),
        queue_ms: milliseconds(queue),
        retry_ms: milliseconds(retry),
        tool_ms: milliseconds(tool),
        residual_pct: (wall > 0)
            .then(|| tidy(wall.saturating_sub(covered) as f64 * 100.0 / wall as f64)),
    };
    result
}

/// The breakdown of the turn in a fixture's traces: the daemon's spans
/// against what the backend `served`.
pub(super) fn turn(scenario: &str, files: &[TraceFile], served: &[Served]) -> Breakdown {
    let daemons: Vec<&TraceFile> = files.iter().filter(|file| file.role == "daemon").collect();
    match daemons.as_slice() {
        [daemon] if daemon.complete() => {
            let spans: Vec<&Span> = daemon.spans().collect();
            breakdown(scenario, &spans, served)
        }
        _ => Breakdown {
            problems: vec!["no complete daemon trace holds the turn's spans".into()],
            ..Breakdown::default()
        },
    }
}

/// The turns' rows and figures for the report. `expected` turns should
/// have run; each one missing counts as a problem.
pub(super) fn results(turns: &[Breakdown], expected: usize) -> (Vec<Timing>, Vec<Measurement>) {
    let timings = turns.iter().map(|turn| turn.timing.clone()).collect();
    let mut results = Vec::new();
    let residuals: Vec<f64> = turns
        .iter()
        .flat_map(|turn| turn.residual_pct.iter().copied())
        .collect();
    if !residuals.is_empty() {
        results.push(Measurement::from_samples(
            "timing.residual_pct",
            "%",
            &residuals,
            Some(RESIDUAL_BUDGET_PCT),
        ));
    }
    let agreement: Vec<f64> = turns
        .iter()
        .flat_map(|turn| turn.agreement.iter().copied())
        .collect();
    if !agreement.is_empty() {
        results.push(Measurement::from_samples(
            "timing.generate_agreement",
            "ratio",
            &agreement,
            Some(AGREEMENT_BUDGET),
        ));
    }
    let problems = turns.iter().map(|turn| turn.problems.len()).sum::<usize>()
        + expected.saturating_sub(turns.len());
    results.push(super::check_measurement("check.trace.timing", problems));
    (timings, results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        report::{Mode, Status},
        stats::MetricClass,
    };

    fn span(name: &'static str, seq: u64, parent: Option<u64>, t_us: u64, dur_us: u64) -> Span {
        Span {
            t_us,
            name: name.into(),
            run: 1,
            seq,
            parent,
            dur_us,
            ..Span::default()
        }
    }

    /// A tool round: two requests of 400 and 300 ms, a 50 ms compaction
    /// whose summary request the backend served for 30 ms, and 20 ms that
    /// no span covers.
    fn round() -> Vec<Span> {
        vec![
            span("run", 1, None, 1_000_000, 1_000_000),
            span("load_context", 2, Some(1), 1_000_000, 10_000),
            span("admission", 3, Some(1), 1_010_000, 5_000),
            span("context_costs", 4, Some(1), 1_015_000, 1_000),
            span("prepare_request", 5, Some(1), 1_016_000, 4_000),
            span("count_tokens", 6, Some(1), 1_020_000, 10_000),
            span("generate", 7, Some(1), 1_030_000, 400_000),
            span("stream_cpu", 8, Some(7), 1_030_000, 12_000),
            span("commit", 9, Some(1), 1_430_000, 5_000),
            span("tool_dispatch", 10, Some(1), 1_435_000, 5_000),
            span("commit", 11, Some(10), 1_436_000, 2_000),
            span("tool_execute", 12, Some(1), 1_440_000, 100_000),
            span("tool_settle", 13, Some(1), 1_540_000, 5_000),
            span("compaction", 14, Some(1), 1_545_000, 50_000),
            span("commit", 15, Some(14), 1_590_000, 3_000),
            span("generate", 16, Some(1), 1_595_000, 300_000),
            span("stream_cpu", 17, Some(16), 1_595_000, 8_000),
            span("commit", 18, Some(1), 1_895_000, 85_000),
            // Each request's own time writing it and updating its preview.
            span("request_send", 19, Some(7), 1_030_000, 100),
            span("preview", 20, Some(7), 1_030_000, 3_000),
            span("request_send", 21, Some(16), 1_595_000, 200),
            span("preview", 22, Some(16), 1_595_000, 2_000),
        ]
    }

    fn served() -> Vec<Served> {
        vec![
            // 401 ms against the first request's 399.9 written: 1.1 ms of
            // 8.02.
            Served {
                received_us: 1_030_200,
                last_us: 1_431_200,
            },
            Served {
                received_us: 1_550_000,
                last_us: 1_580_000,
            },
            // 280 ms against 299.8: 19.8 ms, over the 5.6 ms allowance.
            Served {
                received_us: 1_595_300,
                last_us: 1_875_300,
            },
        ]
    }

    #[test]
    fn categories_divide_the_run_and_leave_the_residual() {
        let spans = round();
        let spans: Vec<&Span> = spans.iter().collect();
        let breakdown = breakdown("turn.tail", &spans, &served());
        assert_eq!(breakdown.problems, Vec::<String>::new());
        let timing = &breakdown.timing;
        assert_eq!(timing.scenario, "turn.tail");
        assert_eq!(timing.wall_ms, Some(1_000.0));
        let ms = |pairs: &[(&str, f64)]| -> BTreeMap<String, Option<f64>> {
            pairs
                .iter()
                .map(|(name, ms)| ((*name).to_owned(), Some(*ms)))
                .collect()
        };
        assert_eq!(
            timing.harness_ms,
            ms(&[
                ("commit", 90.0),
                ("compaction", 20.0),
                ("context_costs", 1.0),
                ("load_context", 10.0),
                ("prepare_request", 4.0),
                ("preview", 5.0),
                ("request_send", 0.3),
                ("tool_dispatch", 5.0),
                ("tool_settle", 5.0),
            ])
        );
        assert_eq!(
            timing.backend_ms,
            ms(&[
                ("compaction", 30.0),
                ("count_tokens", 10.0),
                ("generate", 694.7)
            ])
        );
        assert_eq!(timing.stream_cpu_ms, Some(20.0));
        assert_eq!(timing.queue_ms, ms(&[("admission", 5.0)]));
        assert!(timing.retry_ms.is_empty());
        assert_eq!(timing.tool_ms, ms(&[("tool_execute", 100.0)]));
        assert_eq!(timing.residual_pct, Some(2.0));
        assert_eq!(breakdown.residual_pct, [2.0]);
        assert_eq!(breakdown.agreement, [0.137157, 3.535714]);

        let (timings, results) = results(std::slice::from_ref(&breakdown), 1);
        assert_eq!(timings, std::slice::from_ref(&breakdown.timing));
        let ids: Vec<&str> = results.iter().map(|result| result.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "timing.residual_pct",
                "timing.generate_agreement",
                "check.trace.timing"
            ]
        );
        let status = |index: usize, mode, qualified| results[index].judge(mode, qualified);
        // Gated in a qualified full run only.
        assert_eq!(status(0, Mode::Full, true), Status::Pass);
        assert_eq!(status(1, Mode::Full, true), Status::Fail);
        assert_eq!(status(1, Mode::Smoke, false), Status::Info);
        assert_eq!(status(1, Mode::Full, false), Status::Unqualified);
        assert_eq!(results[2].max, Some(0.0));
        assert_eq!(status(2, Mode::Smoke, false), Status::Pass);
        assert_eq!(results[0].class(), MetricClass::Validation);
    }

    #[test]
    fn a_turn_without_its_spans_or_requests_counts_what_is_missing() {
        let spans = round();
        let without: Vec<&Span> = spans
            .iter()
            .filter(|span| !matches!(span.name.as_ref(), "tool_execute" | "count_tokens"))
            .collect();
        let breakdown = breakdown("turn.tail", &without, &served()[..1]);
        assert_eq!(
            breakdown.problems,
            [
                "generate span 16 of run 1 has no request the backend served",
                "the turn recorded no count_tokens span",
                "the turn recorded no tool_execute span",
            ]
        );
        assert_eq!(breakdown.agreement, [0.137157]);
        let (_, results) = results(&[breakdown], 1);
        let check = results.last().unwrap();
        assert_eq!(
            (check.id.as_str(), check.max),
            ("check.trace.timing", Some(3.0))
        );

        let none = super::breakdown("turn.tail", &[], &[]);
        assert_eq!(none.problems, ["the daemon recorded no run span"]);
        assert_eq!(none.timing.residual_pct, None);
        // A turn that did not run at all counts once.
        let (timings, results) = super::results(&[], 1);
        assert!(timings.is_empty());
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].max, Some(1.0));
    }

    #[test]
    fn spans_outside_their_run_or_over_another_count_once_and_are_reported() {
        // A run dropped during its tool: the worker records the tool's
        // spans after the run's end.
        let spans = [
            span("run", 1, None, 1_000_000, 100_000),
            span("load_context", 2, Some(1), 1_000_000, 10_000),
            span("tool_dispatch", 3, Some(1), 1_010_000, 10_000),
            span("commit", 4, Some(1), 1_015_000, 10_000),
            span("tool_execute", 5, Some(1), 1_030_000, 110_000),
            span("tool_settle", 6, Some(1), 1_140_000, 5_000),
            // Within the clocks' slack of its neighbour and its run.
            span("commit", 7, Some(1), 1_000_000 - CLOCK_SLACK_US, 0),
        ];
        let spans: Vec<&Span> = spans.iter().collect();
        let breakdown = breakdown("turn.tail", &spans, &[]);
        let placed: Vec<&str> = breakdown
            .problems
            .iter()
            .map(String::as_str)
            .filter(|problem| !problem.starts_with("the turn recorded no"))
            .collect();
        assert_eq!(
            placed,
            [
                "commit span 4 of run 1 overlaps tool_dispatch span 3 by 5000 µs",
                "tool_execute span 5 of run 1 lies 40000 µs outside its run",
                "tool_settle span 6 of run 1 lies 45000 µs outside its run",
            ]
        );
        // 10 + 10 + 5 + 70 of the run's 100 ms are covered.
        assert_eq!(breakdown.residual_pct, [5.0]);
        let timing = &breakdown.timing;
        assert_eq!(timing.harness_ms.get("commit"), Some(&Some(5.0)));
        assert_eq!(timing.harness_ms.get("tool_settle"), Some(&Some(0.0)));
        assert_eq!(timing.tool_ms.get("tool_execute"), Some(&Some(70.0)));
    }

    #[test]
    fn served_requests_are_placed_on_the_trace_clock() {
        let start = Instant::now();
        let clock = Clock {
            instant: start + std::time::Duration::from_millis(5),
            t_us: 10_000,
        };
        assert_eq!(clock.at(start), 5_000);
        assert_eq!(
            clock.at(start + std::time::Duration::from_millis(7)),
            12_000
        );
    }
}
