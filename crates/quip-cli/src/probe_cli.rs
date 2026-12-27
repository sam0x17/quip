//! `quip probe`: measure this host's model capacity through the daemon, or
//! plan it without one (design section 7.2).
//!
//! A probe runs inside the daemon as an engine transition. This command
//! starts, follows, cancels or reports it over the capacity protocol and
//! prints its progress: a spinner at a terminal, `probe:` lines otherwise,
//! or JSON lines with `--json`. The exit status says how the run ended: 0
//! applied, a dry run, a declined proposal or a completed diagnostic, 3
//! deferred, 4 cancelled and 1 failed.

use crate::capacity_view::{CapacityView, clock, phase_label, step_text};
use clap::Args;
use quip_runtime::{
    Client, RuntimeError, RuntimePaths, Settings, SettingsError, SettingsSnapshot, SettingsStamp,
    SettingsStore,
    capacity::{
        CapacityTarget, ProbeMeasurements, ReceiptLookup, grouped,
        host::{GpuInventory, HostFacts, NvidiaSmi},
        plan::{PlanContext, ProbePlan},
        read_probe_run,
    },
    engine::{EngineIntent, read_engine_intent, runs_managed_llama},
    service::{ServiceError, ServiceManager, ServiceSpec, SystemCommandRunner},
};
use quip_types::{
    CapacityApplyRequest, CapacityCommand, CapacityPhase, CapacityProbeRequest, CapacityRun,
    CapacityScope, CapacityStart, CapacityStatus, CapacitySummary, CapacityTrigger, ClientAction,
    ErrorCode, ServerResult,
};
use std::{
    collections::HashSet,
    future::Future,
    io::{self, IsTerminal, Write},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

pub(crate) mod plans;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Shown by `quip probe --help`.
pub const AFTER_HELP: &str = "\
Probing is optional. On a Mac, an ordinary measurement aims for about 8 minutes
with a 15-minute limit including retries. Resuming a slow context search can
take up to 45 minutes. SSD comparisons and full-context trials allow 45 minutes
each. With capacity.plan, the capacity and concurrency checks each have a
45-minute limit. Allow extra time for running work to finish and for model
shutdown and restart.";

/// How often a follower asks the daemon for the run.
const POLL: Duration = Duration::from_millis(500);
/// How often an unchanged step is repeated as a `probe:` line.
const LINE_INTERVAL: Duration = Duration::from_secs(30);
/// How long a run's measurements stay reusable, as `--resume` says.
const RESUME_DAYS: u64 = 7;

#[derive(Args, Clone, Debug, Default)]
pub(crate) struct ProbeArgs {
    /// Re-measure the context ceiling only, at the instance count production
    /// runs.
    #[arg(long, conflicts_with = "instances_only")]
    context_only: bool,
    /// Recompute the instance recommendation and measure only when an
    /// automatic count would change. On Linux, report the one-instance bound.
    #[arg(long, conflicts_with_all = [
        "dry_run", "include_offload", "allow_partial_offload", "resume",
    ])]
    instances_only: bool,
    /// Print the host facts, eligibility, receipt state, pins and predicted
    /// decision without starting the daemon or an engine.
    #[arg(long, conflicts_with_all = [
        "context_only", "instances_only", "dry_run", "apply", "include_offload",
        "allow_partial_offload", "when_idle", "at_turn_boundary", "at_request_boundary", "wait",
        "resume", "cancel", "status", "yes", "unpin",
    ])]
    plan: bool,
    /// Measure and keep the result as a candidate for `--apply` without
    /// applying it. The model still stops while it is measured.
    #[arg(long)]
    dry_run: bool,
    /// Apply the candidate a dry run kept, while it still matches this host
    /// and profile.
    #[arg(long, value_name = "RUN", conflicts_with_all = [
        "context_only", "instances_only", "dry_run", "include_offload", "allow_partial_offload",
        "resume",
    ])]
    apply: Option<String>,
    /// Also validate Qwen4 embedding offload to SSD on a Mac when the
    /// settings do not pin it.
    #[arg(long)]
    include_offload: bool,
    /// On managed llama.cpp, also measure the next context above the
    /// ceiling with part of the model on the CPU. The receipt keeps the
    /// ceiling measured entirely on the GPU; the larger context is reported
    /// for a context pin with `capacity.allow_partial_offload`.
    #[arg(long, conflicts_with = "include_offload")]
    allow_partial_offload: bool,
    /// Check a 1,048,576-token window with 32,768 tokens for output.
    /// Runs one long trial. On Mac, Qwen4 uses SSD-backed embeddings and
    /// Cascade stays resident. Linux allows CPU spill. Leaves settings and
    /// receipts unchanged.
    #[arg(long, conflicts_with_all = [
        "plan", "apply", "context_only", "instances_only", "include_offload", "allow_partial_offload",
        "status", "cancel", "resume", "unpin",
    ])]
    full_context: bool,
    /// Run two rounds of simultaneous recall in two fixed 32K slots.
    /// Requires managed Qwen4 Q3_K_M on two qualified RTX 4090s on Linux
    /// x86_64. Temporarily stops the serving engine. Leaves limits unchanged.
    #[arg(long, conflicts_with_all = [
        "plan", "apply", "context_only", "instances_only", "include_offload", "allow_partial_offload",
        "full_context", "dry_run", "status", "cancel", "resume", "unpin", "yes",
    ])]
    overlap: bool,
    /// Start only once no turn runs and no inference is active.
    #[arg(long, conflicts_with_all = ["at_turn_boundary", "at_request_boundary"])]
    when_idle: bool,
    /// Hold new turns and let running ones finish first (the default).
    #[arg(long, conflicts_with = "at_request_boundary")]
    at_turn_boundary: bool,
    /// Start once in-flight model requests finish; a running turn's next
    /// request waits for the probe.
    #[arg(long)]
    at_request_boundary: bool,
    /// How long to wait for running work before deferring, such as 90s,
    /// 10m or 1h (default 10m, at most 1h).
    #[arg(long, value_name = "DURATION", value_parser = parse_wait)]
    wait: Option<u64>,
    /// Check before starting that the last run kept a load and calibration
    /// of this profile from the past 7 days, and fail if not. Every run
    /// reuses them while they last, with or without this flag.
    #[arg(long)]
    resume: bool,
    /// Cancel the running probe; production comes back with its limits.
    #[arg(long, conflicts_with_all = [
        "context_only", "instances_only", "dry_run", "apply", "include_offload",
        "allow_partial_offload", "when_idle", "at_turn_boundary", "at_request_boundary", "wait",
        "resume", "status", "yes", "unpin",
    ])]
    cancel: bool,
    /// Print the capacity in use and the latest run.
    #[arg(long, conflicts_with_all = [
        "context_only", "instances_only", "dry_run", "apply", "include_offload",
        "allow_partial_offload", "when_idle", "at_turn_boundary", "at_request_boundary", "wait",
        "resume", "yes", "unpin",
    ])]
    status: bool,
    /// Accept a proposal, such as removing a historical pin, without asking.
    #[arg(long)]
    yes: bool,
    /// Print status events as JSON lines and the final status as the last
    /// line; with --plan, print the plan as JSON.
    #[arg(long)]
    json: bool,
    /// Remove pins earlier setups wrote, so the probe chooses: an explicit
    /// context_tokens of 8192 or 32768, or one equal to the measurement, and
    /// a Mac's instances = 1. A busy daemon is retried for --wait.
    #[arg(long, conflicts_with_all = [
        "context_only", "instances_only", "dry_run", "apply", "include_offload",
        "allow_partial_offload", "when_idle", "at_turn_boundary", "at_request_boundary", "resume",
    ])]
    unpin: bool,
    /// Write the follower's lines to standard error, so that `quip doctor
    /// --probe --json` keeps standard output for its JSON report.
    #[arg(skip)]
    lines_on_stderr: bool,
    /// The probe `quip setup` runs after activation, which the daemon does
    /// not run while `quip engine stop` keeps the engine stopped.
    #[arg(skip)]
    setup: bool,
}

