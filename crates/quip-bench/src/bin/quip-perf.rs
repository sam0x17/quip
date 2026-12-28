//! `quip-perf`, Quip's performance harness (performance design 4.2, 4.13).
//!
//! `smoke` and `run` measure the terminal scenarios and `live` a real
//! engine's turns; `report`, `baseline` and `fixtures` render, accept and
//! prepare. The internal `__daemon`, `__alloc-probe` and `__pty-exec` are
//! processes the scenarios and tests start.

use quip_bench::{
    Error,
    alloc::{self, ProbeOptions, Scenario},
    daemon,
    fixtures::{FixtureCache, admission},
    guard::Guard,
    hostinfo,
    report::{
        self, BASELINE_DIRECTORY, Mode, Report, Status,
        baseline::{self, BASELINE_SCHEMA, Baseline},
        criterion,
        redact::Redactor,
    },
    scenarios::{
        self, Auth, Plan, RunOptions,
        live::{self, LiveEngine, LiveOptions},
    },
    stats::RegressionStatus,
    synth::{DEFAULT_SEED, Profile},
};
use quip_test_support::pty::Replies;
use std::{
    alloc::System,
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::ExitCode,
    time::{Duration, Instant},
};

/// Counts every allocation, for `__alloc-probe` (performance design 4.8).
/// Without a limit it only adds a few atomic operations to each.
#[global_allocator]
static ALLOCATOR: cap::Cap<System> = cap::Cap::new(System, usize::MAX);

const USAGE: &str = "\
Usage: quip-perf <COMMAND> [OPTIONS]

Commands:
  smoke     Run CI's smoke scenarios against a quip binary (debug builds;
            only deterministic checks gate)
  run       Run the terminal scenarios of a mode (full: release builds on a
            qualified host, budgets and baselines gate)
  live      Time turns against a real engine on this machine through a
            recording proxy, backend apart from harness (reported only)
  report    Render a run's report, ingest criterion output, compare it with
            its baseline and publish it; or check published reports
  baseline  Accept a qualified full run as its hardware profile's baseline
  fixtures  Build or verify cached fixture stores
  help      Show this help, or a command's (`quip-perf help run`)

Options:
  -h, --help     Show help
  -V, --version  Show the version

See docs/performance/README.md for the budgets, methods and threshold policy.";

const SMOKE_USAGE: &str = "\
Usage: quip-perf smoke --quip-bin <PATH> [OPTIONS]

Runs CI's smoke scenarios (performance design 4.13) against <PATH>, a quip
binary built on its own (cargo build -p quip-cli --locked): attach on tail
(direct and regular mode), 50 idle and 20 streaming keystrokes, a 5 s idle
footprint sample, 3 wakes of a coordinated child by user mail, 20 streamed
glyphs, quip continue on a 20-session host without HOME and 3 picker opens
on a 200-session host. Every scenario runs the real daemon on a copy of a
synthetic fixture, against a fake model backend, and all but the mail wakes
under a 120x40 pseudo-terminal. Then a traced pass runs the daemon and a
terminal with QUIP_PERF_TRACE on tail and small: an attach, a 5 s idle
window, 20 keys, and on tail 20 more while a turn streams, whose daemon spans
give the timing breakdown. Timings and footprints are recorded, not gated;
predicate timeouts, terminals left changed, failed exits, turns that do not
complete, mail that does not wake its recipient, incomplete traces, frames
while idle, attach requests that grow with the history (B4i) and a turn
trace without every span kind fail their check. A quip binary that changes
during the run stops it with exit status 1 and a failed check.quip_binary.
Writes <OUT>/<report id>/ with report.json, report.md, per-sample files,
failing screens, the daemon's log and the trace files.

Options:
      --quip-bin <PATH>          The quip binary to measure
      --out <DIR>                Where the run directory goes [default:
                                 .local/perf in the checkout]
      --check                    Exit 1 when a check, budget or baseline fails
      --keep-screens             Save every sample's screen, not only failures
      --only <ID>[,<ID>...]      Run only these cases (an ID or its prefix,
                                 such as attach; trace for the traced pass)
      --profile-id <ID>          The hardware profile [default: suggested
                                 from the host]
      --terminal-replies <KIND>  How the terminal answers color queries:
                                 dark, light or none [default: dark]
      --fixture-cache <DIR>      The fixture cache root [default:
                                 .local/perf/fixtures in the checkout,
                                 otherwise ~/.cache/quip-perf]
      --seed <N>                 The generator seed [default: 1]
  -h, --help                     Show this help";

const RUN_USAGE: &str = "\
Usage: quip-perf run --mode <MODE> --quip-bin <PATH> [OPTIONS]

Runs the terminal scenarios of <MODE> against <PATH>. full measures every
attach (B1), keystroke (B2) and idle (B3) scenario on long, a 20-session host
and host-heavy, and the direct attach again on xl (B1-xl), with 40x12
variants, 30 mail wakes, 100 streamed glyphs and 30 attaches under polling
load on long. Those timings are informational. The allocation pass then
probes what a client allocates to attach and render on medium, long and xl
(B4, B4a, B4t), then a traced pass on medium, long and xl for frame times
(B2f), idle frames and attach requests (B4i), and on
long-active for the timing breakdown of a turn, with its residual and
request agreement; build quip with cargo build --release --locked -p
quip-cli.
A full run checks the host's qualification before and during each scenario
and compares the results with the profile's baseline. Either mode refuses
a quip binary that changes during the run: it stops before the next
scenario, fails check.quip_binary, disqualifies the run, writes the report
and exits 1. smoke is `quip-perf smoke`. Expect 25-45 minutes the first
time, while the fixtures are built.

