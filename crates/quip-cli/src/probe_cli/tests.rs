use super::*;
use clap::Parser;
use quip_runtime::{
    ExecutionSettings,
    capacity::{CapacityProfile, CapacityReceipt},
    settings::{ManagedLlamaSettings, ManagedOmlxSettings},
};
use quip_types::{CapacityProbeEta, CapacityProgress, EngineBackend};
use std::{
    collections::VecDeque,
    num::NonZeroU32,
    sync::{Arc, Mutex},
};

#[derive(Parser)]
struct Cli {
    #[command(flatten)]
    probe: ProbeArgs,
}

fn parse(args: &[&str]) -> std::result::Result<ProbeArgs, clap::Error> {
    Cli::try_parse_from(std::iter::once("probe").chain(args.iter().copied())).map(|cli| cli.probe)
}

#[test]
fn help_distinguishes_ordinary_mac_measurements_from_extended_checks() {
    let Err(error) = crate::Arguments::try_parse_from(["quip", "probe", "--help"]) else {
        panic!("help should exit before running the probe");
    };
    assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
    let help = error
        .to_string()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for text in [
        "Probing is optional.",
        "about 8 minutes with a 15-minute limit including retries",
        "Resuming a slow context search can take up to 45 minutes.",
        "SSD comparisons and full-context trials allow 45 minutes each",
        "Allow extra time for running work to finish and for model shutdown and restart.",
    ] {
        assert!(help.contains(text), "{help}");
    }
}

#[test]
fn flags_parse_and_conflicting_ones_are_refused() {
    let args = parse(&["--dry-run", "--when-idle", "--wait", "90s", "--json"]).unwrap();
    assert!(args.dry_run && args.when_idle && args.json);
    assert_eq!(args.wait, Some(90));
    assert_eq!(parse(&["--wait", "10m"]).unwrap().wait, Some(600));
    assert_eq!(parse(&["--wait", "1h"]).unwrap().wait, Some(3600));
    assert_eq!(parse(&["--wait", "45"]).unwrap().wait, Some(45));
    assert_eq!(
        parse(&["--apply", "run-1", "--at-request-boundary"])
            .unwrap()
            .apply
            .as_deref(),
        Some("run-1")
    );
    for ok in [
        &["--context-only", "--include-offload", "--resume"][..],
        &["--instances-only", "--yes"],
        &["--status", "--json"],
        &["--cancel", "--json"],
        &["--unpin", "--yes", "--json"],
        &["--unpin", "--yes", "--wait", "90s"],
        &["--plan", "--json"],
        &["--allow-partial-offload", "--dry-run", "--context-only"],
    ] {
        assert!(parse(ok).is_ok(), "{ok:?}");
    }
    for refused in [
        &["--context-only", "--instances-only"][..],
        &["--plan", "--dry-run"],
        &["--plan", "--context-only"],
        &["--apply", "r", "--dry-run"],
        &["--apply", "r", "--context-only"],
        &["--when-idle", "--at-turn-boundary"],
        &["--when-idle", "--at-request-boundary"],
        &["--at-turn-boundary", "--at-request-boundary"],
        &["--cancel", "--dry-run"],
        &["--cancel", "--status"],
        &["--status", "--apply", "r"],
        &["--unpin", "--dry-run"],
        &["--unpin", "--when-idle"],
        &["--instances-only", "--resume"],
        &["--wait", "2h"],
        &["--wait", "0"],
        &["--wait", "5d"],
        &["--wait", "ten"],
        &["--allow-partial-offload", "--plan"],
        &["--allow-partial-offload", "--include-offload"],
        &["--allow-partial-offload", "--apply", "r"],
        &["--allow-partial-offload", "--instances-only"],
        &["--allow-partial-offload", "--cancel"],
        &["--allow-partial-offload", "--unpin"],
    ] {
        assert!(parse(refused).is_err(), "{refused:?} was accepted");
    }
}

#[test]
fn overlap_is_an_explicit_diagnostic_with_the_usual_scheduling_options() {
    let args = parse(&["--overlap"]).unwrap();
    assert_eq!(specific_request(&args), Some("`--overlap`"));
    assert!(inhibited_line(&args).contains("leaves production stopped"));
    assert_eq!(
        start_command(&args),
        CapacityCommand::Overlap {
            start: CapacityStart::TurnBoundary,
            wait_seconds: None,
        }
    );
    assert_eq!(
        start_command(&parse(&["--overlap", "--at-request-boundary", "--wait", "2m"]).unwrap()),
        CapacityCommand::Overlap {
            start: CapacityStart::RequestBoundary,
            wait_seconds: Some(120),
        }
    );
    for flag in [
        "--full-context",
        "--dry-run",
        "--include-offload",
        "--allow-partial-offload",
        "--plan",
        "--context-only",
        "--instances-only",
        "--apply=r1",
        "--resume",
        "--unpin",
        "--yes",
        "--status",
        "--cancel",
    ] {
        assert_eq!(
            parse(&["--overlap", flag]).unwrap_err().kind(),
            clap::error::ErrorKind::ArgumentConflict,
            "{flag}"
        );
    }
}

#[test]
fn the_request_follows_the_flags() {
    let CapacityCommand::Start(request) = start_command(&parse(&[]).unwrap()) else {
        panic!("a start");
    };
    assert_eq!(request, CapacityProbeRequest::default());
    let CapacityCommand::Start(request) = start_command(
        &parse(&[
            "--context-only",
            "--dry-run",
            "--include-offload",
            "--when-idle",
            "--wait",
            "2m",
        ])
        .unwrap(),
    ) else {
        panic!("a start");
    };
    assert_eq!(
        request,
        CapacityProbeRequest {
            scope: CapacityScope::ContextOnly,
            start: CapacityStart::Idle,
            dry_run: true,
            wait_seconds: Some(120),
            include_offload: true,
            trigger: CapacityTrigger::Explicit,
            allow_partial_offload: false,
            full_context: false,
        }
    );
    let CapacityCommand::Start(request) =
        start_command(&parse(&["--allow-partial-offload"]).unwrap())
    else {
        panic!("a start");
    };
    assert!(request.allow_partial_offload);
    assert!(!request.full_context);
    let args = parse(&["--full-context"]).unwrap();
    assert_eq!(
        start_command(&args),
        CapacityCommand::FullContext {
            start: CapacityStart::TurnBoundary,
            wait_seconds: None,
        }
    );
    assert_eq!(
        start_command(&parse(&["--full-context", "--when-idle", "--wait", "2m"]).unwrap()),
        CapacityCommand::FullContext {
            start: CapacityStart::Idle,
            wait_seconds: Some(120),
        }
    );
    assert_eq!(specific_request(&args), Some("`--full-context`"));
    for option in [
        "--context-only",
        "--allow-partial-offload",
        "--include-offload",
        "--status",
        "--plan",
        "--unpin",
        "--resume",
        "--instances-only",
    ] {
        assert!(parse(&["--full-context", option]).is_err());
    }
    assert_eq!(
        start_command(&parse(&["--apply", "r7", "--at-request-boundary"]).unwrap()),
        CapacityCommand::Apply(CapacityApplyRequest {
            run_id: "r7".into(),
            start: CapacityStart::RequestBoundary,
            wait_seconds: None,
        })
    );
}

/// With the engine stopped by `quip engine stop`, a probe says it runs its
/// own engines, and installing a candidate says it runs none.
#[test]
fn an_inhibited_engine_is_explained_for_what_the_run_does() {
    assert!(inhibited_line(&parse(&[]).unwrap()).contains("The probe runs its own engines"));
    let apply = inhibited_line(&parse(&["--apply", "r7"]).unwrap());
    assert!(apply.contains("Installing the candidate starts no engine"));
    assert!(!apply.contains("runs its own engines"));
}