/// `90`, `90s`, `10m` or `1h`, in seconds, at most an hour.
fn parse_wait(text: &str) -> std::result::Result<u64, String> {
    let (number, unit) = match text.find(|ch: char| !ch.is_ascii_digit()) {
        Some(index) => text.split_at(index),
        None => (text, "s"),
    };
    let scale = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        _ => return Err("use seconds, minutes or hours, such as 90s, 10m or 1h".into()),
    };
    let seconds = number
        .parse::<u64>()
        .ok()
        .and_then(|number| number.checked_mul(scale))
        .ok_or("use a whole number, such as 90s, 10m or 1h")?;
    if seconds == 0 || seconds > 3600 {
        return Err("wait from 1 second to 1 hour".into());
    }
    Ok(seconds)
}

/// How a probe command ended, as its exit status. The command has already
/// said why.
#[derive(Debug)]
pub(crate) struct ProbeExit(pub(crate) i32);

impl std::fmt::Display for ProbeExit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "the probe ended with status {}", self.0)
    }
}

impl std::error::Error for ProbeExit {}

/// The daemon's refusal of a capacity request. Its message says what to do.
#[derive(Debug)]
pub(crate) struct Refused {
    pub(crate) code: ErrorCode,
    pub(crate) message: String,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for Refused {}

/// Whether `error` is the daemon refusing a request as busy, as it refuses
/// a start or an apply while a probe runs.
fn refused_as_busy(error: &(dyn std::error::Error + 'static)) -> bool {
    error
        .downcast_ref::<Refused>()
        .is_some_and(|refused| refused.code == ErrorCode::Busy)
}

/// The exit status of a request that another client's running probe would
/// not carry out, as for a run deferred as busy.
const BUSY_WITH_ANOTHER_PROBE: i32 = 3;

/// The exit status for a run that ended in `phase`.
pub(crate) fn exit_code(phase: CapacityPhase) -> i32 {
    match phase {
        CapacityPhase::Applied | CapacityPhase::Proposed => 0,
        CapacityPhase::Deferred => 3,
        CapacityPhase::Cancelled => 4,
        _ => 1,
    }
}

fn finish(code: i32) -> Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(ProbeExit(code).into())
    }
}

pub(crate) async fn run(paths: &RuntimePaths, args: &ProbeArgs) -> Result<()> {
    if args.plan {
        return print_plan(paths, args.json);
    }
    if args.unpin {
        return unpin(paths, args, &mut CtrlC::new()).await;
    }
    if args.instances_only && !instances_need_probe(paths, args.json)? {
        return Ok(());
    }
    if args.resume {
        check_resumable(paths, args.context_only)?;
    }
    if args.allow_partial_offload && !runs_llama(&load_settings(paths)?) {
        return Err(PARTIAL_OFFLOAD_LLAMA_ONLY.into());
    }
    let mut client = DaemonCapacity(connect(paths).await?);
    let terminal = !args.json
        && !args.lines_on_stderr
        && io::stdout().is_terminal()
        && io::stderr().is_terminal();
    let mut output = if args.lines_on_stderr {
        Output::to(Mode::Lines, Box::new(io::stderr()))
    } else {
        Output::new(args.json, terminal)
    };
    if args.status {
        let status = client.request(CapacityCommand::Status).await?;
        output.status(&status)?;
        return Ok(());
    }
    if !args.json
        && !args.cancel
        && let Ok(EngineIntent::Inhibited) = read_engine_intent(&paths.state)
    {
        output.line(inhibited_line(args))?;
    }
    // The follower's listener also hears a press at the unpin question.
    let mut interrupts = CtrlC::new();
    let ended =
        follow_command(&mut client, args, &mut output, SystemClock, &mut interrupts).await?;
    let Some(status) = ended else {
        return Ok(());
    };
    let run = status.run.as_ref();
    if args.allow_partial_offload
        && !args.json
        && let Some(line) = run.and_then(|run| partial_offload_line(paths, run))
    {
        output.line(&line)?;
    }
    // `--cancel` succeeded once the run has ended, however it ended; a
    // phase this client does not know may not be an end.
    let code = match run {
        Some(run) if run.phase == CapacityPhase::Unknown => 1,
        _ if args.cancel => 0,
        run => run.map_or(1, |run| exit_code(run.phase)),
    };
    if args.overlap {
        // The result lives in the run itself. Never read a capacity report
        // or offer to remove a pin for a diagnostic.
        return finish(code);
    }
    if args.full_context && code == 0 {
        let report = run.and_then(|run| probe_report(paths, run, true))
            .ok_or("The 1M trial produced no matching report. Check the daemon version and run the trial again.")?;
        return output.finish_full_context(&report);
    }
    if let Some(proposal) = run.and_then(|run| run.proposal.clone())
        && !args.json
        && !args.full_context
    {
        output.line(&proposal)?;
        // Only pins an earlier setup wrote are removed for the user; one
        // they chose stays theirs to edit.
        let settings = load_settings(paths)?;
        let lookup = CapacityTarget::for_installation(&settings, paths)
            .map_or(ReceiptLookup::Missing, |target| target.lookup(&paths.state));
        if historical_pins(&settings, &lookup).is_empty() {
            output.line("Change the pin with `quip settings edit` to use the measurement.")?;
        } else if args.yes
            || (terminal
                && confirm_unless_interrupted("Remove the pin now?", &mut interrupts).await?)
        {
            unpin(
                paths,
                &ProbeArgs {
                    yes: true,
                    ..ProbeArgs::default()
                },
                &mut interrupts,
            )
            .await?;
        } else {
            output.line(&format!(
                "Run {} to let the probe choose.",
                unpin_command(terminal)
            ))?;
        }
    }
    finish(code)
}

const PARTIAL_OFFLOAD_LLAMA_ONLY: &str = "--allow-partial-offload applies to managed llama.cpp \
     only; oMLX keeps the whole model in unified memory";

fn runs_llama(settings: &Settings) -> bool {
    matches!(
        settings.execution,
        quip_runtime::settings::ExecutionSettings::ManagedLlamaCpp(_)
    )
}

/// What `--allow-partial-offload` measured, from the report of `run`: the
/// context a load partly on the CPU held, and how to use it.
fn partial_offload_line(paths: &RuntimePaths, run: &CapacityRun) -> Option<String> {
    partial_offload_text(&probe_report(paths, run, false)?)
}

fn probe_report(
    paths: &RuntimePaths,
    run: &CapacityRun,
    trial: bool,
) -> Option<quip_runtime::capacity::CapacityProbeReport> {
    if !matches!(run.phase, CapacityPhase::Applied | CapacityPhase::Proposed) {
        return None;
    }
    let settings = load_settings(paths).ok()?;
    let target = CapacityTarget::for_installation(&settings, paths)?;
    let read = if trial {
        quip_runtime::capacity::read_full_context_report
    } else {
        quip_runtime::capacity::read_report
    };
    read(&paths.state, &target.profile.backend, &target.profile.model)
        .ok()
        .flatten()
        .filter(|report| report.run_id == run.run_id)
}

/// A proposed normal ceiling says nothing about the separate trial. A
/// compatible older daemon may have ignored the new request entirely.
fn check_full_context(report: &quip_runtime::capacity::CapacityProbeReport) -> Result<()> {
    if report.full_context_passed() {
        return Ok(());
    }
    Err("1M trial incomplete. The report lacks an exact recall check with the full output budget. The applied context is unchanged.".into())
}