Options:
      --mode <MODE>              full or smoke
      --quip-bin <PATH>          The quip binary to measure
      --out <DIR>                Where the run directory goes [default:
                                 .local/perf in the checkout]
      --check                    Exit 1 when a check, budget or baseline fails
      --keep-screens             Save every sample's screen, not only failures
      --only <ID>[,<ID>...]      Run only these cases (an ID or its prefix;
                                 alloc for the allocation pass, trace for
                                 the traced pass)
      --samples <N>              At most N samples and one warm-up per case,
                                 and N keys in the traced pass; a full run
                                 with fewer samples is unqualified
      --profile-id <ID>          The hardware profile [default: suggested
                                 from the host]
      --terminal-replies <KIND>  dark, light or none [default: dark]
      --fixture-cache <DIR>      The fixture cache root
      --seed <N>                 The generator seed [default: 1]
  -h, --help                     Show this help";

const LIVE_USAGE: &str = "\
Usage: quip-perf live --quip-bin <PATH> --upstream <URL> [OPTIONS]
       quip-perf live --quip-bin <PATH> --fake-engine [OPTIONS]

Times turns against a real engine (performance design 4.13). Puts a
recording proxy between <URL>, an OpenAI-compatible chat-completions
endpoint on a loopback host, and an isolated daemon of <PATH> (cargo build
--release --locked -p quip-cli). Reads the chat's effective context ceiling
from that daemon and has it count the context, with the engine's tokenizer
or its own estimate, while the proxy refuses completions. Builds active@N
at 0.9 of the ceiling, 2% below its compaction trigger, with the daemon's
count and every turn's prompt and answer below the trigger, or uses a new
chat with no history when none fits. Then runs one warm-up turn and the
measured turns of a one-sentence prompt with the daemon traced, and divides
each turn into backend, harness, queue, retry and tool time from the
proxy's timestamps and the daemon's spans. A measured turn whose time to first delta exceeds 5
times the median is a cold load: left out and counted. The engine is never
started, stopped or reconfigured; its version comes from its read-only
status endpoints. Nothing is gated or compared with a baseline. On Linux it
needs --allow-shared-host and runs at niceness 10, with the fixture within a
quarter of the available memory. Writes <OUT>/<report id>/ with
report.json, report.md, samples/live.jsonl, the daemons' logs and the trace.

Options:
      --quip-bin <PATH>           The quip binary to measure
      --upstream <URL>            The engine's chat-completions URL
      --upstream-tokenizer <URL>  The engine's tokenizer URL, so the daemon
                                  counts real tokens; pass it when the
                                  daemon can count with it
      --model <NAME>              The engine's model name [default: the
                                  daemon's]
      --context-tokens <N>        The engine's context window [default: the
                                  daemon's]
      --output-tokens <N>         The daemon's output limit [default: 4096]
      --auth-env <NAME>           Give the daemon the engine credential in
                                  this variable; the status queries send it
                                  too
      --auth-file <PATH>          Have the daemon read the credential here,
                                  a private file of this user; the status
                                  queries send it too
      --turns <N>                 Measured turns after the warm-up [default:
                                  5]
      --turn-timeout <SECONDS>    How long one turn may take [default: 1800]
      --allow-shared-host         Run on a shared Linux host, in a window
                                  coordinated with its other work
      --fake-engine               Put the harness's fake backend behind the
                                  proxy in place of an engine, to test the
                                  mode without a model
      --check                     Exit 1 when a check counts a problem
      --out <DIR>                 Where the run directory goes [default:
                                  .local/perf in the checkout]
      --profile-id <ID>           The hardware profile [default: suggested
                                  from the host]
      --fixture-cache <DIR>       The fixture cache root
      --seed <N>                  The generator seed [default: 1]
  -h, --help                      Show this help";

const PTY_EXEC_USAGE: &str = "\
Usage: quip-perf __pty-exec <PROGRAM> [ARGS...]

Internal: the scenarios start every quip under a pseudo-terminal through it.
Starts a new session, makes standard input (the terminal) the controlling
terminal, and replaces itself with PROGRAM.";

const REPORT_USAGE: &str = "\
Usage: quip-perf report [OPTIONS] <RUN>
       quip-perf report [OPTIONS] --publish <RUN> <DESTINATION>
       quip-perf report --check <PATH>...

Reads <RUN>/report.json or the given file, settles each result's status,
compares it with its hardware profile's baseline and redacts it. By default
it rewrites the input and its .md page. With --publish it only rewrites a
raw report.json. Sidecars and file symlinks serve as inputs only.
Publication writes <DESTINATION>/<date>-<profile-id>-<git short>.md and
its .json sidecar. Live runs add -live before both extensions. Publishing
refreshes the index in the README beside <DESTINATION>.

Options:
      --ingest-criterion <DIR>  Replace the microbenchmark results with
                                criterion's output in <DIR>
      --baselines <DIR>         Baselines to compare with [default:
                                docs/performance/baselines in the checkout]
      --keep-verdicts           Keep the recorded statuses and regressions
                                instead of settling and comparing again, to
                                rewrite a published report as this build
                                writes it
      --publish                 Publish the run into <DESTINATION>
      --replace                 Overwrite a different report with the same
                                publication filename
      --check                   Check published reports and baselines (files,
                                or directories searched for .json files) and
                                the README index; exit 1 on any problem
  -h, --help                    Show this help";

const BASELINE_USAGE: &str = "\
Usage: quip-perf baseline --accept <REPORT> [OPTIONS]

Writes <BASELINES>/<profile-id>.json from a report (a run directory, its
report.json or a published sidecar). Only a full run is accepted, and only a
qualified one unless --force. Commit the file in a reviewed change.

Options:
      --accept <REPORT>   The report to accept
      --baselines <DIR>   Where baselines live [default:
                          docs/performance/baselines in the checkout]
      --force             Accept an unqualified run, leave out results with no
                          finite value, or replace another host's baseline
  -h, --help              Show this help";