#[test]
fn exit_codes_follow_how_the_run_ended() {
    assert_eq!(exit_code(CapacityPhase::Applied), 0);
    assert_eq!(exit_code(CapacityPhase::Proposed), 0);
    assert_eq!(exit_code(CapacityPhase::Deferred), 3);
    assert_eq!(exit_code(CapacityPhase::Cancelled), 4);
    assert_eq!(exit_code(CapacityPhase::Failed), 1);
    assert_eq!(exit_code(CapacityPhase::Interrupted), 1);
    assert_eq!(exit_code(CapacityPhase::Unknown), 1);
}

/// Replies in order and records what was asked.
struct Daemon {
    replies: VecDeque<std::result::Result<CapacityStatus, Refused>>,
    sent: Arc<Mutex<Vec<CapacityCommand>>>,
}

impl CapacityClient for Daemon {
    async fn request(&mut self, command: CapacityCommand) -> Result<CapacityStatus> {
        self.sent.lock().unwrap().push(command);
        self.replies
            .pop_front()
            .expect("a scripted reply")
            .map_err(Into::into)
    }
}

/// Ctrl-C pressed this many times as soon as the follower listens.
struct Presses(u32);

impl Interrupts for Presses {
    async fn next(&mut self) {
        if self.0 == 0 {
            std::future::pending::<()>().await;
        }
        self.0 -= 1;
    }
}

/// Time that passes only as the follower sleeps.
#[derive(Clone, Default)]
struct FakeClock(Arc<Mutex<Duration>>);

impl Clock for FakeClock {
    fn now(&self) -> Duration {
        *self.0.lock().unwrap()
    }

    async fn sleep(&mut self, duration: Duration) {
        *self.0.lock().unwrap() += duration;
    }
}

#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Buffer {
    fn lines(&self) -> Vec<String> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .map(Into::into)
            .collect()
    }
}

fn summary(tokens: u64, reason: &str) -> CapacitySummary {
    CapacitySummary {
        context_tokens: tokens,
        instances: 1,
        automatic: true,
        measured_at: None,
        reason: reason.into(),
        memory: Vec::new(),
        gpus: Vec::new(),
    }
}

fn run(phase: CapacityPhase, step: Option<(u32, &str, Option<u64>)>) -> CapacityRun {
    CapacityRun {
        run_id: "r1".into(),
        phase,
        started_at: 1,
        updated_at: 1,
        detail: None,
        deferred: None,
        progress: step.map(|(step, detail, eta)| CapacityProgress {
            step,
            steps: 5,
            detail: detail.into(),
            eta_seconds: eta,
            probe_eta: None,
            prefill: None,
            notice: None,
        }),
        before: None,
        after: None,
        proposal: None,
        applies_at_next_start: false,
        automatic: false,
    }
}

fn status(run: Option<CapacityRun>) -> CapacityStatus {
    CapacityStatus {
        backend: EngineBackend::Omlx,
        probe_model: None,
        current: Some(summary(
            262_144,
            "conservative automatic limit; not measured on this host",
        )),
        run,
        work: None,
        other_health: Default::default(),
        health: None,
        auto_probe: Default::default(),
    }
}

fn ended(phase: CapacityPhase, detail: &str) -> CapacityStatus {
    let mut run = run(phase, None);
    run.detail = Some(detail.into());
    match phase {
        CapacityPhase::Applied => {
            run.before = Some(summary(
                262_144,
                "conservative automatic limit; not measured on this host",
            ));
            run.after = Some(summary(589_824, "measured on 2026-12-09"));
        }
        CapacityPhase::Deferred => run.deferred = Some("gpu_busy".into()),
        _ => {}
    }
    status(Some(run))
}

struct Followed<T = Option<CapacityStatus>> {
    result: T,
    lines: Vec<String>,
    sent: Vec<CapacityCommand>,
}

/// Follow a probe for `args` against `replies`, the first answering the
/// opening status request, with output in `mode`.
async fn follow(
    args: &[&str],
    replies: Vec<CapacityStatus>,
    mode: Mode,
    interrupts: Presses,
) -> Followed {
    let followed = attempt(
        args,
        replies.into_iter().map(Ok).collect(),
        mode,
        interrupts,
    )
    .await;
    Followed {
        result: followed.result.unwrap(),
        lines: followed.lines,
        sent: followed.sent,
    }
}

/// [`follow`] with replies that may be refusals, keeping an error.
async fn attempt(
    args: &[&str],
    replies: Vec<std::result::Result<CapacityStatus, Refused>>,
    mode: Mode,
    interrupts: Presses,
) -> Followed<Result<Option<CapacityStatus>>> {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let mut daemon = Daemon {
        replies: replies.into(),
        sent: sent.clone(),
    };
    let buffer = Buffer::default();
    let mut output = Output::to(mode, Box::new(buffer.clone()));
    let result = follow_command(
        &mut daemon,
        &parse(args).unwrap(),
        &mut output,
        FakeClock::default(),
        interrupts,
    )
    .await;
    assert!(daemon.replies.is_empty(), "unused replies");
    let sent = sent.lock().unwrap().clone();
    Followed {
        result,
        lines: buffer.lines(),
        sent,
    }
}

/// The exit status a follower's error carries.
fn exit_status(result: &Result<Option<CapacityStatus>>) -> Option<i32> {
    result
        .as_ref()
        .err()
        .and_then(|error| error.downcast_ref::<ProbeExit>())
        .map(|exit| exit.0)
}

/// `--json` writes one event per change of the run and the final status as
/// the last line; repeated polls of an unchanged run write nothing.
#[tokio::test]
async fn json_prints_one_event_per_change_and_the_final_status_last() {
    let mut measuring = run(
        CapacityPhase::Measuring,
        Some((3, "Validating 589,824 tokens", Some(120))),
    );
    measuring.progress.as_mut().unwrap().probe_eta = Some(CapacityProbeEta {
        seconds: 540,
        with_retries_seconds: 1560,
    });
    let replies = vec![
        status(None),
        status(Some(run(CapacityPhase::Pending, None))),
        status(Some(run(CapacityPhase::Pending, None))),
        status(Some(measuring.clone())),
        status(Some(measuring)),
        ended(
            CapacityPhase::Applied,
            "applied 589,824 tokens with 1 instance",
        ),
    ];
    let followed = follow(&["--json"], replies, Mode::Json, Presses(0)).await;
    assert_eq!(
        followed.sent,
        [
            CapacityCommand::Status,
            CapacityCommand::Start(CapacityProbeRequest::default()),
            CapacityCommand::Status,
            CapacityCommand::Status,
            CapacityCommand::Status,
            CapacityCommand::Status,
        ]
    );
    let values: Vec<serde_json::Value> = followed
        .lines
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let phases: Vec<&str> = values[..values.len() - 1]
        .iter()
        .map(|value| {
            assert_eq!(value["event"], "run");
            value["run"]["phase"].as_str().unwrap()
        })
        .collect();
    assert_eq!(phases, ["pending", "measuring", "applied"]);
    assert_eq!(
        values[1]["run"]["progress"]["probe_eta"],
        serde_json::json!({"seconds": 540, "with_retries_seconds": 1560})
    );
    let last = values.last().unwrap();
    assert_eq!(last["backend"], "omlx");
    assert_eq!(last["run"]["phase"], "applied");
    assert_eq!(last["run"]["after"]["context_tokens"], 589_824);
    let result = followed.result.unwrap();
    assert_eq!(exit_code(result.run.unwrap().phase), 0);
}