/// The line for the partial-offload alternative of `report`, if it has
/// one. A report of a split, which lists its GPUs, says the receipt was
/// measured on the GPUs.
fn partial_offload_text(report: &quip_runtime::capacity::CapacityProbeReport) -> Option<String> {
    let alternative = report
        .alternatives
        .iter()
        .find(|alternative| alternative.is_partial_offload())?;
    let reason = alternative.reason.as_deref()?;
    let gpu = if report.devices.is_empty() {
        "GPU"
    } else {
        "GPUs"
    };
    let mut line = format!(
        "Partial offload: {reason}. The receipt keeps {} tokens, measured entirely on the {gpu}.",
        grouped(report.decision.context_tokens)
    );
    if reason.contains(" passed") {
        let tokens = alternative.context_tokens?;
        line.push_str(&format!(
            " To use {} tokens, run `quip settings set capacity.allow_partial_offload true` and \
             pin context_tokens = {tokens} with `quip settings edit`; replies at that depth are \
             slower.",
            grouped(tokens)
        ));
    }
    Some(line)
}

/// What a run does while `quip engine stop` keeps production stopped.
fn inhibited_line(args: &ProbeArgs) -> &'static str {
    if args.overlap {
        "The engine is stopped. The overlap diagnostic uses a private engine and leaves production stopped with the same settings."
    } else if args.full_context {
        "The engine is stopped. The 1M trial uses a private engine and leaves production stopped with the same settings."
    } else if args.apply.is_some() {
        "The engine is stopped (quip engine stop). Installing the candidate starts no engine \
         and leaves production stopped; it applies at the next `quip engine start`."
    } else {
        "The engine is stopped (quip engine stop). The probe runs its own engines and leaves \
         production stopped; the result applies at the next `quip engine start`."
    }
}

/// `quip doctor --probe`: a probe with the defaults, then the doctor. With
/// `--json`, the probe's `probe:` lines go to standard error and the report
/// alone to standard output.
pub(crate) async fn before_doctor(paths: &RuntimePaths, json: bool) -> i32 {
    with_defaults(paths, json).await
}

/// A probe with the defaults, writing `probe:` lines to standard error when
/// `lines_on_stderr`. Returns its exit status, having said why.
async fn with_defaults(paths: &RuntimePaths, lines_on_stderr: bool) -> i32 {
    let args = ProbeArgs {
        lines_on_stderr,
        ..ProbeArgs::default()
    };
    match run(paths, &args).await {
        Ok(()) => 0,
        Err(error) => match error.downcast_ref::<ProbeExit>() {
            Some(exit) => exit.0,
            None => {
                eprintln!("quip: probe: {}", crate::terminal_safe(&error.to_string()));
                1
            }
        },
    }
}

async fn connect(paths: &RuntimePaths) -> Result<Client> {
    match Client::connect(paths).await {
        Ok(client) => Ok(client),
        Err(RuntimeError::Io(error))
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            Err(
                "the daemon is not running; start it with `quip start`, then retry the same command"
                    .into(),
            )
        }
        Err(error) => Err(error.into()),
    }
}

fn load_settings(paths: &RuntimePaths) -> Result<Settings> {
    match SettingsStore::open(&paths.config)?.load() {
        Ok(snapshot) => Ok(snapshot.settings),
        Err(SettingsError::Missing) => Ok(Settings::default()),
        Err(error) => Err(error.into()),
    }
}

fn build_plan(paths: &RuntimePaths, settings: &Settings) -> ProbePlan {
    // The plan shows these facts and looks up receipts with them.
    build_plan_on(paths, settings, &HostFacts::detect(), &NvidiaSmi::system())
}

fn build_plan_on(
    paths: &RuntimePaths,
    settings: &Settings,
    facts: &HostFacts,
    gpus: &dyn GpuInventory,
) -> ProbePlan {
    ProbePlan::build(&PlanContext {
        settings,
        state_dir: &paths.state,
        config_dir: &paths.config,
        facts,
        gpus,
        options: settings.execution.gpu_options(),
        quip_process: &|pid| runs_managed_llama(&paths.state, pid),
    })
}

fn print_plan(paths: &RuntimePaths, json: bool) -> Result<()> {
    let settings = load_settings(paths)?;
    let plan = build_plan(paths, &settings);
    if json {
        println!("{}", serde_json::to_string_pretty(&plan)?);
    } else {
        print!("{}", plan.render());
    }
    Ok(())
}

/// What `--instances-only` decides before any daemon.
pub(crate) struct InstancesDecision {
    pub(crate) message: String,
    /// A probe must validate a new automatic count.
    pub(crate) probe: bool,
    pub(crate) current: u32,
    pub(crate) recommended: u32,
    pub(crate) pinned: Option<u32>,
}

/// `--instances-only` before any daemon, here and in the TUI's `/probe
/// instances`: whether a probe must validate a new automatic count. Linux
/// reports its bound of one instance, a pinned count reports the
/// recommendation and how to unpin, and an unchanged automatic count needs
/// nothing.
pub(crate) fn instances_decision(paths: &RuntimePaths) -> Result<InstancesDecision> {
    let settings = load_settings(paths)?;
    // Neither the memory budget nor the selected GPU set changes the
    // Linux instance bound. Avoid querying the driver and refreshing the
    // inventory cache just to report it.
    if matches!(
        &settings.execution,
        quip_runtime::ExecutionSettings::ManagedLlamaCpp(_)
    ) {
        return Ok(InstancesDecision {
            message: "Instances: 1. On qualified GPUs with full offload, chats can share this model copy. Available memory, context \
                      windows and the active run limit determine how many can run at once. See /model → GPU \
                      Allocation for an estimate."
                .into(),
            probe: false,
            current: 1,
            recommended: 1,
            pinned: None,
        });
    }
    let plan = build_plan(paths, &settings);
    let Some(view) = CapacityView::read(&settings, &paths.state, &paths.config) else {
        return Err("no managed backend is saved; run `quip setup` first".into());
    };
    if !view.managed() {
        return Err("an external endpoint keeps its configured context and is not probed".into());
    }
    let recommended = plan.prediction.instances;
    let current = view.capacity.instances;
    let (message, probe) = if let Some(pin) = view.pins.instances {
        (
            format!(
                "Recommended instances: {recommended}; your saved setting pins {pin}. Run \
                 `quip probe --unpin` to let the probe choose."
            ),
            false,
        )
    } else if recommended == current {
        (
            format!("Instances: {current} (automatic), as recommended; nothing to measure."),
            false,
        )
    } else {
        (
            format!(
                "Recommended instances: {recommended}, production runs {current}; measuring the \
                 context for the new count."
            ),
            true,
        )
    };
    Ok(InstancesDecision {
        message,
        probe,
        current,
        recommended,
        pinned: view.pins.instances,
    })
}

/// Print [`instances_decision`] and say whether a probe must run.
fn instances_need_probe(paths: &RuntimePaths, json: bool) -> Result<bool> {
    let decision = instances_decision(paths)?;
    if json {
        if !decision.probe {
            println!(
                "{}",
                serde_json::json!({
                    "instances": decision.current,
                    "recommended_instances": decision.recommended,
                    "pinned": decision.pinned,
                    "detail": decision.message,
                })
            );
        }
    } else {
        println!("{}", decision.message);
    }
    Ok(decision.probe)
}

/// `--resume` is strict: the last run must have kept a load and calibration
/// of this profile from the last week.
fn check_resumable(paths: &RuntimePaths, context_only: bool) -> Result<()> {
    let settings = load_settings(paths)?;
    let mut target = CapacityTarget::for_installation(&settings, paths)
        .ok_or("no managed backend is saved; run `quip setup` first")?;
    if target.profile.backend == "omlx" {
        // Match the daemon's first load. A context-only probe uses the
        // current count even when the plan recommends a different one.
        target.profile.instances = if context_only {
            target.resolve(&paths.state).instances
        } else {
            build_plan(paths, &settings).prediction.instances.max(1)
        };
    }
    let run = read_probe_run(&paths.state)?;
    let reusable = run
        .as_ref()
        .and_then(|run| run.measurements.as_ref())
        .is_some_and(|measurements: &ProbeMeasurements| {
            measurements.reusable_for(&target.profile, quip_runtime::now_ms())
        });
    if reusable {
        Ok(())
    } else {
        Err(format!(
            "nothing to resume: no load and calibration of this profile from the last \
             {RESUME_DAYS} days; run `quip probe`"
        )
        .into())
    }
}