const FIXTURES_USAGE: &str = "\
Usage: quip-perf fixtures [OPTIONS] [PROFILE]...

Builds each profile's fixture store in the cache, or verifies the cached
one, and prints its key, size and location. Profiles: tail, tiny, small,
medium, long, long-active, xl, host-heavy, host@N and active@N [default: tiny
tail small].

Options:
      --fixture-cache <DIR>  The cache root [default: .local/perf/fixtures in
                             the checkout, otherwise ~/.cache/quip-perf]
      --seed <N>             The generator seed [default: 1]
      --context-tokens <N>   The context window that turn scenarios pass, which
                             the fixtures of tail, small, long, long-active
                             and active@N are admitted against [default:
                             1048576; active@N needs it]
      --rebuild              Build again even when a valid fixture exists
  -h, --help                 Show this help";

const DAEMON_USAGE: &str = "\
Usage: quip-perf __daemon --state-dir <DIR> --config-dir <DIR> [--until-stdin-closes]

Internal: scenarios start it. Serves the journal in the state directory with
no model endpoint, as `quip_runtime::serve` does, and prints \"ready\" once it
accepts clients. A fixture copy that no daemon has bound yet is bound first.
Directories of live installations are refused. Stops on SIGINT or SIGTERM.

Options:
      --state-dir <DIR>       The state directory, a fixture copy
      --config-dir <DIR>      The config directory
      --until-stdin-closes    Also stop when standard input closes
  -h, --help                  Show this help";

const ALLOC_PROBE_USAGE: &str = "\
Usage: quip-perf __alloc-probe <SCENARIO> --state-dir <DIR> --config-dir <DIR> --session <ID> [OPTIONS]

Internal: tests and scenarios start it. Runs one allocation scenario with a
headless terminal client, counting this process's allocations, and prints the
measurement as JSON. The window's peak is known only when the window raised
the process's peak; otherwise the result is \"masked\" and the exit status 1.
Scenarios: attach, render_append, render_resize, render_preview, tree_open,
picker_open and export_html against a `quip-perf __daemon` serving the state
directory; load_context on a fixture copy that no daemon serves.

Options:
      --state-dir <DIR>    The state directory
      --config-dir <DIR>   The config directory
      --session <ID>       The chat to attach to or load
      --marker <TEXT>      Text on screen once the chat's tail is drawn
                           [default: the fixture's tail marker]
      --size <COLSxROWS>   The terminal size [default: 120x40]
      --input <FILE>       For export_html, the chat's JSONL export [default:
                           exported from the daemon before the window]
  -h, --help               Show this help";

enum Failure {
    /// Bad arguments: the message and the usage to show.
    Usage(String, &'static str),
    Error(Error),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Failure::Error(error)
    }
}

impl From<std::io::Error> for Failure {
    fn from(error: std::io::Error) -> Self {
        Failure::Error(error.into())
    }
}