/// Without a terminal a step is written when it starts and repeated every
/// 30 seconds even after its estimate expires, however often the daemon is asked.
#[tokio::test]
async fn lines_without_a_terminal_follow_the_step_and_a_30_second_cadence() {
    let validating = |eta| {
        status(Some(run(
            CapacityPhase::Measuring,
            Some((5, "Validating 589,824 tokens", eta)),
        )))
    };
    let mut replies = vec![
        status(None),
        status(Some(run(CapacityPhase::Pending, None))),
        status(Some(run(
            CapacityPhase::Measuring,
            Some((1, "Loading the model", None)),
        ))),
    ];
    // 100 seconds of half-second polls. The last 30 have no estimate.
    replies.extend((0..200).map(|poll| validating((poll < 140).then_some(170 - poll / 2))));
    replies.push(ended(
        CapacityPhase::Applied,
        "applied 589,824 tokens with 1 instance",
    ));
    let followed = follow(&[], replies, Mode::Lines, Presses(0)).await;
    assert_eq!(
        followed.lines,
        [
            "probe: Probing model capacity (run r1). The model stops while it is measured; \
             Ctrl-C keeps the current 262,144-token limit.",
            "probe: waiting for running work to finish",
            "probe: loading the model",
            "probe: validating 589,824 tokens, step ETA 2:50",
            "probe: validating 589,824 tokens, step ETA 2:20",
            "probe: validating 589,824 tokens, step ETA 1:50",
            "probe: validating 589,824 tokens",
            "probe: Context ceiling: 589,824 tokens (measured on 2026-12-09); was 262,144 \
             (conservative automatic limit; not measured on this host).",
            "probe: Instances: 1.",
        ]
    );
}

#[tokio::test]
async fn prompt_counts_change_on_every_poll_but_lines_stay_on_the_existing_cadence() {
    let mut replies = vec![
        status(None),
        status(Some(run(CapacityPhase::Pending, None))),
    ];
    for poll in 0..=60 {
        let mut current = run(
            CapacityPhase::Measuring,
            Some((5, "Validating 240,000 tokens", Some(90))),
        );
        current.updated_at += poll * 500;
        let progress = current.progress.as_mut().unwrap();
        progress.probe_eta = Some(CapacityProbeEta {
            seconds: 525 - poll / 2,
            with_retries_seconds: 1545 - poll / 2,
        });
        progress.prefill = Some(quip_types::CapacityPrefill {
            processed: poll * 1_000,
            total: 240_000,
            last_update_seconds: 0,
        });
        replies.push(status(Some(current)));
    }
    replies.push(ended(CapacityPhase::Applied, "done"));
    let followed = follow(&[], replies, Mode::Lines, Presses(0)).await;
    let lines: Vec<_> = followed
        .lines
        .iter()
        .filter(|line| line.contains("validating"))
        .collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].contains("prompt 0% (0/240,000 tokens)"));
    assert!(lines[0].ends_with("Probe ~9m · ~26m with retries"));
    assert!(lines[1].ends_with(
        "prompt 25% (60,000/240,000 tokens), prompt ETA 1:30, 0:30 elapsed · \
             Probe ~8m · ~25m with retries"
    ));
}