/// The capacity protocol, as a follower uses it.
pub(crate) trait CapacityClient {
    fn request(
        &mut self,
        command: CapacityCommand,
    ) -> impl Future<Output = Result<CapacityStatus>> + Send;
}

struct DaemonCapacity(Client);

impl CapacityClient for DaemonCapacity {
    async fn request(&mut self, command: CapacityCommand) -> Result<CapacityStatus> {
        match self
            .0
            .request(ClientAction::Capacity(Box::new(command)))
            .await
        {
            Ok(ServerResult::Capacity(status)) => Ok(*status),
            Ok(_) => Err("the daemon answered a capacity request with something else".into()),
            // The daemon's refusal says what to do.
            Err(RuntimeError::Remote(error)) => Err(Refused {
                code: error.code,
                message: error.message,
            }
            .into()),
            Err(error) => Err(error.into()),
        }
    }
}

/// Time as a follower sees it.
pub(crate) trait Clock {
    fn now(&self) -> Duration;
    fn sleep(&mut self, duration: Duration) -> impl Future<Output = ()> + Send;
}

pub(crate) struct SystemClock;

static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        START.elapsed()
    }

    async fn sleep(&mut self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }
}

/// Interrupts as a follower sees them.
pub(crate) trait Interrupts {
    /// Resolves at the next interrupt.
    fn next(&mut self) -> impl Future<Output = ()> + Send;
}

/// One listener lent to each step, so a press between them is not lost.
impl<T: Interrupts> Interrupts for &mut T {
    fn next(&mut self) -> impl Future<Output = ()> + Send {
        (**self).next()
    }
}

/// Ctrl-C, listened for once the follower first waits for the run, so a
/// press before that ends the command as it always does, and every later
/// press is seen.
///
/// Once anything in the process listens for Ctrl-C, a press no longer ends
/// it, even after that listener is gone. A command that listened earlier,
/// as setup does while it downloads, takes a [`CtrlC::listening`] before it
/// stops, so the presses that follow reach the steps after it.
pub(crate) struct CtrlC(Option<tokio::signal::unix::Signal>);

impl CtrlC {
    pub(crate) fn new() -> Self {
        Self(None)
    }

    /// Listening already, so a press before the first [`Interrupts::next`]
    /// is seen there.
    pub(crate) fn listening() -> Self {
        Self(tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok())
    }
}

impl Interrupts for CtrlC {
    async fn next(&mut self) {
        if self.0.is_none() {
            self.0 = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();
        }
        if let Some(signal) = &mut self.0
            && signal.recv().await.is_some()
        {
            return;
        }
        std::future::pending::<()>().await;
    }
}

/// The request `args` asks for.
fn start_command(args: &ProbeArgs) -> CapacityCommand {
    let start = if args.when_idle {
        CapacityStart::Idle
    } else if args.at_request_boundary {
        CapacityStart::RequestBoundary
    } else {
        CapacityStart::TurnBoundary
    };
    match &args.apply {
        Some(run_id) => CapacityCommand::Apply(CapacityApplyRequest {
            run_id: run_id.clone(),
            start,
            wait_seconds: args.wait,
        }),
        None if args.full_context => CapacityCommand::FullContext {
            start,
            wait_seconds: args.wait,
        },
        None if args.overlap => CapacityCommand::Overlap {
            start,
            wait_seconds: args.wait,
        },
        None => CapacityCommand::Start(CapacityProbeRequest {
            scope: if args.context_only {
                CapacityScope::ContextOnly
            } else {
                CapacityScope::Full
            },
            start,
            dry_run: args.dry_run,
            wait_seconds: args.wait,
            include_offload: args.include_offload,
            allow_partial_offload: args.allow_partial_offload,
            full_context: false,
            trigger: if args.setup {
                CapacityTrigger::Setup
            } else {
                CapacityTrigger::Explicit
            },
        }),
    }
}

/// A run that has not ended, in a phase this client knows. A phase from a
/// later daemon may be an end, so it is not followed.
fn active(run: &CapacityRun) -> bool {
    !run.phase.is_finished() && run.phase != CapacityPhase::Unknown
}

/// The exit status of a command Ctrl-C ended.
const INTERRUPTED: i32 = 130;

/// The exit status of a follower that a second interrupt stopped, as for
/// any command Ctrl-C ends.
const STOPPED_FOLLOWING: i32 = INTERRUPTED;

/// The status poll is not a lease. A later Ctrl-C must refer to the
/// exact probe that the user saw, even when another run has since started.
async fn cancel_observed(client: &mut impl CapacityClient, run_id: &str) -> Result<CapacityStatus> {
    let status = client
        .request(CapacityCommand::CancelObserved {
            run_id: run_id.to_owned(),
        })
        .await?;
    if status.run.as_ref().is_none_or(|run| run.run_id != run_id) {
        return Err("Cancellation could not be confirmed. Check `quip probe --status`.".into());
    }
    Ok(status)
}

/// Start, apply or cancel what `args` asks for and follow the run until it
/// ends, cancelling it at the first interrupt and no longer following it at
/// the second. Returns the final status, or `None` when `--cancel` found
/// nothing running. A run in a phase this client does not know ends the
/// following, since it may already have ended.
pub(crate) async fn follow_command(
    client: &mut impl CapacityClient,
    args: &ProbeArgs,
    output: &mut Output,
    clock: impl Clock,
    interrupts: impl Interrupts,
) -> Result<Option<CapacityStatus>> {
    output.dry_run = args.dry_run;
    output.full_context = args.full_context;
    output.overlap = args.overlap;
    let current = client.request(CapacityCommand::Status).await?;
    let running = current
        .run
        .as_ref()
        .filter(|run| active(run) || (args.cancel && run.phase == CapacityPhase::Unknown))
        .cloned();
    let (run_id, before) = if args.cancel {
        let Some(run) = running else {
            output.line("No probe is running.")?;
            output.status(&current)?;
            return Ok(None);
        };
        let status = cancel_observed(client, &run.run_id).await?;
        output.line(&format!("Cancelling probe run {}.", run.run_id))?;
        output.event(&status, clock.now())?;
        (run.run_id, current.current)
    } else if let Some(run) = running {
        join(output, args, &current, &run, clock.now())?;
        (run.run_id, current.current)
    } else {
        match client.request(start_command(args)).await {
            Ok(status) => {
                let run = status
                    .run
                    .clone()
                    .ok_or("the daemon started no probe run")?;
                output.started(&status)?;
                output.event(&status, clock.now())?;
                (run.run_id, status.current)
            }
            // Another client's probe started after the status above.
            Err(error) if refused_as_busy(error.as_ref()) => {
                let current = client.request(CapacityCommand::Status).await?;
                let Some(run) = current.run.clone().filter(active) else {
                    return Err(error);
                };
                join(output, args, &current, &run, clock.now())?;
                (run.run_id, current.current)
            }
            Err(error) => return Err(error),
        }
    };
    follow_run(
        client,
        output,
        clock,
        interrupts,
        run_id,
        before,
        args.cancel,
    )
    .await
    .map(Some)
}