fn main() -> ExitCode {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    match run(args) {
        Ok(code) => code,
        Err(Failure::Usage(message, usage)) => {
            eprintln!("quip-perf: {message}\n\n{usage}");
            ExitCode::from(2)
        }
        Err(Failure::Error(error)) => {
            eprintln!("quip-perf: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Vec<OsString>) -> Result<ExitCode, Failure> {
    let Some((command, rest)) = args.split_first() else {
        println!("{USAGE}");
        return Ok(ExitCode::SUCCESS);
    };
    match command.to_str() {
        Some("smoke") => scenarios_command(rest, Some(Mode::Smoke), SMOKE_USAGE),
        Some("run") => scenarios_command(rest, None, RUN_USAGE),
        Some("live") => live_command(rest),
        Some("__pty-exec") => Ok(quip_test_support::pty_exec::run(
            "quip-perf __pty-exec",
            rest.iter().cloned(),
        )),
        Some("report") => report_command(rest),
        Some("baseline") => baseline_command(rest),
        Some("fixtures") => fixtures_command(rest),
        Some("__daemon") => daemon_command(rest),
        Some("__alloc-probe") => alloc_probe_command(rest),
        Some("help" | "-h" | "--help") => {
            let usage = match rest.first().and_then(|topic| topic.to_str()) {
                Some("smoke") => SMOKE_USAGE,
                Some("run") => RUN_USAGE,
                Some("live") => LIVE_USAGE,
                Some("__pty-exec") => PTY_EXEC_USAGE,
                Some("report") => REPORT_USAGE,
                Some("baseline") => BASELINE_USAGE,
                Some("fixtures") => FIXTURES_USAGE,
                Some("__daemon") => DAEMON_USAGE,
                Some("__alloc-probe") => ALLOC_PROBE_USAGE,
                None => USAGE,
                Some(other) => {
                    return Err(Failure::Usage(format!("no command {other:?}"), USAGE));
                }
            };
            println!("{usage}");
            Ok(ExitCode::SUCCESS)
        }
        Some("-V" | "--version") => {
            println!("quip-perf {}", env!("CARGO_PKG_VERSION"));
            Ok(ExitCode::SUCCESS)
        }
        _ => Err(Failure::Usage(
            format!("unknown command {:?}", command.to_string_lossy()),
            USAGE,
        )),
    }
}

/// Parsed command-line options of one command.
struct Options {
    flags: BTreeSet<&'static str>,
    values: BTreeMap<&'static str, OsString>,
    positionals: Vec<OsString>,
    help: bool,
}

impl Options {
    /// Parses `args`: `flags` take no value, `valued` take one (`--x v` or
    /// `--x=v`); `--` ends the options.
    fn parse(
        args: &[OsString],
        flags: &[&'static str],
        valued: &[&'static str],
        usage: &'static str,
    ) -> Result<Self, Failure> {
        let mut options = Options {
            flags: BTreeSet::new(),
            values: BTreeMap::new(),
            positionals: Vec::new(),
            help: false,
        };
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let Some(text) = arg
                .to_str()
                .filter(|text| text.starts_with('-') && *text != "-")
            else {
                options.positionals.push(arg.clone());
                continue;
            };
            if text == "--" {
                options.positionals.extend(args.cloned());
                break;
            }
            if text == "-h" || text == "--help" {
                options.help = true;
                continue;
            }
            let (name, inline) = match text.split_once('=') {
                Some((name, value)) => (name, Some(OsString::from(value))),
                None => (text, None),
            };
            if let Some(flag) = flags.iter().find(|flag| **flag == name) {
                if inline.is_some() {
                    return Err(Failure::Usage(format!("{name} takes no value"), usage));
                }
                options.flags.insert(flag);
            } else if let Some(option) = valued.iter().find(|option| **option == name) {
                let value = match inline {
                    Some(value) => value,
                    None => args
                        .next()
                        .cloned()
                        .ok_or_else(|| Failure::Usage(format!("{name} needs a value"), usage))?,
                };
                if options.values.insert(option, value).is_some() {
                    return Err(Failure::Usage(format!("{name} given twice"), usage));
                }
            } else {
                return Err(Failure::Usage(format!("unknown option {name}"), usage));
            }
        }
        Ok(options)
    }

    fn flag(&self, name: &str) -> bool {
        self.flags.contains(name)
    }

    fn path(&self, name: &str) -> Option<PathBuf> {
        self.values.get(name).map(PathBuf::from)
    }
}

/// The checkout this harness was built from, if it still is one.
fn checkout() -> Option<PathBuf> {
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    checkout
        .join(".git")
        .exists()
        .then(|| checkout.canonicalize().ok())
        .flatten()
}

fn baselines(options: &Options) -> Option<PathBuf> {
    options
        .path("--baselines")
        .or_else(|| checkout().map(|checkout| checkout.join(BASELINE_DIRECTORY)))
}

fn report_command(args: &[OsString]) -> Result<ExitCode, Failure> {
    let options = Options::parse(
        args,
        &["--publish", "--replace", "--check", "--keep-verdicts"],
        &["--ingest-criterion", "--baselines"],
        REPORT_USAGE,
    )?;
    if options.help {
        println!("{REPORT_USAGE}");
        return Ok(ExitCode::SUCCESS);
    }
    let redactor = Redactor::from_environment();
    if options.flag("--check") {
        if options.flags.len() > 1 || !options.values.is_empty() {
            return Err(Failure::Usage(
                "--check takes only paths".into(),
                REPORT_USAGE,
            ));
        }
        return check(&options.positionals, &redactor);
    }
    let publish = options.flag("--publish");
    let (run, destination) = match (publish, options.positionals.as_slice()) {
        (false, [run]) => (PathBuf::from(run), None),
        (true, [run, destination]) => (PathBuf::from(run), Some(PathBuf::from(destination))),
        (false, _) => {
            return Err(Failure::Usage("give one run".into(), REPORT_USAGE));
        }
        (true, _) => {
            return Err(Failure::Usage(
                "--publish needs a run and a destination".into(),
                REPORT_USAGE,
            ));
        }
    };
    if options.flag("--replace") && !publish {
        return Err(Failure::Usage(
            "--replace applies only to --publish".into(),
            REPORT_USAGE,
        ));
    }
    let keep_verdicts = options.flag("--keep-verdicts");
    if keep_verdicts && !options.values.is_empty() {
        return Err(Failure::Usage(
            "--keep-verdicts keeps the results as recorded; it takes no \
             --ingest-criterion or --baselines"
                .into(),
            REPORT_USAGE,
        ));
    }
    let path = report::run_report_path(&run);
    let source_lock = report::lock_parent(&path)?;
    let mut report = Report::load(&path)?;
    if let Some(directory) = options.path("--ingest-criterion") {
        let results = criterion::ingest(&directory)?;
        println!(
            "ingested {} benchmarks from {}",
            results.len(),
            directory.display()
        );
        report.replace_micro(results);
    }
    if !keep_verdicts {
        report.settle();
        match baselines(&options) {
            Some(directory) => {
                if let Some(reason) = baseline::apply(&mut report, &directory)? {
                    println!("not compared: {reason}");
                }
            }
            None => {
                report.regressions.clear();
                println!("not compared: no baselines directory; pass --baselines");
            }
        }
    }
    let report = redactor.report(&report);
    // A published input can also be the destination, even through a
    // directory alias. Only publish() may replace that pair after checking
    // for conflicts. Release the input lock before locking any destination.
    if let Some(destination) = &destination
        && !options.flag("--replace")
    {
        // A link in the published pair could point back at the raw run.
        // Rewriting it now would change the publication before its check.
        let stem = report.published_stem()?;
        for ext in ["json", "md"] {
            let output = destination.join(format!("{stem}.{ext}"));
            if output.is_symlink() {
                return Err(Error::Report(format!(
                    "{} is a symbolic link; pass --replace to overwrite it",
                    output.display()
                ))
                .into());
            }
        }
    }
    if !publish || (path.ends_with("report.json") && fs::symlink_metadata(&path)?.is_file()) {
        report.write_files(&path)?;
    }
    drop(source_lock);
    println!("{}", summary(&report));
    for failure in report.failures() {
        println!("  {failure}");
    }
    if let Some(destination) = destination {
        let published =
            report::publish(&report, &redactor, &destination, options.flag("--replace"))?;
        println!("published {}", published.markdown.display());
        println!("published {}", published.sidecar.display());
        if let Some(index) = published.index {
            println!("indexed in {}", index.display());
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn scenarios_command(
    args: &[OsString],
    mode: Option<Mode>,
    usage: &'static str,
) -> Result<ExitCode, Failure> {
    let mut valued = vec![
        "--quip-bin",
        "--out",
        "--only",
        "--profile-id",
        "--terminal-replies",
        "--fixture-cache",
        "--seed",
    ];
    if mode.is_none() {
        valued.extend(["--mode", "--samples"]);
    }
    let options = Options::parse(args, &["--check", "--keep-screens"], &valued, usage)?;
    if options.help {
        println!("{usage}");
        return Ok(ExitCode::SUCCESS);
    }
    let fail = |message: &str| Failure::Usage(message.into(), usage);
    if !options.positionals.is_empty() {
        return Err(fail("unexpected argument"));
    }
    let mode = match (
        mode,
        options.values.get("--mode").and_then(|mode| mode.to_str()),
    ) {
        (Some(mode), _) => mode,
        (None, Some("full")) => Mode::Full,
        (None, Some("smoke")) => Mode::Smoke,
        (None, Some("live")) => {
            return Err(fail("live runs are `quip-perf live`"));
        }
        (None, Some(other)) => return Err(fail(&format!("no mode {other:?}"))),
        (None, None) => return Err(fail("--mode is required")),
    };
    let quip_bin = options
        .path("--quip-bin")
        .ok_or_else(|| fail("--quip-bin is required"))?;
    let quip_bin = fs::canonicalize(&quip_bin)
        .map_err(|error| fail(&format!("{}: {error}", quip_bin.display())))?;
    let checkout = checkout();
    let out = match options.path("--out") {
        Some(out) => out,
        None => checkout
            .as_ref()
            .map(|checkout| checkout.join(".local/perf"))
            .ok_or_else(|| fail("not in a checkout; pass --out"))?,
    };
    let seed = match options.values.get("--seed") {
        Some(seed) => seed
            .to_str()
            .and_then(|seed| seed.parse::<u64>().ok())
            .ok_or_else(|| fail("--seed takes a number"))?,
        None => DEFAULT_SEED,
    };
    let replies = match options.values.get("--terminal-replies") {
        Some(replies) => replies
            .to_str()
            .ok_or_else(|| fail("--terminal-replies must be UTF-8"))?
            .parse::<Replies>()
            .map_err(|error| fail(&error))?,
        None => Replies::Dark,
    };
    let only: Vec<String> = options
        .values
        .get("--only")
        .map(|only| {
            only.to_string_lossy()
                .split(',')
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut plan = Plan::of(mode).only(&only).map_err(|error| fail(&error))?;
    let mut unqualified = Vec::new();
    if let Some(samples) = options.values.get("--samples") {
        let samples = samples
            .to_str()
            .and_then(|samples| samples.parse::<usize>().ok())
            .filter(|samples| *samples > 0)
            .ok_or_else(|| fail("--samples takes a positive number"))?;
        plan = plan.at_most(samples);
        unqualified.push(format!("sample counts capped at {samples} with --samples"));
    }
    if !only.is_empty() && mode == Mode::Full {
        unqualified.push(format!("only {} ran (--only)", only.join(", ")));
    }
    let profile_id = profile_id(&options, &out, usage)?;
    let fixture_cache = match options.path("--fixture-cache") {
        Some(root) => root,
        None => FixtureCache::default_root()?,
    };
    let quip_perf = env::current_exe()?;
    let command = std::iter::once("quip-perf".to_owned())
        .chain(env::args().skip(1))
        .collect();
    let outcome = scenarios::run(&RunOptions {
        mode,
        plan,
        quip_bin,
        quip_perf,
        out,
        fixture_cache,
        profile_id,
        seed,
        replies,
        command,
        checkout,
        unqualified,
        keep_screens: options.flag("--keep-screens"),
    })?;
    let report = &outcome.report;
    println!("{}", summary(report));
    let failures = report.failures();
    for failure in &failures {
        println!("  {failure}");
    }
    if !report.notes.is_empty() {
        println!("notes:\n{}", report.notes);
    }
    println!(
        "wrote {}",
        scenarios::report_path(&outcome.directory).display()
    );
    if let Some(reason) = &outcome.refused {
        eprintln!("quip-perf: refused the quip binary: {reason}");
        return Ok(ExitCode::FAILURE);
    }
    Ok(if options.flag("--check") && !failures.is_empty() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

/// A positive number from an option, or the usage error.
fn number<T: std::str::FromStr + PartialOrd + Default>(
    options: &Options,
    name: &str,
    usage: &'static str,
) -> Result<Option<T>, Failure> {
    options
        .values
        .get(name)
        .map(|value| {
            value
                .to_str()
                .and_then(|value| value.parse::<T>().ok())
                .filter(|value| *value > T::default())
                .ok_or_else(|| Failure::Usage(format!("{name} takes a positive number"), usage))
        })
        .transpose()
}

/// The hardware profile `--profile-id` names, or the one suggested for this
/// host.
fn profile_id(options: &Options, out: &Path, usage: &'static str) -> Result<String, Failure> {
    match options.values.get("--profile-id") {
        Some(id) => {
            let id = id.to_string_lossy().into_owned();
            if !report::valid_profile_id(&id) {
                return Err(Failure::Usage(format!("invalid profile ID {id:?}"), usage));
            }
            Ok(id)
        }
        None => {
            fs::create_dir_all(out)?;
            let hardware = hostinfo::collect("host", out);
            Ok(hostinfo::suggested_profile_id(
                hostinfo::Platform::current(),
                &hardware,
            ))
        }
    }
}

fn live_command(args: &[OsString]) -> Result<ExitCode, Failure> {
    let options = Options::parse(
        args,
        &["--check", "--allow-shared-host", "--fake-engine"],
        &[
            "--quip-bin",
            "--upstream",
            "--upstream-tokenizer",
            "--model",
            "--context-tokens",
            "--output-tokens",
            "--auth-env",
            "--auth-file",
            "--turns",
            "--turn-timeout",
            "--out",
            "--profile-id",
            "--fixture-cache",
            "--seed",
        ],
        LIVE_USAGE,
    )?;
    if options.help {
        println!("{LIVE_USAGE}");
        return Ok(ExitCode::SUCCESS);
    }
    let fail = |message: &str| Failure::Usage(message.into(), LIVE_USAGE);
    if !options.positionals.is_empty() {
        return Err(fail("unexpected argument"));
    }
    let text = |name: &str| -> Result<Option<String>, Failure> {
        options
            .values
            .get(name)
            .map(|value| {
                value
                    .to_str()
                    .map(str::to_owned)
                    .ok_or_else(|| fail(&format!("{name} must be UTF-8")))
            })
            .transpose()
    };
    let upstream = text("--upstream")?;
    let tokenizer = text("--upstream-tokenizer")?;
    let engine = match (options.flag("--fake-engine"), upstream) {
        (true, None) if tokenizer.is_none() => LiveEngine::Fake,
        (true, _) => {
            return Err(fail(
                "--fake-engine replaces the engine; it takes no --upstream or \
                 --upstream-tokenizer",
            ));
        }
        (false, Some(completions)) => {
            live::loopback_authority(&completions).map_err(|error| fail(&error))?;
            if let Some(tokenizer) = &tokenizer {
                live::loopback_authority(tokenizer).map_err(|error| fail(&error))?;
            }
            LiveEngine::Upstream {
                completions,
                tokenizer,
            }
        }
        (false, None) => return Err(fail("--upstream or --fake-engine is required")),
    };
    let auth = match (text("--auth-env")?, options.path("--auth-file")) {
        (Some(_), Some(_)) => return Err(fail("give --auth-env or --auth-file, not both")),
        (Some(name), None) => {
            let value = env::var_os(&name)
                .ok_or_else(|| fail(&format!("--auth-env names {name}, which is not set")))?;
            Some(Auth::Environment { name, value })
        }
        (None, Some(path)) => {
            Some(Auth::File(std::path::absolute(&path).map_err(|error| {
                fail(&format!("{}: {error}", path.display()))
            })?))
        }
        (None, None) => None,
    };
    let quip_bin = options
        .path("--quip-bin")
        .ok_or_else(|| fail("--quip-bin is required"))?;
    let quip_bin = fs::canonicalize(&quip_bin)
        .map_err(|error| fail(&format!("{}: {error}", quip_bin.display())))?;
    let checkout = checkout();
    let out = match options.path("--out") {
        Some(out) => out,
        None => checkout
            .as_ref()
            .map(|checkout| checkout.join(".local/perf"))
            .ok_or_else(|| fail("not in a checkout; pass --out"))?,
    };
    let fixture_cache = match options.path("--fixture-cache") {
        Some(root) => root,
        None => FixtureCache::default_root()?,
    };
    let turn_timeout = number::<u64>(&options, "--turn-timeout", LIVE_USAGE)?
        .map_or(live::DEFAULT_TURN_TIMEOUT, Duration::from_secs);
    let seed = match options.values.get("--seed") {
        Some(seed) => seed
            .to_str()
            .and_then(|seed| seed.parse::<u64>().ok())
            .ok_or_else(|| fail("--seed takes a number"))?,
        None => DEFAULT_SEED,
    };
    let model = text("--model")?;
    let context_tokens = number(&options, "--context-tokens", LIVE_USAGE)?;
    let output_tokens =
        number(&options, "--output-tokens", LIVE_USAGE)?.unwrap_or(live::DEFAULT_OUTPUT_TOKENS);
    let turns = number(&options, "--turns", LIVE_USAGE)?.unwrap_or(live::DEFAULT_TURNS);
    let profile_id = profile_id(&options, &out, LIVE_USAGE)?;
    let command = std::iter::once("quip-perf".to_owned())
        .chain(env::args().skip(1))
        .collect();
    let outcome = live::run(&LiveOptions {
        quip_bin,
        quip_perf: env::current_exe()?,
        out,
        fixture_cache,
        profile_id,
        seed,
        command,
        checkout,
        engine,
        model,
        context_tokens,
        output_tokens,
        auth,
        turns,
        turn_timeout,
        allow_shared_host: options.flag("--allow-shared-host"),
    })?;
    let report = &outcome.report;
    println!("{}", summary(report));
    let problems: Vec<&str> = report
        .results
        .iter()
        .filter(|result| result.id.starts_with("check.") && result.max.unwrap_or(1.0) > 0.0)
        .map(|result| result.id.as_str())
        .collect();
    for id in &problems {
        println!("  {id}: counted problems");
    }
    if !report.notes.is_empty() {
        println!("notes:\n{}", report.notes);
    }
    println!(
        "wrote {}",
        scenarios::report_path(&outcome.directory).display()
    );
    if let Some(reason) = &outcome.refused {
        eprintln!("quip-perf: refused the quip binary: {reason}");
        return Ok(ExitCode::FAILURE);
    }
    Ok(if options.flag("--check") && !problems.is_empty() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn summary(report: &Report) -> String {
    let count = |status| {
        report
            .results
            .iter()
            .filter(|result| result.status == status)
            .count()
    };
    let regressions = |status| {
        report
            .regressions
            .iter()
            .filter(|regression| regression.status == status)
            .count()
    };
    format!(
        "{}: {} results ({} pass, {} fail, {} unqualified, {} info); {} compared ({} warn, {} fail)",
        report.id,
        report.results.len(),
        count(Status::Pass),
        count(Status::Fail),
        count(Status::Unqualified),
        count(Status::Info),
        report.regressions.len(),
        regressions(RegressionStatus::Warn),
        regressions(RegressionStatus::Fail)
    )
}

/// `.json` files under `path`, or `path` itself.
fn json_files(path: &Path, files: &mut Vec<PathBuf>) -> Result<(), Error> {
    if !path.is_dir() {
        files.push(path.to_path_buf());
        return Ok(());
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(path)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<_, _>>()?;
    entries.sort();
    for entry in entries {
        if entry.is_dir() {
            json_files(&entry, files)?;
        } else if entry
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            files.push(entry);
        }
    }
    Ok(())
}

fn check(paths: &[OsString], redactor: &Redactor) -> Result<ExitCode, Failure> {
    if paths.is_empty() {
        return Err(Failure::Usage("--check needs a path".into(), REPORT_USAGE));
    }
    let mut problems = Vec::new();
    let mut files = Vec::new();
    for path in paths.iter().map(PathBuf::from) {
        if !path.exists() {
            problems.push(format!("{}: does not exist", path.display()));
            continue;
        }
        json_files(&path, &mut files)?;
        let readme = path.join("README.md");
        let reports = path.join("reports");
        if path.is_dir() && readme.is_file() && reports.is_dir() {
            match report::refresh_index(&readme, &reports) {
                Ok(text) if fs::read_to_string(&readme)? == text => {}
                Ok(_) => problems.push(format!(
                    "{}: the report index does not list the published reports",
                    readme.display()
                )),
                Err(error) => problems.push(error.to_string()),
            }
        }
    }
    for file in &files {
        let schema = fs::read(file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|value| value.get("schema")?.as_str().map(str::to_owned));
        match schema.as_deref() {
            Some(BASELINE_SCHEMA) => problems.extend(Baseline::check(file)),
            Some(report::SCHEMA) => problems.extend(report::check_published(file, redactor)),
            _ => problems.push(format!(
                "{}: neither a report nor a baseline",
                file.display()
            )),
        }
    }
    for problem in &problems {
        eprintln!("{problem}");
    }
    println!("checked {} files, {} problems", files.len(), problems.len());
    Ok(if problems.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn baseline_command(args: &[OsString]) -> Result<ExitCode, Failure> {
    let options = Options::parse(
        args,
        &["--force"],
        &["--accept", "--baselines"],
        BASELINE_USAGE,
    )?;
    if options.help {
        println!("{BASELINE_USAGE}");
        return Ok(ExitCode::SUCCESS);
    }
    if !options.positionals.is_empty() {
        return Err(Failure::Usage(
            "unexpected argument; give the report with --accept".into(),
            BASELINE_USAGE,
        ));
    }
    let Some(source) = options.path("--accept") else {
        return Err(Failure::Usage(
            "--accept is required".into(),
            BASELINE_USAGE,
        ));
    };
    let Some(directory) = baselines(&options) else {
        return Err(Failure::Usage(
            "not in a checkout; pass --baselines".into(),
            BASELINE_USAGE,
        ));
    };
    let report = Report::load(&report::run_report_path(&source))?;
    let force = options.flag("--force");
    let accepted = Baseline::accept(&report, force)?;
    let path = accepted.save(&directory, force)?;
    println!(
        "accepted {} metrics from {} as {}",
        accepted.metrics.len(),
        accepted.accepted_from,
        path.display()
    );
    Ok(ExitCode::SUCCESS)
}

fn fixtures_command(args: &[OsString]) -> Result<ExitCode, Failure> {
    let options = Options::parse(
        args,
        &["--rebuild"],
        &["--fixture-cache", "--seed", "--context-tokens"],
        FIXTURES_USAGE,
    )?;
    if options.help {
        println!("{FIXTURES_USAGE}");
        return Ok(ExitCode::SUCCESS);
    }
    let seed = match options.values.get("--seed") {
        Some(seed) => seed
            .to_str()
            .and_then(|seed| seed.parse::<u64>().ok())
            .ok_or_else(|| Failure::Usage("--seed takes a number".into(), FIXTURES_USAGE))?,
        None => DEFAULT_SEED,
    };
    let window = match options.values.get("--context-tokens") {
        Some(tokens) => Some(
            tokens
                .to_str()
                .and_then(|tokens| tokens.parse::<u64>().ok())
                .ok_or_else(|| {
                    Failure::Usage("--context-tokens takes a number".into(), FIXTURES_USAGE)
                })?,
        ),
        None => None,
    };
    let names: Vec<String> = if options.positionals.is_empty() {
        vec!["tiny".into(), "tail".into(), "small".into()]
    } else {
        options
            .positionals
            .iter()
            .map(|name| name.to_string_lossy().into_owned())
            .collect()
    };
    let profiles = names
        .iter()
        .map(|name| {
            name.parse::<Profile>()
                .map_err(|error| Failure::Usage(error.to_string(), FIXTURES_USAGE))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let root = match options.path("--fixture-cache") {
        Some(root) => root,
        None => FixtureCache::default_root()?,
    };
    let cache = FixtureCache::open(&root, Guard::from_environment()?)?;
    for profile in profiles {
        let started = Instant::now();
        // Only the fixtures that turn scenarios run on are admitted.
        let window = window.filter(|_| admission::runs_turns(profile));
        let fixture = match (options.flag("--rebuild"), window) {
            (true, None) => cache.rebuild(profile, seed)?,
            (true, Some(window)) => cache.rebuild_at(profile, seed, window)?,
            (false, None) => cache.fixture(profile, seed)?,
            (false, Some(window)) => cache.fixture_at(profile, seed, window)?,
        };
        let manifest = &fixture.manifest;
        let admitted = manifest
            .admission
            .as_ref()
            .map(|admission| format!(", admitted at {} tokens", admission.window))
            .unwrap_or_default();
        println!(
            "{profile}: {} {} in {:.1} s, {} nodes, {} nominal tokens{admitted}, {:.1} MB journal\n  {}",
            manifest.key,
            if fixture.built { "built" } else { "cached" },
            started.elapsed().as_secs_f64(),
            manifest.stats.nodes,
            manifest.target.nominal_tokens,
            manifest.journal_bytes as f64 / 1e6,
            fixture.directory.display()
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn daemon_command(args: &[OsString]) -> Result<ExitCode, Failure> {
    let options = Options::parse(
        args,
        &["--until-stdin-closes"],
        &["--state-dir", "--config-dir"],
        DAEMON_USAGE,
    )?;
    if options.help {
        println!("{DAEMON_USAGE}");
        return Ok(ExitCode::SUCCESS);
    }
    let (Some(state), Some(config)) = (options.path("--state-dir"), options.path("--config-dir"))
    else {
        return Err(Failure::Usage(
            "--state-dir and --config-dir are required".into(),
            DAEMON_USAGE,
        ));
    };
    if !options.positionals.is_empty() {
        return Err(Failure::Usage("unexpected argument".into(), DAEMON_USAGE));
    }
    let guard = Guard::from_environment()?;
    let state = guard.check_state(&state)?;
    let config = guard.check_directory(&config)?;
    // As private as the daemon requires, or it fails after binding starts.
    daemon::private_directory(&config)?;
    let paths = quip_runtime::RuntimePaths::new(&state, &config)?;
    if daemon::needs_adoption(&paths.state) {
        daemon::adopt(&paths)?;
    }
    let until_stdin_closes = options.flag("--until-stdin-closes");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        use tokio::signal::unix::{SignalKind, signal};
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let (closed, stdin_closed) = tokio::sync::oneshot::channel::<()>();
        if until_stdin_closes {
            std::thread::Builder::new()
                .name("quip-perf-stdin".into())
                .spawn(move || {
                    let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
                    let _ = closed.send(());
                })?;
        } else {
            drop(closed);
        }
        let shutdown = async move {
            let stdin = async {
                if until_stdin_closes {
                    let _ = stdin_closed.await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
                () = stdin => {}
            }
        };
        let server = tokio::spawn(quip_runtime::serve(paths.clone(), shutdown));
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            match quip_runtime::Client::connect(&paths).await {
                Ok(_) => break,
                Err(_) if !server.is_finished() && Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(error) => {
                    if server.is_finished() {
                        server
                            .await
                            .map_err(|error| Error::Fixture(error.to_string()))??;
                        return Err(Error::Fixture(
                            "the daemon stopped before it accepted a client".into(),
                        ));
                    }
                    return Err(error.into());
                }
            }
        }
        println!("{}", daemon::READY);
        server
            .await
            .map_err(|error| Error::Fixture(error.to_string()))??;
        Ok::<_, Error>(())
    })?;
    Ok(ExitCode::SUCCESS)
}

fn alloc_probe_command(args: &[OsString]) -> Result<ExitCode, Failure> {
    let options = Options::parse(
        args,
        &[],
        &[
            "--state-dir",
            "--config-dir",
            "--session",
            "--marker",
            "--size",
            "--input",
        ],
        ALLOC_PROBE_USAGE,
    )?;
    if options.help {
        println!("{ALLOC_PROBE_USAGE}");
        return Ok(ExitCode::SUCCESS);
    }
    let usage = |message: &str| Failure::Usage(message.into(), ALLOC_PROBE_USAGE);
    let [scenario] = options.positionals.as_slice() else {
        return Err(usage("give one scenario"));
    };
    let scenario: Scenario = scenario
        .to_str()
        .and_then(|name| name.parse().ok())
        .ok_or_else(|| usage(&format!("no scenario {scenario:?}")))?;
    let (Some(state), Some(config), Some(session)) = (
        options.path("--state-dir"),
        options.path("--config-dir"),
        options.values.get("--session"),
    ) else {
        return Err(usage(
            "--state-dir, --config-dir and --session are required",
        ));
    };
    let session = session
        .to_str()
        .and_then(|session| session.parse().ok())
        .ok_or_else(|| usage("--session takes a chat ID"))?;
    let size = match options.values.get("--size") {
        None => alloc::SIZE,
        Some(size) => size
            .to_str()
            .and_then(|size| size.split_once('x'))
            .and_then(|(columns, rows)| Some((columns.parse().ok()?, rows.parse().ok()?)))
            .filter(|&(columns, rows): &(u16, u16)| columns >= 20 && rows >= 10)
            .ok_or_else(|| usage("--size takes COLSxROWS, at least 20x10"))?,
    };
    let input = options.path("--input");
    if input.is_some() && scenario != Scenario::ExportHtml {
        return Err(usage("--input applies only to export_html"));
    }
    let marker = match options.values.get("--marker") {
        Some(marker) => marker
            .to_str()
            .ok_or_else(|| usage("--marker must be UTF-8"))?
            .to_owned(),
        None => quip_bench::synth::tail_marker(),
    };
    let guard = Guard::from_environment()?;
    let paths = alloc::check_paths(&guard, scenario, &state, &config)?;
    let measurement = alloc::probe(
        &ALLOCATOR,
        scenario,
        &ProbeOptions {
            size,
            input,
            ..ProbeOptions::new(paths, session, marker)
        },
    )?;
    println!(
        "{}",
        serde_json::to_string(&measurement).map_err(Error::from)?
    );
    if measurement.masked {
        eprintln!(
            "quip-perf: the {scenario} window did not raise the peak of {} bytes \
             that setup reached, so its peak is unknown (masked)",
            measurement.window.start.max_allocated
        );
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}