#[test]
fn probe_estimates_work_without_a_step_timer_and_ignore_invalid_times() {
    let mut current = run(CapacityPhase::Measuring, Some((1, "Loading", None)));
    current.updated_at += 740_000;
    for (seconds, with_retries_seconds, expected) in [
        (120, 120, "loading, 12:20 elapsed · Probe ~2m"),
        (120, 121, "loading, 12:20 elapsed · Probe ~2m"),
        (
            30,
            120,
            "loading, 12:20 elapsed · Probe ~30s · ~2m with retries",
        ),
        (0, 120, "loading, 12:20 elapsed"),
        (120, 30, "loading, 12:20 elapsed"),
    ] {
        current.progress.as_mut().unwrap().probe_eta = Some(CapacityProbeEta {
            seconds,
            with_retries_seconds,
        });
        assert_eq!(step_text(&current, 0), expected);
    }
    current.progress = Some(
        serde_json::from_str(r#"{"step":1,"steps":3,"detail":"Loading","eta_seconds":30}"#)
            .unwrap(),
    );
    assert_eq!(
        step_text(&current, 0),
        "loading, step ETA 0:30, 12:20 elapsed"
    );
}

#[test]
fn prompt_estimates_end_when_the_counts_go_quiet_or_the_prompt_finishes() {
    let mut current = run(CapacityPhase::Measuring, Some((5, "Validating", Some(100))));
    current.progress.as_mut().unwrap().probe_eta = Some(CapacityProbeEta {
        seconds: 540,
        with_retries_seconds: 1560,
    });
    let mut input = quip_types::CapacityPrefill {
        processed: 1_024,
        total: 4_096,
        last_update_seconds: 18,
    };
    current.progress.as_mut().unwrap().prefill = Some(input);
    assert_eq!(
        step_text(&current, 0),
        "validating, prompt 25% (1,024/4,096 tokens), no new tokens for 0:18"
    );
    input.processed = input.total;
    input.last_update_seconds = 0;
    current.progress.as_mut().unwrap().prefill = Some(input);
    assert_eq!(
        step_text(&current, 0),
        "validating, read 4,096 prompt tokens, checking reply"
    );
    current.progress.as_mut().unwrap().prefill = None;
    current.phase = CapacityPhase::Restoring;
    assert_eq!(step_text(&current, 0), "restoring production");
}

#[tokio::test]
async fn a_delayed_status_expires_both_spinner_estimates_without_sending_another_poll() {
    let mut current = run(CapacityPhase::Measuring, Some((5, "Validating", Some(10))));
    let progress = current.progress.as_mut().unwrap();
    progress.probe_eta = Some(CapacityProbeEta {
        seconds: 15,
        with_retries_seconds: 45,
    });
    progress.prefill = Some(quip_types::CapacityPrefill {
        processed: 10,
        total: 100,
        last_update_seconds: 8,
    });
    let mut output = Output::to(Mode::Terminal, Box::new(Buffer::default()));
    let mut clock = FakeClock::default();
    let live = status(Some(current));
    output.event(&live, clock.now()).unwrap();
    let spinner = output.spinner.clone().unwrap();
    let response = async {
        // The fake clock advances once for each pending poll of this future.
        for age in 0..15 {
            let text = spinner.message();
            if age == 5 {
                assert!(
                    text.contains("prompt ETA 0:05, 0:05 elapsed · Probe ~10s · ~40s with retries"),
                    "{text}"
                );
            }
            if age == 7 {
                assert!(
                    text.ends_with("no new tokens for 0:15, 0:07 elapsed"),
                    "{text}"
                );
            }
            tokio::task::yield_now().await;
        }
        Ok(live.clone())
    };
    let fresh = output.wait_for_update(response, &mut clock).await.unwrap();
    assert_eq!(
        spinner.message(),
        "waiting for a daemon update, 0:15 elapsed"
    );
    output.event(&fresh, clock.now()).unwrap();
    assert!(
        spinner
            .message()
            .ends_with("Probe ~15s · ~45s with retries")
    );
}

/// At a terminal each step the run moves on from stays as a line, without
/// an outcome the progress does not carry: a size the backend rejected is
/// followed by a smaller one, and a load that failed by the failure.
#[tokio::test]
async fn a_terminal_lists_the_steps_without_claiming_they_passed() {
    let step = |step, detail| {
        status(Some(run(
            CapacityPhase::Measuring,
            Some((step, detail, Some(100))),
        )))
    };
    let replies = vec![
        status(None),
        status(Some(run(CapacityPhase::Pending, None))),
        step(1, "Loading the model"),
        step(5, "Validating 622,592 tokens"),
        step(5, "Validating 622,592 tokens"),
        step(5, "Validating 589,824 tokens"),
        ended(
            CapacityPhase::Applied,
            "applied 589,824 tokens with 1 instance",
        ),
    ];
    let followed = follow(&[], replies, Mode::Terminal, Presses(0)).await;
    assert_eq!(
        followed.lines,
        [
            "Probing model capacity (run r1). The model stops while it is measured; Ctrl-C \
             keeps the current 262,144-token limit.",
            "  Loading the model",
            "  Validating 622,592 tokens",
            "Context ceiling: 589,824 tokens (measured on 2026-12-09); was 262,144 \
             (conservative automatic limit; not measured on this host).",
            "Instances: 1.",
        ]
    );
    assert!(
        !followed
            .lines
            .iter()
            .any(|line| line.trim_start().starts_with("ok"))
    );

    let replies = vec![
        status(None),
        status(Some(run(CapacityPhase::Pending, None))),
        step(1, "Loading the model"),
        status(Some(run(CapacityPhase::Restoring, None))),
        ended(CapacityPhase::Failed, "the model did not load"),
    ];
    let followed = follow(&[], replies, Mode::Terminal, Presses(0)).await;
    assert_eq!(
        followed.lines[1..],
        [
            "  Loading the model",
            "The probe failed: the model did not load.",
        ]
    );
}

/// Ctrl-C cancels the run once and follows it to its end, which exits 4; a
/// deferred run exits 3 and says why.
#[tokio::test]
async fn an_interrupt_cancels_and_a_deferred_run_says_why() {
    let replies = vec![
        status(None),
        status(Some(run(CapacityPhase::Pending, None))),
        status(Some(run(CapacityPhase::Restoring, None))),
        status(Some(run(CapacityPhase::Restoring, None))),
        ended(CapacityPhase::Cancelled, "cancelled"),
    ];
    let followed = follow(&[], replies, Mode::Lines, Presses(1)).await;
    assert_eq!(
        followed.sent[2..],
        [
            CapacityCommand::CancelObserved {
                run_id: "r1".into()
            },
            CapacityCommand::Status,
            CapacityCommand::Status
        ]
    );
    assert_eq!(
        followed.lines.last().unwrap(),
        "probe: The probe was cancelled: cancelled."
    );
    assert_eq!(exit_code(followed.result.unwrap().run.unwrap().phase), 4);

    let replies = vec![
        status(None),
        status(Some(run(CapacityPhase::Pending, None))),
        ended(
            CapacityPhase::Deferred,
            "GPU …6789 was in use by another process",
        ),
    ];
    let followed = follow(&[], replies, Mode::Lines, Presses(0)).await;
    assert_eq!(
        followed.lines.last().unwrap(),
        "probe: The probe was deferred (gpu busy): GPU …6789 was in use by another process. \
         Nothing changed. Retry the same check later."
    );
    assert_eq!(exit_code(followed.result.unwrap().run.unwrap().phase), 3);
}

/// A running probe is followed rather than started twice; `--cancel` with
/// nothing running says so; a dry run names the `--apply` command.
#[tokio::test]
async fn a_running_probe_is_followed_and_cancel_needs_one() {
    let measuring = run(CapacityPhase::Measuring, Some((2, "Calibrating", None)));
    let replies = vec![
        status(Some(measuring)),
        ended(CapacityPhase::Applied, "applied"),
    ];
    let followed = follow(&[], replies, Mode::Lines, Presses(0)).await;
    assert_eq!(
        followed.sent,
        [CapacityCommand::Status, CapacityCommand::Status]
    );
    assert_eq!(
        followed.lines[0],
        "probe: A probe is already running (run r1); showing its progress."
    );

    let followed = follow(
        &["--cancel"],
        vec![status(Some(ended(CapacityPhase::Failed, "x").run.unwrap()))],
        Mode::Lines,
        Presses(0),
    )
    .await;
    assert!(followed.result.is_none());
    assert_eq!(followed.lines[0], "probe: No probe is running.");

    let replies = vec![
        status(None),
        status(Some(run(CapacityPhase::Pending, None))),
        ended(
            CapacityPhase::Proposed,
            "measured 589,824 tokens with 1 instance; not applied (dry run)",
        ),
    ];
    let followed = follow(&["--dry-run"], replies, Mode::Lines, Presses(0)).await;
    assert_eq!(
        followed.lines[followed.lines.len() - 2..],
        [
            "probe: Dry run r1: measured 589,824 tokens with 1 instance; not applied (dry run).",
            "probe: Apply it within 7 days with `quip probe --apply r1`.",
        ]
    );
}

#[tokio::test]
async fn the_trial_never_advertises_an_installable_candidate() {
    let replies = vec![
        status(None),
        status(Some(run(CapacityPhase::Pending, None))),
        ended(CapacityPhase::Proposed, "ordinary proposal"),
    ];
    let trial = follow(
        &["--full-context", "--dry-run"],
        replies,
        Mode::Lines,
        Presses(0),
    )
    .await;
    assert!(
        !trial
            .lines
            .iter()
            .any(|line| line.contains("--apply") || line.contains("ordinary proposal"))
    );
}

#[tokio::test]
async fn overlap_shows_the_same_measurement_to_starters_followers_and_status() {
    let detail = "Overlap diagnostic · 2 × 32K · round 1 (320 + 280 simultaneous decode tokens, \
                  estimated 30.0 tok/s combined) · round 2 (310 + 300 simultaneous decode tokens, \
                  estimated 30.5 tok/s combined) · Capacity unchanged.";
    let mut result = ended(CapacityPhase::Proposed, detail);
    result.backend = EngineBackend::LlamaCpp;
    let mut measuring = status(Some(run(
        CapacityPhase::Measuring,
        Some((1, "Checking simultaneous recall", None)),
    )));
    measuring.backend = EngineBackend::LlamaCpp;
    let mut idle = status(None);
    idle.backend = EngineBackend::LlamaCpp;
    let replies = vec![idle, measuring.clone(), result.clone()];
    let followed = follow(&["--overlap"], replies.clone(), Mode::Lines, Presses(0)).await;
    assert_eq!(followed.result.as_ref(), Some(&result));
    assert_eq!(followed.lines.last().unwrap(), &format!("probe: {detail}"));
    assert!(followed.lines.iter().all(|line| !line.contains("--apply")));
    let joined = follow(
        &[],
        vec![measuring, result.clone()],
        Mode::Terminal,
        Presses(0),
    )
    .await;
    assert_eq!(joined.lines.last().unwrap(), detail);
    let json = follow(
        &["--overlap", "--when-idle", "--json"],
        replies,
        Mode::Json,
        Presses(0),
    )
    .await;
    assert_eq!(
        json.sent,
        [
            CapacityCommand::Status,
            CapacityCommand::Overlap {
                start: CapacityStart::Idle,
                wait_seconds: None,
            },
            CapacityCommand::Status
        ]
    );
    assert_eq!(json.lines.len(), 3);
    let final_line = json.lines.last().unwrap();
    assert_eq!(
        serde_json::from_str::<CapacityStatus>(final_line).unwrap(),
        result
    );
    let buffer = Buffer::default();
    let mut output = Output::to(Mode::Lines, Box::new(buffer.clone()));
    output.status(&result).unwrap();
    assert_eq!(
        buffer.lines().last().unwrap(),
        &format!("Last probe run r1: {detail}")
    );
    let buffer = Buffer::default();
    let mut output = Output::to(Mode::Json, Box::new(buffer.clone()));
    output.status(&result).unwrap();
    assert_eq!(buffer.lines(), [final_line.as_str()]);
}

#[tokio::test]
async fn overlap_rejects_an_ordinary_result_and_never_retries_as_a_regular_probe() {
    let refused = attempt(
        &["--overlap"],
        vec![
            Ok(status(None)),
            Err(Refused {
                code: ErrorCode::InvalidRequest,
                message: "Run `quip restart`.".into(),
            }),
        ],
        Mode::Lines,
        Presses(0),
    )
    .await;
    assert_eq!(
        refused.result.unwrap_err().to_string(),
        "Run `quip restart`."
    );
    for phase in [CapacityPhase::Applied, CapacityPhase::Proposed] {
        let followed = attempt(
            &["--overlap", "--json"],
            vec![
                Ok(status(None)),
                Ok(status(Some(run(CapacityPhase::Pending, None)))),
                Ok(ended(phase, "ordinary result")),
            ],
            Mode::Json,
            Presses(0),
        )
        .await;
        assert!(
            followed
                .result
                .unwrap_err()
                .to_string()
                .contains("no overlap diagnostic result")
        );
    }
}

#[tokio::test]
async fn overlap_cancels_only_the_observed_run_and_suggests_the_same_check_if_deferred() {
    let pending = || status(Some(run(CapacityPhase::Pending, None)));
    let cancelled = ended(CapacityPhase::Cancelled, "cancelled");
    let followed = follow(
        &["--overlap"],
        vec![status(None), pending(), pending(), cancelled],
        Mode::Lines,
        Presses(1),
    )
    .await;
    assert_eq!(
        followed.sent[2],
        CapacityCommand::CancelObserved {
            run_id: "r1".into()
        }
    );
    assert_eq!(exit_code(followed.result.unwrap().run.unwrap().phase), 4);
    let deferred = ended(CapacityPhase::Deferred, "GPU busy");
    let followed = follow(
        &["--overlap"],
        vec![status(None), pending(), deferred],
        Mode::Lines,
        Presses(0),
    )
    .await;
    assert!(
        followed
            .lines
            .last()
            .unwrap()
            .contains("`quip probe --overlap`")
    );
    assert_eq!(exit_code(followed.result.unwrap().run.unwrap().phase), 3);
}

/// An older daemon refuses the opening status. Even if the status works
/// and only the trial is unknown, never retry it as an ordinary probe.
#[tokio::test]
async fn full_context_keeps_the_restart_hint_and_never_falls_back_to_start() {
    let message = "The daemon is older. Run `quip restart`.";
    for code in [ErrorCode::VersionMismatch, ErrorCode::InvalidRequest] {
        let mut replies = Vec::new();
        let mut expected = vec![CapacityCommand::Status];
        if code == ErrorCode::InvalidRequest {
            replies.push(Ok(status(None)));
            expected.push(CapacityCommand::FullContext {
                start: CapacityStart::Idle,
                wait_seconds: Some(120),
            });
        }
        replies.push(Err(Refused {
            code,
            message: message.into(),
        }));
        let followed = attempt(
            &["--full-context", "--when-idle", "--wait", "2m", "--json"],
            replies,
            Mode::Json,
            Presses(0),
        )
        .await;
        assert_eq!(followed.sent, expected);
        assert!(followed.lines.is_empty());
        let error = followed.result.unwrap_err();
        assert_eq!(error.downcast_ref::<Refused>().unwrap().code, code);
        assert_eq!(error.to_string(), message);
    }
}

/// The daemon's refusal of a start while another probe runs.
fn busy() -> Refused {
    Refused {
        code: ErrorCode::Busy,
        message: "a capacity probe (run r1) is running; wait for it to finish or cancel it".into(),
    }
}

/// A probe someone else started is followed only for a request it carries
/// out. A dry run, a candidate's apply, a context-only probe or offload
/// validation is refused with status 3 instead of ending with that run's
/// outcome, whether the opening status or the daemon's refusal of the start
/// shows the run.
#[tokio::test]
async fn another_clients_probe_is_followed_only_when_it_does_what_was_asked() {
    let measuring = || status(Some(run(CapacityPhase::Measuring, None)));
    for args in [
        &["--dry-run"][..],
        &["--apply", "r7"],
        &["--context-only"],
        &["--include-offload"],
        &["--allow-partial-offload"],
        &["--full-context"],
        &["--overlap"],
    ] {
        let followed = attempt(args, vec![Ok(measuring())], Mode::Lines, Presses(0)).await;
        assert_eq!(exit_status(&followed.result), Some(3), "{args:?}");
        assert_eq!(followed.sent, [CapacityCommand::Status], "{args:?}");
        assert!(
            followed.lines[0].starts_with(
                "probe: A probe is already running (run r1), and it \
                 does not do what `"
            ),
            "{:?}",
            followed.lines
        );
        assert!(followed.lines[0].ends_with(
            "so nothing started. Wait for it to end, or cancel it with `quip probe --cancel`, \
             then run this again."
        ));

        // The run started between the status and the start.
        let followed = attempt(
            args,
            vec![Ok(status(None)), Err(busy()), Ok(measuring())],
            Mode::Json,
            Presses(0),
        )
        .await;
        assert_eq!(exit_status(&followed.result), Some(3), "{args:?}");
        assert_eq!(followed.sent.len(), 3);
        // JSON output still ends with the status.
        let last: serde_json::Value = serde_json::from_str(followed.lines.last().unwrap()).unwrap();
        assert_eq!(last["run"]["phase"], "measuring");
    }

    // A plain probe or a start policy follows the run that won the race.
    for args in [&[][..], &["--when-idle", "--wait", "90s"]] {
        let followed = attempt(
            args,
            vec![
                Ok(status(None)),
                Err(busy()),
                Ok(status(Some(run(CapacityPhase::Pending, None)))),
                Ok(ended(CapacityPhase::Applied, "applied")),
            ],
            Mode::Lines,
            Presses(0),
        )
        .await;
        assert_eq!(
            followed.lines[0],
            "probe: A probe is already running (run r1); showing its progress."
        );
        assert_eq!(followed.sent.len(), 4);
        let ended = followed.result.unwrap().unwrap();
        assert_eq!(exit_code(ended.run.unwrap().phase), 0);
    }
}

#[tokio::test]
async fn probe_cancellation_stays_with_the_run_being_followed() {
    for (args, presses) in [(&["--cancel"][..], 0), (&[][..], 1)] {
        let mut previous = run(CapacityPhase::Measuring, None);
        previous.run_id = "original".into();
        for response in [
            Ok(status(Some(run(CapacityPhase::Measuring, None)))),
            Ok(status(None)),
            Err(Refused {
                code: ErrorCode::Conflict,
                message: "The displayed probe ended.".into(),
            }),
            Err(Refused {
                code: ErrorCode::InvalidRequest,
                message: "Older daemon.".into(),
            }),
        ] {
            let followed = attempt(
                args,
                vec![Ok(status(Some(previous.clone()))), response],
                Mode::Lines,
                Presses(presses),
            )
            .await;
            assert!(followed.result.is_err());
            assert_eq!(
                followed.sent,
                [
                    CapacityCommand::Status,
                    CapacityCommand::CancelObserved {
                        run_id: "original".into()
                    },
                ]
            );
        }
    }
}

/// A second Ctrl-C stops following a run the first one cancelled, and the
/// first one already does for `--cancel`; the daemon still ends the run.
#[tokio::test]
async fn a_second_interrupt_stops_following() {
    let restoring = || status(Some(run(CapacityPhase::Restoring, None)));
    let followed = attempt(
        &[],
        vec![
            Ok(status(None)),
            Ok(status(Some(run(CapacityPhase::Pending, None)))),
            Ok(restoring()),
            Ok(restoring()),
        ],
        Mode::Lines,
        Presses(2),
    )
    .await;
    assert_eq!(exit_status(&followed.result), Some(130));
    assert_eq!(
        followed.sent[1..],
        [
            CapacityCommand::Start(CapacityProbeRequest::default()),
            CapacityCommand::CancelObserved {
                run_id: "r1".into()
            },
            CapacityCommand::Status,
        ]
    );
    assert_eq!(
        followed.lines[followed.lines.len() - 3..],
        [
            "probe: Cancelling the probe; production comes back with its limits. Press Ctrl-C \
             again to stop waiting.",
            "probe: restoring production",
            "probe: Stopped waiting; the daemon still cancels the probe and brings production \
             back. Run `quip probe --status` to see how it ends.",
        ]
    );

    let measuring = || status(Some(run(CapacityPhase::Measuring, None)));
    let followed = attempt(
        &["--cancel"],
        vec![Ok(measuring()), Ok(restoring())],
        Mode::Lines,
        Presses(1),
    )
    .await;
    assert_eq!(exit_status(&followed.result), Some(130));
    assert_eq!(
        followed.sent,
        [
            CapacityCommand::Status,
            CapacityCommand::CancelObserved {
                run_id: "r1".into()
            }
        ]
    );
}

/// A phase from a later daemon may be an end: it is not followed as a
/// running probe, and following stops when a run reaches one, saying so.
#[tokio::test]
async fn a_phase_this_client_does_not_know_ends_the_following() {
    let unknown = |run_id: &str| {
        let mut run = run(CapacityPhase::Unknown, None);
        run.run_id = run_id.into();
        status(Some(run))
    };
    // A later daemon's last run is not followed; a new one starts.
    let followed = follow(
        &[],
        vec![
            unknown("r0"),
            status(Some(run(CapacityPhase::Pending, None))),
            unknown("r1"),
        ],
        Mode::Lines,
        Presses(0),
    )
    .await;
    assert_eq!(
        followed.sent[..2],
        [
            CapacityCommand::Status,
            CapacityCommand::Start(CapacityProbeRequest::default()),
        ]
    );
    assert_eq!(
        followed.lines.last().unwrap(),
        "probe: Probe run r1 is in a phase this quip does not know, from a newer daemon, so it \
         cannot follow the run; it may have ended. Run `quip probe --status` with the quip that \
         matches the daemon."
    );
    assert_eq!(
        followed.result.unwrap().run.unwrap().phase,
        CapacityPhase::Unknown
    );

    // `--cancel` still asks the daemon to cancel such a run.
    let followed = follow(
        &["--cancel"],
        vec![unknown("r1"), unknown("r1"), unknown("r1")],
        Mode::Lines,
        Presses(0),
    )
    .await;
    assert_eq!(
        followed.sent,
        [
            CapacityCommand::Status,
            CapacityCommand::CancelObserved {
                run_id: "r1".into()
            },
            CapacityCommand::Status
        ]
    );
    assert!(followed.lines[0].starts_with("probe: Cancelling probe run r1."));
}

fn omlx(instances: Option<u32>) -> Settings {
    Settings {
        execution: ExecutionSettings::ManagedOmlx(ManagedOmlxSettings {
            instances: instances.and_then(NonZeroU32::new),
            ..ManagedOmlxSettings::new("/fixture/python".into())
        }),
        ..Settings::default()
    }
}

fn llama(context_tokens: Option<u32>) -> Settings {
    Settings {
        execution: ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings {
            context_tokens,
            ..ManagedLlamaSettings::default()
        }),
        ..Settings::default()
    }
}