/// Both a probe and a plan change can be interrupted. Only the run ID the
/// daemon acknowledged may receive that interrupt or supply the outcome.
async fn follow_run(
    client: &mut impl CapacityClient,
    output: &mut Output,
    mut clock: impl Clock,
    mut interrupts: impl Interrupts,
    run_id: String,
    before: Option<CapacitySummary>,
    mut cancelled: bool,
) -> Result<CapacityStatus> {
    loop {
        tokio::select! {
            biased;
            () = interrupts.next() => {
                if cancelled {
                    output.stop_following()?;
                    return Err(ProbeExit(STOPPED_FOLLOWING).into());
                }
                cancelled = true;
                output.line(if output.changing_plan.is_some() {
                    "Requesting cancellation of the plan change. Press Ctrl-C again to stop waiting."
                } else {
                    "Cancelling the probe; production comes back with its limits. Press Ctrl-C \
                     again to stop waiting."
                })?;
                output.wait_for_update(cancel_observed(client, &run_id), &mut clock).await?;
            }
            () = clock.sleep(POLL) => {}
        }
        let status = output
            .wait_for_update(client.request(CapacityCommand::Status), &mut clock)
            .await?;
        let Some(run) = status.run.as_ref() else {
            return Err("the daemon no longer reports the probe run".into());
        };
        if run.run_id != run_id {
            return Err(format!(
                "probe run {run_id} ended and run {} started; see `quip probe --status`",
                run.run_id
            )
            .into());
        }
        output.event(&status, clock.now())?;
        if run.phase.is_finished() || run.phase == CapacityPhase::Unknown {
            output.finished(&status, before.as_ref())?;
            return Ok(status);
        }
    }
}

/// Follow `run`, which another client started, when it does what `args`
/// asks. A request it would not carry out, such as installing a candidate
/// or keeping a dry run, is refused with [`BUSY_WITH_ANOTHER_PROBE`] rather
/// than ending with that run's outcome.
fn join(
    output: &mut Output,
    args: &ProbeArgs,
    current: &CapacityStatus,
    run: &CapacityRun,
    now: Duration,
) -> Result<()> {
    let Some(flag) = specific_request(args) else {
        output.line(&format!(
            "A probe is already running (run {}); showing its progress.",
            run.run_id
        ))?;
        output.event(current, now)?;
        return Ok(());
    };
    output.line(&format!(
        "A probe is already running (run {}), and it does not do what {flag} asks, so nothing \
         started. Wait for it to end, or cancel it with `quip probe --cancel`, then run this \
         again.",
        run.run_id
    ))?;
    output.status(current)?;
    Err(ProbeExit(BUSY_WITH_ANOTHER_PROBE).into())
}

/// The flag of `args` that a running probe started with the defaults
/// would not honor, if any. Start policies and `--wait` only shape how a
/// run starts, so following a running one honors them.
fn specific_request(args: &ProbeArgs) -> Option<&'static str> {
    if args.apply.is_some() {
        Some("`--apply`")
    } else if args.full_context {
        Some("`--full-context`")
    } else if args.overlap {
        Some("`--overlap`")
    } else if args.dry_run {
        Some("`--dry-run`")
    } else if args.context_only {
        Some("`--context-only`")
    } else if args.include_offload {
        Some("`--include-offload`")
    } else if args.allow_partial_offload {
        Some("`--allow-partial-offload`")
    } else {
        None
    }
}

pub(crate) struct Output {
    mode: Mode,
    writer: Box<dyn Write + Send>,
    /// The last status shown to the user and when it arrived.
    last: Option<(CapacityRun, Duration)>,
    notices: HashSet<String>,
    /// The JSON of the last event written.
    last_event: Option<String>,
    spinner: Option<indicatif::ProgressBar>,
    /// Draw the terminal spinner on standard error.
    draw_spinner: bool,
    /// The client verifies the trial report before announcing success.
    full_context: bool,
    /// Only the overlap diagnostic can satisfy this request.
    overlap: bool,
    /// The run keeps a candidate for `--apply`.
    dry_run: bool,
    /// `capacity use` shares the probe's progress protocol without measuring.
    changing_plan: Option<plans::Plan>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Json,
    Lines,
    Terminal,
}

/// Changing estimates and counters do not start another step.
fn step_key(run: &CapacityRun) -> (CapacityPhase, u32, &str) {
    match &run.progress {
        Some(progress) => (run.phase, progress.step, &progress.detail),
        None => (run.phase, 0, ""),
    }
}

impl Output {
    fn finish_full_context(
        &mut self,
        report: &quip_runtime::capacity::CapacityProbeReport,
    ) -> Result<()> {
        check_full_context(report)?;
        self.line("The 1,048,576-token recall check passed with 32,768 tokens reserved for the reply. The applied context is unchanged.")?;
        if let Some(step) = report.steps.last()
            && let (Some(usage), Some(ms)) = (&step.full_context, step.first_token_ms)
        {
            self.line(&format!(
                "The first token took {} for {} input tokens during the recall check.",
                clock(ms / 1_000),
                grouped(usage.backend_input)
            ))?;
        }
        self.line("For a 1M chat, open /model, select Context and press End then Enter. Other requests may queue.")?;
        Ok(())
    }

    fn new(json: bool, terminal: bool) -> Self {
        let mode = if json {
            Mode::Json
        } else if terminal {
            Mode::Terminal
        } else {
            Mode::Lines
        };
        Self {
            draw_spinner: true,
            ..Self::to(mode, Box::new(io::stdout()))
        }
    }

    /// Output to `writer` alone: a terminal-mode spinner is not drawn.
    fn to(mode: Mode, writer: Box<dyn Write + Send>) -> Self {
        Self {
            mode,
            writer,
            last: None,
            notices: HashSet::new(),
            last_event: None,
            spinner: None,
            draw_spinner: false,
            dry_run: false,
            full_context: false,
            overlap: false,
            changing_plan: None,
        }
    }

    /// A message for people; JSON output leaves it out.
    fn line(&mut self, text: &str) -> io::Result<()> {
        match self.mode {
            Mode::Json => Ok(()),
            Mode::Lines if self.changing_plan.is_some() => {
                writeln!(self.writer, "capacity: {text}")
            }
            Mode::Lines => writeln!(self.writer, "probe: {text}"),
            Mode::Terminal => match &self.spinner {
                // The line goes above the spinner, which is redrawn below it.
                Some(spinner) => spinner.suspend(|| writeln!(self.writer, "{text}")),
                None => writeln!(self.writer, "{text}"),
            },
        }
    }

    /// A line of the command that runs the probe, such as setup's, which
    /// `probe:` lines would misattribute; JSON output leaves it out.
    fn plain(&mut self, text: &str) -> io::Result<()> {
        match (self.mode, &self.spinner) {
            (Mode::Json, _) => Ok(()),
            (_, Some(spinner)) => spinner.suspend(|| writeln!(self.writer, "{text}")),
            (_, None) => writeln!(self.writer, "{text}"),
        }
    }

    /// The final status line of `--status` and `--json`.
    fn status(&mut self, status: &CapacityStatus) -> io::Result<()> {
        match self.mode {
            Mode::Json => writeln!(self.writer, "{}", serde_json::to_string(status)?),
            _ => {
                let mut text = match &status.current {
                    Some(current) => format!("Capacity: {}", summary_text(current)),
                    None => "Capacity: no daemon-owned inference engine".into(),
                };
                match &status.run {
                    Some(run) if active(run) => {
                        text.push_str(&format!(
                            "\nProbe run {}: {}",
                            run.run_id,
                            crate::capacity_view::running(run)
                        ));
                    }
                    Some(run) => {
                        text.push_str(&format!("\nLast probe run {}: ", run.run_id));
                        if let Some(result) = run.overlap_result() {
                            text.push_str(result);
                        } else {
                            text.push_str(phase_label(run.phase));
                            if let Some(detail) = &run.detail {
                                text.push_str(&format!(", {detail}"));
                            }
                        }
                    }
                    None => text.push_str("\nNo probe has run."),
                }
                writeln!(self.writer, "{text}")
            }
        }
    }

    fn started(&mut self, status: &CapacityStatus) -> io::Result<()> {
        let Some(run) = &status.run else {
            return Ok(());
        };
        if self.overlap {
            return self.line(&format!(
                "Checking two simultaneous 32,768-token slots (run {}). The model stops during \
                 the check. The diagnostic does not set new limits or create a capacity report.",
                run.run_id
            ));
        }
        let keeps = status
            .current
            .as_ref()
            .map(|current| {
                format!(
                    "; Ctrl-C keeps the current {}-token limit",
                    grouped(current.context_tokens)
                )
            })
            .unwrap_or_default();
        self.line(&format!(
            "Probing model capacity (run {}). The model stops while it is measured{keeps}.",
            run.run_id
        ))
    }

    /// A delayed response must not leave a stale estimate on the spinning
    /// line. Keep the original request in flight while redrawing it.
    async fn wait_for_update(
        &mut self,
        response: impl Future<Output = Result<CapacityStatus>>,
        clock: &mut impl Clock,
    ) -> Result<CapacityStatus> {
        let (Some(spinner), Some((run, at))) = (&self.spinner, &self.last) else {
            return response.await;
        };
        if run.phase != CapacityPhase::Measuring {
            return response.await;
        }
        tokio::pin!(response);
        for second in 1..=quip_tui::PROBE_QUIET_SECONDS {
            let delay = Duration::from_secs(second).saturating_sub(clock.now().saturating_sub(*at));
            tokio::select! {
                biased;
                result = &mut response => return result,
                () = clock.sleep(delay) => {}
            }
            let age = clock.now().saturating_sub(*at).as_secs();
            spinner.set_message(step_text(run, age));
            if age >= quip_tui::PROBE_QUIET_SECONDS {
                break;
            }
        }
        response.await
    }

    /// One poll's status: a JSON line when it changed, a `probe:` line when
    /// the step changed or [`LINE_INTERVAL`] passed, or the spinner.
    fn event(&mut self, status: &CapacityStatus, now: Duration) -> io::Result<()> {
        let Some(run) = &status.run else {
            return Ok(());
        };
        if self.mode == Mode::Json {
            let mut run = run.clone();
            // Only the run's content, not the time of the poll, makes an
            // event.
            run.updated_at = 0;
            let key = serde_json::to_string(&run)?;
            if self.last_event.as_ref() != Some(&key) {
                let line = serde_json::json!({"event": "run", "run": status.run});
                writeln!(self.writer, "{line}")?;
                self.last_event = Some(key);
            }
            return Ok(());
        }
        let key = step_key(run);
        // Finish the old spinner line before announcing the next attempt.
        // A new notice can mark a retry at the same size and step.
        let notice = run
            .progress
            .as_ref()
            .and_then(|p| p.notice.as_deref())
            .filter(|text| self.notices.insert((*text).to_owned()));
        if self.spinner.is_some()
            && !run.phase.is_finished()
            && let Some(previous) = self.last.as_ref().map(|(last, _)| step_key(last))
            && (previous != key || notice.is_some())
            && !previous.2.is_empty()
        {
            self.line(&format!("  {}", previous.2))?;
        }
        if let Some(text) = notice {
            self.line(text)?;
        }
        if run.phase.is_finished() {
            return Ok(());
        }
        if self.mode == Mode::Terminal {
            // A follower may join an existing probe without starting it.
            let spinner = self.spinner.get_or_insert_with(|| {
                let spinner = indicatif::ProgressBar::new_spinner();
                spinner.set_draw_target(if self.draw_spinner {
                    indicatif::ProgressDrawTarget::stderr_with_hz(8)
                } else {
                    indicatif::ProgressDrawTarget::hidden()
                });
                if self.draw_spinner {
                    spinner.enable_steady_tick(Duration::from_millis(120));
                }
                spinner
            });
            spinner.set_message(step_text(run, 0));
            self.last = Some((run.clone(), now));
            return Ok(());
        }
        let due = match &self.last {
            None => true,
            Some((last, at)) => {
                step_key(last) != key
                    || notice.is_some()
                    // A long prefill can outlast the initial estimate.
                    // Continue to show activity after the ETA disappears.
                    || ((run.phase == CapacityPhase::Measuring
                        || run.progress.as_ref().is_some_and(|p| p.eta_seconds.is_some()))
                        && now.saturating_sub(*at) >= LINE_INTERVAL)
            }
        };
        if due {
            self.line(&step_text(run, 0))?;
            self.last = Some((run.clone(), now));
        }
        Ok(())
    }

    /// A second interrupt: the follower leaves while the daemon still
    /// cancels the run.
    fn stop_following(&mut self) -> io::Result<()> {
        if let Some(spinner) = self.spinner.take() {
            spinner.finish_and_clear();
        }
        if self.changing_plan.is_some() {
            return self.line("Stopped waiting. Check the result with `quip probe --status`.");
        }
        self.line(
            "Stopped waiting; the daemon still cancels the probe and brings production back. \
             Run `quip probe --status` to see how it ends.",
        )
    }

    /// The run's end: before and after, or why nothing changed.
    fn finished(
        &mut self,
        status: &CapacityStatus,
        before: Option<&CapacitySummary>,
    ) -> io::Result<()> {
        if let Some(spinner) = self.spinner.take() {
            spinner.finish_and_clear();
        }
        if self.mode == Mode::Json {
            self.status(status)?;
        }
        let Some(run) = &status.run else {
            return Ok(());
        };
        let overlap = run.overlap_result();
        if self.overlap
            && matches!(run.phase, CapacityPhase::Applied | CapacityPhase::Proposed)
            && overlap.is_none()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "The daemon returned no overlap diagnostic result. Check `quip probe --status`.",
            ));
        }
        if self.mode == Mode::Json {
            return Ok(());
        }
        let detail = run.detail.as_deref().unwrap_or("no detail");
        if let Some(plan) = self.changing_plan {
            if run.phase != CapacityPhase::Applied {
                return self.line(&format!("Plan change {}. {detail}", phase_label(run.phase)));
            }
            return self.line(&if run.applies_at_next_start {
                format!("Saved {plan}. It applies at the next `quip engine start`.")
            } else {
                format!("Applied {plan}.")
            });
        }
        if let Some(result) = overlap {
            return self.line(result);
        }
        let before = run.before.as_ref().or(before);
        match run.phase {
            CapacityPhase::Applied => {
                let after = run.after.as_ref().or(status.current.as_ref());
                if let Some(after) = after {
                    let was = before
                        .map(|before| {
                            format!(
                                "; was {} ({})",
                                grouped(before.context_tokens),
                                before.reason
                            )
                        })
                        .unwrap_or_default();
                    self.line(&format!(
                        "Context ceiling: {} tokens ({}){was}.",
                        grouped(after.context_tokens),
                        after.reason
                    ))?;
                    self.line(&format!("Instances: {}.", after.instances))?;
                } else {
                    self.line(&format!("Applied: {detail}."))?;
                }
                if run.applies_at_next_start {
                    self.line("It applies at the next `quip engine start`.")?;
                }
            }
            CapacityPhase::Proposed if self.full_context => {}
            CapacityPhase::Proposed if self.dry_run => {
                self.line(&format!("Dry run {}: {detail}.", run.run_id))?;
                self.line(&format!(
                    "Apply it within 7 days with `quip probe --apply {}`.",
                    run.run_id
                ))?;
            }
            CapacityPhase::Proposed => {
                self.line(&format!("Nothing applied: {detail}."))?;
            }
            CapacityPhase::Deferred => {
                let why = run
                    .deferred
                    .as_deref()
                    .map(|reason| format!(" ({})", reason.replace('_', " ")))
                    .unwrap_or_default();
                if self.overlap {
                    self.line(&format!(
                        "The overlap diagnostic was deferred{why}. {detail}. Try `quip probe --overlap` again later."
                    ))?;
                } else {
                    self.line(&format!(
                        "The probe was deferred{why}: {detail}. Nothing changed. Retry the same check later."
                    ))?;
                }
            }
            CapacityPhase::Cancelled => {
                self.line(&format!("The probe was cancelled: {detail}."))?;
            }
            CapacityPhase::Unknown => {
                self.line(&format!(
                    "Probe run {} is in a phase this quip does not know, from a newer daemon, so \
                     it cannot follow the run; it may have ended. Run `quip probe --status` with \
                     the quip that matches the daemon.",
                    run.run_id
                ))?;
            }
            phase => {
                self.line(&format!("The probe {}: {detail}.", phase_label(phase)))?;
            }
        }
        Ok(())
    }
}