/// `--unpin` removes only what earlier setups wrote: llama.cpp's old
/// default contexts, a context equal to the matching measurement, and the
/// Mac's always-saved `instances = 1`.
#[test]
fn unpin_names_only_pins_earlier_setups_wrote() {
    let measured = |tokens| {
        ReceiptLookup::Matched(CapacityReceipt::new(
            CapacityProfile {
                host: "sha256:host".into(),
                backend: "llama.cpp".into(),
                backend_revision: "b1".into(),
                model: "qwen4-abliterated".into(),
                weights: "w:Q3_K_M".into(),
                instances: 1,
                ple_ssd_offload: false,
            },
            tokens,
            1,
            "quip-probe v1",
        ))
    };
    let lines = |settings: &Settings, lookup: &ReceiptLookup| -> Vec<String> {
        historical_pins(settings, lookup)
            .into_iter()
            .map(|pin| pin.line)
            .collect()
    };
    assert_eq!(
        lines(&llama(Some(32_768)), &ReceiptLookup::Missing),
        ["context_tokens = 32768"]
    );
    assert_eq!(
        lines(&llama(Some(8_192)), &ReceiptLookup::Missing),
        ["context_tokens = 8192"]
    );
    assert_eq!(
        lines(&llama(Some(184_320)), &measured(184_320)),
        ["context_tokens = 184320"]
    );
    assert!(lines(&llama(Some(184_320)), &measured(172_032)).is_empty());
    assert!(lines(&llama(Some(65_536)), &ReceiptLookup::Missing).is_empty());
    assert!(lines(&llama(None), &ReceiptLookup::Missing).is_empty());
    assert_eq!(
        lines(&omlx(Some(1)), &ReceiptLookup::Missing),
        ["instances = 1"]
    );
    assert!(lines(&omlx(Some(2)), &ReceiptLookup::Missing).is_empty());
    assert!(lines(&omlx(None), &ReceiptLookup::Missing).is_empty());

    let ExecutionSettings::ManagedLlamaCpp(managed) =
        without_historical_pins(&llama(Some(32_768)), &ReceiptLookup::Missing).execution
    else {
        panic!("llama.cpp");
    };
    assert_eq!(managed.context_tokens, None);
    let ExecutionSettings::ManagedOmlx(managed) =
        without_historical_pins(&omlx(Some(1)), &ReceiptLookup::Missing).execution
    else {
        panic!("oMLX");
    };
    assert_eq!(managed.instances, None);
}