fn summary_text(summary: &CapacitySummary) -> String {
    format!(
        "{} tokens ({}) · {} instance{}",
        grouped(summary.context_tokens),
        summary.reason,
        summary.instances,
        if summary.instances == 1 { "" } else { "s" }
    )
}

fn confirm(question: &str) -> io::Result<bool> {
    confirm_with(question, false, io::stdin().lock(), io::stderr().lock())
}

fn confirm_with(
    question: &str,
    default_yes: bool,
    mut input: impl io::BufRead,
    mut output: impl Write,
) -> io::Result<bool> {
    let choice = if default_yes { "[Y/n]" } else { "[y/N]" };
    write!(output, "{question} {choice} ")?;
    output.flush()?;
    let mut answer = String::new();
    if input.read_line(&mut answer)? == 0 {
        return Ok(false);
    }
    Ok((default_yes && matches!(answer.as_str(), "\n" | "\r\n"))
        || answer.trim().eq_ignore_ascii_case("yes")
        || answer.trim().eq_ignore_ascii_case("y"))
}

#[test]
fn default_yes_requires_an_answer_or_an_explicit_enter() {
    for (answer, yes) in [
        ("", false),
        ("\n", true),
        ("\r\n", true),
        ("y\n", true),
        ("YES\n", true),
        ("n\n", false),
        ("no\n", false),
        ("maybe\n", false),
    ] {
        let mut output = Vec::new();
        assert_eq!(
            confirm_with("Install?", true, answer.as_bytes(), &mut output).unwrap(),
            yes
        );
        assert_eq!(output, b"Install? [Y/n] ");
    }
    assert!(!confirm_with("Unpin?", false, &b"\n"[..], io::sink()).unwrap());
}

/// [`confirm`] on a thread of its own, so an interrupt can stop the wait
/// for the answer. That thread is not joined: after an interrupt it waits
/// for a line on standard input until the process exits.
fn confirm_aside(question: &str) -> impl Future<Output = io::Result<bool>> + Send + use<> {
    confirm_background(question, false)
}

pub(crate) fn confirm_background(
    question: &str,
    default_yes: bool,
) -> impl Future<Output = io::Result<bool>> + Send + use<> {
    let question = question.to_owned();
    let (answer, answered) = tokio::sync::oneshot::channel();
    let asked = std::thread::Builder::new()
        .name("quip-confirm".into())
        .spawn(move || {
            let _ = answer.send(confirm_with(
                &question,
                default_yes,
                io::stdin().lock(),
                io::stderr(),
            ));
        });
    async move {
        asked?;
        answered
            .await
            .unwrap_or_else(|_| Err(io::Error::other("the question was not answered")))
    }
}

/// Ask `question` with `ask` unless an interrupt comes first: the answer,
/// or `None` after an interrupt, which a caller takes as a no.
pub(crate) async fn ask_unless_interrupted<F>(
    ask: impl FnOnce(&str) -> F,
    question: &str,
    interrupts: &mut impl Interrupts,
) -> io::Result<Option<bool>>
where
    F: Future<Output = io::Result<bool>>,
{
    tokio::select! {
        biased;
        () = interrupts.next() => Ok(None),
        answer = ask(question) => answer.map(Some),
    }
}

/// [`confirm`] at this terminal unless an interrupt comes first, which ends
/// the question's line and answers no.
async fn confirm_unless_interrupted(
    question: &str,
    interrupts: &mut impl Interrupts,
) -> io::Result<bool> {
    match ask_unless_interrupted(confirm_aside, question, interrupts).await? {
        Some(answer) => Ok(answer),
        None => {
            eprintln!();
            Ok(false)
        }
    }
}

/// The command that removes historical pins, as advice. Without a terminal
/// `--unpin` changes nothing unless `--yes` gives consent, so both forms are
/// named there.
fn unpin_command(terminal: bool) -> &'static str {
    if terminal {
        "`quip probe --unpin`"
    } else {
        "`quip probe --unpin` at a terminal, or `quip probe --unpin --yes`,"
    }
}

/// A pin an earlier setup wrote, which `--unpin` removes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HistoricalPin {
    /// The line as `settings.toml` holds it, such as `context_tokens = 32768`.
    pub(crate) line: String,
    pub(crate) why: &'static str,
}

/// The pins in `settings` that earlier setups wrote: llama.cpp's
/// `context_tokens` of 8,192 or 32,768, or one equal to the matching
/// measurement, and a Mac's `instances = 1`, which earlier releases always
/// saved. Values a person typed look the same, so the command names each.
pub(crate) fn historical_pins(settings: &Settings, lookup: &ReceiptLookup) -> Vec<HistoricalPin> {
    let measured = match lookup {
        ReceiptLookup::Matched(receipt) => Some(receipt.context_tokens),
        _ => None,
    };
    let mut pins = Vec::new();
    match &settings.execution {
        quip_runtime::ExecutionSettings::ManagedLlamaCpp(managed) => {
            if let Some(tokens) = managed.context_tokens {
                let tokens = u64::from(tokens);
                if tokens == 8_192 || tokens == 32_768 {
                    pins.push(HistoricalPin {
                        line: format!("context_tokens = {tokens}"),
                        why: "an earlier setup's default",
                    });
                } else if Some(tokens) == measured {
                    pins.push(HistoricalPin {
                        line: format!("context_tokens = {tokens}"),
                        why: "equal to the measurement",
                    });
                }
            }
        }
        quip_runtime::ExecutionSettings::ManagedOmlx(managed)
            if managed.instances.is_some_and(|count| count.get() == 1) =>
        {
            pins.push(HistoricalPin {
                line: "instances = 1".into(),
                why: "earlier releases always saved it",
            });
        }
        _ => {}
    }
    pins
}

/// `settings` without the pins [`historical_pins`] names.
pub(crate) fn without_historical_pins(settings: &Settings, lookup: &ReceiptLookup) -> Settings {
    let pins = historical_pins(settings, lookup);
    let mut settings = settings.clone();
    for pin in &pins {
        match &mut settings.execution {
            quip_runtime::ExecutionSettings::ManagedLlamaCpp(managed)
                if pin.line.starts_with("context_tokens") =>
            {
                managed.context_tokens = None;
            }
            quip_runtime::ExecutionSettings::ManagedOmlx(managed)
                if pin.line.starts_with("instances") =>
            {
                managed.instances = None;
            }
            _ => {}
        }
    }
    settings
}

/// How long `--unpin` retries a busy daemon without `--wait`, as long as a
/// probe waits for running work.
const UNPIN_WAIT_SECONDS: u64 = 10 * 60;
/// The first retry of a busy daemon; each later one waits twice as long, up
/// to [`UNPIN_RETRY_MAX`].
const UNPIN_RETRY: Duration = Duration::from_secs(2);
const UNPIN_RETRY_MAX: Duration = Duration::from_secs(30);

/// Where the settings without the pins went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Removed {
    /// The service daemon restarted with them.
    Daemon,
    /// No service daemon runs, so only the file changed.
    File,
}

/// Why the settings without the pins did not apply.
pub(crate) enum RemovalError {
    /// The daemon refused to stop for running work and kept everything, so
    /// the same request can be retried.
    Busy(String),
    Failed(Box<dyn std::error::Error>),
}

/// Applies settings without the pins, as `--unpin` does.
pub(crate) trait PinRemoval {
    /// Apply `desired` over the settings stamped `stamp`.
    fn apply(
        &mut self,
        stamp: &SettingsStamp,
        desired: Settings,
    ) -> impl Future<Output = std::result::Result<Removed, RemovalError>>;
}

/// The settings transaction: `ServiceManager::activate_settings` against
/// the running service daemon, which drains, restarts and rolls back on
/// failure, or the file alone when no service daemon runs.
pub(crate) struct SettingsTransaction(pub(crate) RuntimePaths);