mod capacity_plans;
mod setup;
mod unpin;

/// `--allow-partial-offload` is refused on a Mac before the daemon is
/// asked, and its result names the spilled context and how to use it.
#[tokio::test]
async fn partial_offload_is_for_llama_and_its_result_says_how_to_use_it() {
    let (_root, paths) = unpin::installed(omlx(None));
    let error = super::run(&paths, &parse(&["--allow-partial-offload"]).unwrap())
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), PARTIAL_OFFLOAD_LLAMA_ONLY);

    let alternative = |reason: &str| quip_runtime::capacity::ProbeAlternative {
        instances: None,
        ple_ssd_offload: None,
        quantization: Some("Q3_K_M".into()),
        available: false,
        measured: true,
        context_tokens: Some(262_144),
        reason: Some(reason.into()),
        resident_bytes: None,
    };
    let mut report = sample_probe_report();
    assert_eq!(partial_offload_text(&report), None);
    report.alternatives.push(alternative(
        "with CPU spill: 262,144 passed, recall exact, decode 65 tokens/s at depth (−40%)",
    ));
    assert_eq!(
        partial_offload_text(&report).unwrap(),
        "Partial offload: with CPU spill: 262,144 passed, recall exact, decode 65 tokens/s at \
         depth (−40%). The receipt keeps 184,320 tokens, measured entirely on the GPU. To use \
         262,144 tokens, run `quip settings set capacity.allow_partial_offload true` and pin \
         context_tokens = 262144 with `quip settings edit`; replies at that depth are slower."
    );
    report.alternatives[0] = alternative("with CPU spill: 262,144 did not load");
    assert_eq!(
        partial_offload_text(&report).unwrap(),
        "Partial offload: with CPU spill: 262,144 did not load. The receipt keeps 184,320 \
         tokens, measured entirely on the GPU."
    );

    // A split's report lists its GPUs, and the line names them.
    report.decision.context_tokens = 933_888;
    report.devices = serde_json::from_value(serde_json::json!([
        {"cuda_index": 0, "uuid": "GPU-ce7fc115-a5a0-e854-7230-66f5e1a81583",
         "label": "GPU 0 (GPU-ce7fc115…)", "free_idle_mib": 24_066, "layers": [0, 19],
         "projector": true, "output": false},
        {"cuda_index": 1, "uuid": "GPU-e97ced9a-8975-3c69-2ee4-b5506c58b591",
         "label": "GPU 1 (GPU-e97ced9a…)", "free_idle_mib": 24_210, "layers": [20, 39],
         "projector": false, "output": true},
    ]))
    .unwrap();
    let mut split = alternative(
        "with CPU spill: 1,048,576 passed, recall exact, decode 108 tokens/s at depth (+0%); \
         the load still fit entirely on the GPUs",
    );
    split.context_tokens = Some(1_048_576);
    report.alternatives[0] = split;
    assert_eq!(
        partial_offload_text(&report).unwrap(),
        "Partial offload: with CPU spill: 1,048,576 passed, recall exact, decode 108 tokens/s at \
         depth (+0%); the load still fit entirely on the GPUs. The receipt keeps 933,888 tokens, \
         measured entirely on the GPUs. To use 1,048,576 tokens, run `quip settings set \
         capacity.allow_partial_offload true` and pin context_tokens = 1048576 with `quip \
         settings edit`; replies at that depth are slower."
    );
}

fn keys(value: &serde_json::Value) -> Vec<&str> {
    let mut keys: Vec<&str> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    keys
}

#[test]
fn probe_plan_reports_the_supplied_host_without_a_daemon_or_engine() {
    use quip_runtime::capacity::host::{LinuxFacts, MacFacts, PlatformFacts};
    for (os, arch, platform, backend) in [
        (
            "linux",
            "x86_64",
            PlatformFacts::Linux(LinuxFacts::default()),
            "llama.cpp",
        ),
        (
            "macos",
            "aarch64",
            PlatformFacts::Mac(MacFacts {
                chip: Some("Apple M5 Max".into()),
                os_version: Some("26.0".into()),
                memory_bytes: Some(128 << 30),
                ..Default::default()
            }),
            "omlx",
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let paths = RuntimePaths {
            remote: false,
            launch: Default::default(),
            state: root.path().join("state"),
            config: root.path().join("config"),
        };
        let host = HostFacts {
            os: os.into(),
            arch: arch.into(),
            platform,
        };
        let plan = build_plan_on(
            &paths,
            &Settings::default(),
            &host,
            &NvidiaSmi::new(root.path().join("missing-driver")),
        );
        let text = plan.render();
        for section in [
            "Capacity plan (no daemon or engine was started)\n",
            "\nHost\n  operating system: ",
            "\nEligibility\n",
            "\nCapacity receipt\n  No capacity measurement for this host and profile.\n",
            "\nPins\n  Context: automatic\n",
            "\nPredicted decision\n",
            "\nFallback without a matching receipt: ",
            "\nDuration: ",
        ] {
            assert!(text.contains(section), "{section:?} missing from:\n{text}");
        }

        let plan = serde_json::to_value(plan).unwrap();
        assert_eq!(
            keys(&plan),
            [
                "backend",
                "duration",
                "eligibility",
                "fallback",
                "host",
                "model",
                "notes",
                "pins",
                "prediction",
                "profile",
                "receipt",
                "schema"
            ]
        );
        assert_eq!(plan["schema"], "quip-probe-plan-v1");
        assert_eq!(plan["host"]["os"], os);
        assert_eq!(plan["host"]["arch"], arch);
        // Only the first 8 digits of the fingerprint, and facts as people read
        // them.
        let fingerprint = plan["host"]["fingerprint"].as_str().unwrap();
        assert!(
            fingerprint.starts_with("sha256:") && fingerprint.ends_with('…'),
            "{fingerprint}"
        );
        assert_eq!(fingerprint.chars().count(), "sha256:".len() + 8 + 1);
        let facts = plan["host"]["facts"].as_array().unwrap();
        assert!(facts.len() >= 2);
        assert_eq!(facts[0]["label"], "operating system");
        assert_eq!(facts[0]["value"], os);
        assert_eq!(
            keys(&plan["eligibility"]),
            ["eligible", "gpu", "notices", "unmet"]
        );
        assert_eq!(plan["receipt"]["state"], "missing");
        assert!(plan["prediction"]["instances"].as_u64().is_some());
        assert!(plan["prediction"]["quantizations"].is_array());
        assert!(plan["duration"]["disruption"].as_str().is_some());
        assert_eq!(plan["backend"], backend);
        assert_eq!(plan["profile"], "setup");
        if os == "linux" {
            assert_eq!(plan["eligibility"]["eligible"], false);
            assert!(plan["prediction"]["error"].is_string());
        }
        assert_eq!(root.path().read_dir().unwrap().count(), 0);
    }
}

fn sample_probe_report() -> quip_runtime::capacity::CapacityProbeReport {
    serde_json::from_value(serde_json::json!({
        "schema_version": quip_runtime::capacity::CAPACITY_RECORD_SCHEMA_VERSION,
        "run_id": "r1",
        "probe_version": 1,
        "build": "quip 0.1.0 (unknown)",
        "measured_at_ms": 1,
        "duration_ms": 1,
        "profile": {
            "host": "sha256:host",
            "backend": "llama.cpp",
            "backend_revision": "b13085",
            "model": "qwen4-abliterated",
            "weights": "Q3_K_M",
            "instances": 1,
            "ple_ssd_offload": false,
        },
        "host_facts": [],
        "conditions": {},
        "steps": [],
        "decision": {
            "context_tokens": 184_320,
            "output_tokens": 23_040,
            "instances": 1,
            "parallel": 1,
            "ple_ssd_offload": false,
            "limited_by": "GPU memory",
            "reasons": [],
        },
        "alternatives": [],
        "quantizations": [],
    }))
    .unwrap()
}

#[test]
fn full_context_requires_exact_input_and_the_entire_reply_budget() {
    let mut report = sample_probe_report();
    // An older daemon can propose a perfectly valid ordinary receipt
    // after ignoring the trial flag. Only a deep validation can succeed.
    use quip_runtime::capacity::{ProbeStep, ProbeStepKind, ProbeStepOutcome};
    report.profile.host = quip_runtime::capacity::fingerprint(&report.host_facts);
    assert!(check_full_context(&report).is_err());
    let mut load = ProbeStep::new(ProbeStepKind::Load, ProbeStepOutcome::Passed);
    load.context_tokens = Some(quip_types::FULL_CONTEXT_TOKENS);
    load.effective_context_tokens = Some(quip_types::FULL_CONTEXT_TOKENS);
    load.min_gpu_free_bytes = Some(1 << 30);
    load.min_host_available_bytes = Some(8 << 30);
    load.placement = Some(quip_runtime::capacity::PlacementFacts {
        verdict: quip_runtime::capacity::PlacementVerdict::Spilled,
        signals: vec![quip_runtime::capacity::PlacementSignal::MemoryReport],
        worker_vram_bytes: None,
        expected_vram_bytes: None,
        rss_file_bytes: None,
        gpu_free_bytes: load.min_gpu_free_bytes,
    });
    report.steps.push(load.clone());
    let mut step = ProbeStep::new(ProbeStepKind::Validate, ProbeStepOutcome::Passed);
    step.context_tokens = Some(1_048_576);
    step.min_gpu_free_bytes = load.min_gpu_free_bytes;
    step.min_host_available_bytes = load.min_host_available_bytes;
    step.prompt_tokens = Some(32_768);
    report.steps.push(step.clone());
    assert!(check_full_context(&report).is_err());
    report.decision.context_tokens = quip_types::FULL_CONTEXT_TOKENS;
    report.decision.output_tokens = quip_types::FULL_CONTEXT_OUTPUT;
    step.prompt_tokens = Some(1_047_552);
    report.steps.push(step.clone());
    assert!(check_full_context(&report).is_err());
    for (input, output, received, generated, pass) in [
        (1_047_552, 256, 1_047_552, 256, false),
        (1_015_809, 32_768, 1_015_809, 31, false),
        (1_014_926, 32_768, 1_014_926, 31, false),
        (1_014_927, 32_768, 1_014_926, 31, false),
        (1_014_927, 32_768, 1_014_927, 0, false),
        (1_014_927, 32_768, 1_014_927, 31, true),
        (1_015_808, 32_768, 1_015_808, 31, true),
    ] {
        step.prompt_tokens = Some(input);
        step.full_context = Some(quip_runtime::capacity::FullContextUsage {
            backend_input: received,
            output_limit: output,
            generated,
        });
        report.steps.push(step.clone());
        assert_eq!(check_full_context(&report).is_ok(), pass);
    }
    let mut missing = load.clone();
    missing.placement = None;
    report.steps.push(missing);
    report.steps.push(step.clone());
    assert!(check_full_context(&report).is_err());
    report.steps.push(load.clone());
    report.steps.push(step.clone());
    assert!(check_full_context(&report).is_ok());
    for mode in [Mode::Lines, Mode::Terminal, Mode::Json] {
        let buffer = Buffer::default();
        let mut output = Output::to(mode, Box::new(buffer.clone()));
        output.finish_full_context(&report).unwrap();
        let lines = buffer.lines();
        if mode == Mode::Json {
            assert!(lines.is_empty());
        } else {
            assert_eq!(lines.len(), 2);
            assert!(lines[1].contains("/model, select Context and press End then Enter"));
            assert!(lines[1].contains("may queue"));
        }
    }
    report.steps.last_mut().unwrap().first_token_ms = Some(1_290_104);
    for mode in [Mode::Lines, Mode::Terminal, Mode::Json] {
        let buffer = Buffer::default();
        let mut output = Output::to(mode, Box::new(buffer.clone()));
        output.finish_full_context(&report).unwrap();
        let lines = buffer.lines();
        if mode == Mode::Json {
            assert!(lines.is_empty());
        } else {
            assert_eq!(lines.len(), 3);
            assert!(lines[1].ends_with(
                "The first token took 21:30 for 1,015,808 input tokens during the recall check."
            ));
            assert!(lines[2].contains("may queue"));
        }
    }
    report.profile.host.push('0');
    let buffer = Buffer::default();
    let mut output = Output::to(Mode::Lines, Box::new(buffer.clone()));
    assert!(output.finish_full_context(&report).is_err());
    assert!(buffer.lines().is_empty());
    report.profile.host = quip_runtime::capacity::fingerprint(&report.host_facts);
    for effective in [None, Some(1_020_000)] {
        load.effective_context_tokens = effective;
        report.steps.push(load.clone());
        report.steps.push(step.clone());
        assert!(check_full_context(&report).is_err());
    }
    load.effective_context_tokens = Some(quip_types::FULL_CONTEXT_TOKENS);
    report.steps.push(load);
    step.outcome = ProbeStepOutcome::RecallFailed;
    report.steps.push(step);
    assert!(check_full_context(&report).is_err());
}

#[tokio::test]
async fn validation_attempts_print_once_in_order_even_at_the_same_size() {
    let step = |detail, notice: &str| {
        let mut current = run(CapacityPhase::Measuring, Some((5, detail, Some(90))));
        current.progress.as_mut().unwrap().notice = Some(notice.into());
        status(Some(current))
    };
    let first = "Validating 876,544 tokens";
    let next = "Retrying validation at 876,544 tokens";
    let reason = "Attempt 2 · Recall check failed at 876,544 tokens";
    let third = "Attempt 3 · Model unloaded at 876,544 tokens";
    for mode in [Mode::Terminal, Mode::Lines] {
        let replies = vec![
            status(None),
            status(Some(run(CapacityPhase::Pending, None))),
            step(first, "Attempt 1"),
            step(first, "Attempt 1"),
            step(next, reason),
            step(next, reason),
            step(next, third),
            step(next, third),
            ended(CapacityPhase::Applied, "done"),
        ];
        let followed = follow(&[], replies, mode, Presses(0)).await;
        let lines: Vec<_> = followed
            .lines
            .iter()
            .map(|line| line.trim_start_matches("probe: ").trim())
            .filter(|line| line.contains("Attempt") || line.contains("876,544"))
            .collect();
        if mode == Mode::Terminal {
            assert_eq!(lines, ["Attempt 1", first, reason, next, third]);
        } else {
            assert_eq!(
                lines,
                [
                    "Attempt 1",
                    "validating 876,544 tokens, step ETA 1:30",
                    reason,
                    "retrying validation at 876,544 tokens, step ETA 1:30",
                    third,
                    "retrying validation at 876,544 tokens, step ETA 1:30"
                ]
            );
        }
    }
}

#[tokio::test]
async fn joining_a_live_probe_shows_the_current_attempt_before_the_next_poll() {
    let mut current = run(
        CapacityPhase::Measuring,
        Some((5, "Validating 240,000 tokens", Some(90))),
    );
    let reason = "Attempt 2 · Memory limit reached at 262,144 tokens";
    let p = current.progress.as_mut().unwrap();
    p.notice = Some(reason.into());
    p.probe_eta = Some(CapacityProbeEta {
        seconds: 540,
        with_retries_seconds: 1560,
    });
    p.prefill = Some(quip_types::CapacityPrefill {
        processed: 60_000,
        total: 240_000,
        last_update_seconds: 0,
    });
    let live = status(Some(current));
    let next = status(Some(run(CapacityPhase::Restoring, None)));
    let done = ended(CapacityPhase::Applied, "applied");
    for replies in [
        vec![Ok(live.clone()), Ok(next.clone()), Ok(done.clone())],
        vec![
            Ok(status(None)),
            Err(busy()),
            Ok(live.clone()),
            Ok(next.clone()),
            Ok(done.clone()),
        ],
    ] {
        let followed = attempt(&[], replies, Mode::Terminal, Presses(0)).await;
        followed.result.unwrap();
        assert!(followed.lines[0].contains("already running"));
        assert_eq!(followed.lines[1], reason);
        assert_eq!(followed.lines[2].trim(), "Validating 240,000 tokens");
    }

    let buffer = Buffer::default();
    let mut output = Output::to(Mode::Terminal, Box::new(buffer.clone()));
    output.event(&live, Duration::ZERO).unwrap();
    let prompt =
        "prompt 25% (60,000/240,000 tokens), prompt ETA 1:30 · Probe ~9m · ~26m with retries";
    assert!(output.spinner.as_ref().unwrap().message().contains(prompt));
    output.status(&live).unwrap();
    let summary = buffer.lines().pop().unwrap();
    assert!(summary.contains(prompt) && summary.ends_with(reason));
}