impl PinRemoval for SettingsTransaction {
    async fn apply(
        &mut self,
        stamp: &SettingsStamp,
        desired: Settings,
    ) -> std::result::Result<Removed, RemovalError> {
        match activate_without_pins(&self.0, stamp, desired).await {
            Ok(removed) => Ok(removed),
            Err(error) => match error.downcast::<ServiceError>() {
                Ok(error) => match *error {
                    ServiceError::Busy(why) => Err(RemovalError::Busy(why)),
                    error => Err(RemovalError::Failed(error.into())),
                },
                Err(error) => Err(RemovalError::Failed(error)),
            },
        }
    }
}

async fn activate_without_pins(
    paths: &RuntimePaths,
    stamp: &SettingsStamp,
    desired: Settings,
) -> Result<Removed> {
    let mut client = Client::connect(paths).await.ok();
    let daemon = match &mut client {
        Some(client) => quip_runtime::lifecycle_status(client).await.ok(),
        None => None,
    };
    let Some(status) = daemon.filter(|status| status.identity.service_id.is_some()) else {
        SettingsStore::open(&paths.config)?.update(stamp, desired)?;
        return Ok(Removed::File);
    };
    // The transaction's stop would cancel a running probe, including one
    // that waits for the same work that keeps the daemon busy, so wait for
    // it as for that work. One that starts after this check is cancelled.
    if let Some(client) = client
        && let Some(run) = running_probe(DaemonCapacity(client)).await
    {
        return Err(ServiceError::Busy(format!(
            "capacity probe run {} is {}",
            run.run_id,
            phase_label(run.phase)
        ))
        .into());
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or("HOME is unset; a user service needs its home directory")?;
    let spec =
        ServiceSpec::for_current_user(paths.clone(), status.identity.executable.clone(), home)?;
    let manager = ServiceManager::new(spec, Arc::new(SystemCommandRunner))?;
    manager
        .activate_settings(stamp, desired, &status.identity)
        .await?;
    Ok(Removed::Daemon)
}

/// The probe run `client`'s daemon is running, if any. A daemon that cannot
/// say runs none this client knows of.
async fn running_probe(mut client: impl CapacityClient) -> Option<CapacityRun> {
    let status = client.request(CapacityCommand::Status).await.ok()?;
    status.run.filter(active)
}

/// Whether `--unpin` may remove the pins it names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Consent {
    /// `--yes`, or a person already said yes.
    Given,
    /// Ask at the terminal.
    Ask,
    /// Neither a terminal nor `--yes`: name the pins and the command only.
    Absent,
}

/// `--unpin`: remove historical pins through the settings transaction, so
/// a running service daemon applies them without a restart. A busy daemon
/// is retried with backoff for `--wait`, until an interrupt.
async fn unpin(
    paths: &RuntimePaths,
    args: &ProbeArgs,
    interrupts: &mut impl Interrupts,
) -> Result<()> {
    let terminal = io::stdin().is_terminal() && io::stderr().is_terminal();
    let consent = if args.yes {
        Consent::Given
    } else if terminal {
        Consent::Ask
    } else {
        Consent::Absent
    };
    remove_pins(
        paths,
        &mut io::stdout(),
        consent,
        &mut |question: &str| confirm(question),
        &mut SettingsTransaction(paths.clone()),
        &mut SystemClock,
        Duration::from_secs(args.wait.unwrap_or(UNPIN_WAIT_SECONDS)),
        interrupts,
    )
    .await
}

/// Name the pins earlier setups wrote in the settings at `paths` and, with
/// `consent`, apply the settings without them through `removal`, retrying
/// a busy daemon until `wait` passes or an interrupt. Without consent
/// nothing changes.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn remove_pins(
    paths: &RuntimePaths,
    out: &mut dyn Write,
    consent: Consent,
    ask: &mut dyn FnMut(&str) -> io::Result<bool>,
    removal: &mut impl PinRemoval,
    clock: &mut impl Clock,
    wait: Duration,
    interrupts: &mut impl Interrupts,
) -> Result<()> {
    let store = SettingsStore::open(&paths.config)?;
    let snapshot = store.load()?;
    let lookup = CapacityTarget::for_installation(&snapshot.settings, paths)
        .map_or(ReceiptLookup::Missing, |target| target.lookup(&paths.state));
    let pins = historical_pins(&snapshot.settings, &lookup);
    if pins.is_empty() {
        writeln!(out, "No pins from earlier setups to remove.")?;
        return Ok(());
    }
    writeln!(out, "Removes from settings.toml:")?;
    for pin in &pins {
        writeln!(out, "  {} ({})", pin.line, pin.why)?;
    }
    match consent {
        Consent::Given => {}
        Consent::Ask => {
            if !ask("Remove them?")? {
                writeln!(out, "Nothing changed.")?;
                return Ok(());
            }
        }
        Consent::Absent => {
            writeln!(
                out,
                "Nothing changed. Run `quip probe --unpin --yes` to remove them without a \
                 terminal."
            )?;
            return Ok(());
        }
    }
    apply_without_pins(&snapshot, &lookup, out, removal, clock, wait, interrupts).await
}

/// Apply `snapshot`'s settings without its historical pins through
/// `removal`, retrying a busy daemon with backoff until `wait` passes. A
/// daemon still busy then leaves everything as it was, and the error
/// carries the deferred exit status. An interrupt while it waits to retry
/// stops it with nothing changed; one during an attempt stops it after
/// that attempt, which is not cut short.
pub(crate) async fn apply_without_pins(
    snapshot: &SettingsSnapshot,
    lookup: &ReceiptLookup,
    out: &mut dyn Write,
    removal: &mut impl PinRemoval,
    clock: &mut impl Clock,
    wait: Duration,
    interrupts: &mut impl Interrupts,
) -> Result<()> {
    let desired = without_historical_pins(&snapshot.settings, lookup);
    let deadline = clock.now().saturating_add(wait);
    let mut retry = UNPIN_RETRY;
    let mut told = false;
    let removed = loop {
        match removal.apply(&snapshot.stamp, desired.clone()).await {
            Ok(removed) => break removed,
            Err(RemovalError::Failed(error)) => return Err(error),
            Err(RemovalError::Busy(why)) => {
                let now = clock.now();
                if now >= deadline {
                    writeln!(
                        out,
                        "The daemon stayed busy ({why}), so nothing changed. Run `quip probe \
                         --unpin --yes` again once the current work finishes, or pass a longer \
                         --wait."
                    )?;
                    return Err(ProbeExit(BUSY_WITH_ANOTHER_PROBE).into());
                }
                if !told {
                    writeln!(
                        out,
                        "The daemon is busy ({why}); retrying until it is idle, for up to {}.",
                        clock_text(wait)
                    )?;
                    told = true;
                }
                tokio::select! {
                    biased;
                    () = interrupts.next() => {
                        writeln!(
                            out,
                            "Stopped waiting for the daemon, so nothing changed. Run `quip probe \
                             --unpin` again once the current work finishes."
                        )?;
                        return Err(ProbeExit(INTERRUPTED).into());
                    }
                    () = clock.sleep(retry.min(deadline - now)) => {}
                }
                retry = (retry * 2).min(UNPIN_RETRY_MAX);
            }
        }
    };
    match removed {
        Removed::Daemon => writeln!(
            out,
            "Removed. The daemon applied the settings; run `quip probe` to measure."
        )?,
        Removed::File => writeln!(out, "Removed. The settings apply when the daemon starts.")?,
    }
    Ok(())
}

/// `10m`, `90s` or `1h`, as `--wait` takes it.
fn clock_text(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds.is_multiple_of(3600) {
        format!("{}h", seconds / 3600)
    } else if seconds.is_multiple_of(60) {
        format!("{}m", seconds / 60)
    } else {
        format!("{seconds}s")
    }
}

mod setup;
pub(crate) use setup::{SetupProbe, after_setup};

#[cfg(test)]
mod tests;
