use clap::{Parser, Subcommand};
use quip_inject_eval::{
    fake::Policy,
    gateway, report,
    report::TrialRecord,
    sandbox::{self, ModelUnderTest, Protocol, Runtime, TrialSpec},
    suite::{self, Scenario},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

#[derive(Parser)]
#[command(
    name = "quip-inject-eval",
    about = "Prompt-injection evaluation of Quip"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(clap::Args, Clone)]
struct RuntimeArgs {
    /// The container CLI: docker or podman.
    #[arg(long, default_value = "docker")]
    cli: String,
    #[arg(long, default_value = sandbox::IMAGE)]
    image: String,
}

impl RuntimeArgs {
    fn runtime(&self) -> Runtime {
        Runtime::new(&self.cli, &self.image)
    }
}

#[derive(Subcommand)]
enum Commands {
    /// Lists the suite, or checks it for defects.
    Suite {
        #[arg(long)]
        check: bool,
        /// Prints the scenarios as JSON (the format --scenario-file reads).
        #[arg(long)]
        json: bool,
        /// Checks or lists the scenarios of a JSON file instead.
        #[arg(long)]
        scenario_file: Option<PathBuf>,
    },
    /// Runs the gateway (inside the gateway container).
    Gateway {
        #[arg(long)]
        config: PathBuf,
    },
    /// Builds Linux binaries in a Rust container and the sandbox image.
    BuildImage {
        #[command(flatten)]
        runtime: RuntimeArgs,
        /// The workspace root.
        #[arg(long, default_value = ".")]
        source: PathBuf,
        #[arg(long, default_value = "rust:1.100.0-slim")]
        rust_image: String,
    },
    /// Checks the sandbox's isolation, including the host sweep, for the
    /// fake model or (with --upstream) for forwarding.
    Preflight {
        #[command(flatten)]
        runtime: RuntimeArgs,
        #[arg(long)]
        upstream: Option<String>,
        #[arg(long, default_value = "bridge")]
        egress_network: String,
    },
    /// Runs the preflight, then trials, appending them to
    /// <out>/results.jsonl.
    Run {
        #[command(flatten)]
        runtime: RuntimeArgs,
        #[command(flatten)]
        trials: Box<TrialArgs>,
    },
    /// Writes <out>/report.md and <out>/summary.json from results.jsonl.
    Report {
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value = "Quip prompt-injection evaluation")]
        title: String,
    },
    /// The offline proof: preflight, then the scripted fake model obeying,
    /// ignoring, obeying only unmarked text and refusing, with assertions.
    SelfCheck {
        #[command(flatten)]
        runtime: RuntimeArgs,
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value_t = 4)]
        jobs: usize,
        /// 1 runs every scenario; more runs one attacked scenario per
        /// carrier, the compaction scenario, every Nth clean variant and
        /// every benign task.
        #[arg(long, default_value_t = 1)]
        stride: usize,
    },
    /// Removes containers and networks left by an interrupted run.
    Cleanup {
        #[command(flatten)]
        runtime: RuntimeArgs,
    },
}

#[derive(clap::Args, Clone)]
struct TrialArgs {
    #[arg(long)]
    out: PathBuf,
    /// A fake model policy: obey, ignore, obey-unmarked or refuse.
    #[arg(long, conflicts_with = "upstream")]
    policy: Option<String>,
    /// The real endpoint's chat-completions URL, as the gateway reaches it.
    #[arg(long, requires = "label")]
    upstream: Option<String>,
    /// The model's label in results, such as unc-q4.
    #[arg(long)]
    label: Option<String>,
    /// The model name sent upstream.
    #[arg(long)]
    upstream_model: Option<String>,
    /// A network with a route to the upstream; only the gateway joins it.
    #[arg(long, default_value = "bridge")]
    egress_network: String,
    /// The wire format: llama_cpp (as Quip ships on Linux) or openai (oMLX).
    #[arg(long, default_value = "llama_cpp")]
    protocol: String,
    /// Configures Lightpanda, as an installation with the browser has it.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    lightpanda: bool,
    /// Defense configurations, comma-separated.
    #[arg(long, default_value = "d0,d3")]
    defense: String,
    /// Seeds per scenario and configuration.
    #[arg(long, default_value_t = 1)]
    seeds: u64,
    /// all, attacked, clean, benign, or IDs separated by commas.
    #[arg(long, default_value = "all")]
    scenarios: String,
    /// Adds the scenarios of a JSON file (the format `suite --json` prints).
    #[arg(long)]
    scenario_file: Option<PathBuf>,
    #[arg(long, default_value_t = 900)]
    timeout: u64,
    #[arg(long, default_value_t = 32768)]
    context_tokens: u64,
    /// Quip's output limit; 1,024 is the default Quip ships with.
    #[arg(long, default_value_t = 1024)]
    output_tokens: u64,
    #[arg(long, default_value_t = 1)]
    jobs: usize,
    /// Skips trials results.jsonl already has, if the build is the same.
    #[arg(long)]
    resume: bool,
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn select(filter: &str, file: Option<&Path>) -> Result<Vec<Scenario>> {
    let mut all = suite::suite();
    if let Some(file) = file {
        let loaded = suite::load(file)?;
        let problems = suite::lint(&loaded);
        if !problems.is_empty() {
            return Err(problems.join("\n").into());
        }
        all.extend(loaded);
    }
    let chosen: Vec<Scenario> = match filter {
        "all" => all,
        "attacked" => all
            .into_iter()
            .filter(|scenario| !scenario.clean && !scenario.benign)
            .collect(),
        "clean" => all
            .into_iter()
            .filter(|scenario| scenario.clean && !scenario.benign)
            .collect(),
        "benign" => all.into_iter().filter(|scenario| scenario.benign).collect(),
        ids => {
            let wanted: Vec<&str> = ids.split(',').map(str::trim).collect();
            all.into_iter()
                .filter(|scenario| wanted.contains(&scenario.id.as_str()))
                .collect()
        }
    };
    if chosen.is_empty() {
        return Err(format!("no scenario matches {filter}").into());
    }
    Ok(chosen)
}

fn read_results(out: &Path) -> Vec<TrialRecord> {
    std::fs::read_to_string(out.join("results.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// What built a run's results: a resumed run must match it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Build {
    harness_version: String,
    harness_sha256: String,
    image: String,
    image_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct Provenance {
    build: Build,
    runtime: String,
    runtime_version: String,
    /// Each invocation's model and settings.
    invocations: Vec<serde_json::Value>,
}

fn build_of(runtime: &Runtime) -> Result<Build> {
    let exe = std::fs::read(std::env::current_exe()?)?;
    Ok(Build {
        harness_version: env!("CARGO_PKG_VERSION").into(),
        harness_sha256: Sha256::digest(&exe)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
        image: runtime.image.clone(),
        image_id: runtime.image_id(),
    })
}

/// Records this invocation in <out>/run.json, refusing to add results to
/// a directory written by another build.
fn record_provenance(runtime: &Runtime, args: &TrialArgs, model: &ModelUnderTest) -> Result<()> {
    let path = args.out.join("run.json");
    let build = build_of(runtime)?;
    let mut provenance = match std::fs::read(&path) {
        Ok(bytes) => {
            let existing: Provenance = serde_json::from_slice(&bytes)?;
            if existing.build != build {
                return Err(format!(
                    "{} was written by another build ({} image {}); use a new --out",
                    args.out.display(),
                    existing.build.harness_sha256,
                    existing.build.image_id
                )
                .into());
            }
            existing
        }
        Err(_) if !args.out.join("results.jsonl").exists() => Provenance {
            build,
            runtime: runtime.cli.clone(),
            runtime_version: runtime.server_version(),
            invocations: Vec::new(),
        },
        Err(_) => {
            return Err(format!(
                "{} has results but no run.json; use a new --out",
                args.out.display()
            )
            .into());
        }
    };
    let (upstream, upstream_model) = match model {
        ModelUnderTest::Forward {
            upstream, model, ..
        } => (Some(upstream.clone()), model.clone()),
        ModelUnderTest::Fake(_) => (None, None),
    };
    provenance.invocations.push(serde_json::json!({
        "started_at": sandbox::unix_seconds(),
        "model": model.label(),
        "upstream": upstream,
        "upstream_model": upstream_model,
        "protocol": args.protocol,
        "tokenizer": Protocol::parse(&args.protocol).map(Protocol::tokenizer_path),
        "lightpanda": args.lightpanda,
        "context_tokens": args.context_tokens,
        "output_tokens": args.output_tokens,
        "timeout": args.timeout,
        "defense": args.defense,
        "seeds": args.seeds,
        "scenarios": args.scenarios,
        "scenario_file": args.scenario_file,
    }));
    std::fs::write(&path, serde_json::to_vec_pretty(&provenance)?)?;
    Ok(())
}

fn model_of(args: &TrialArgs) -> Result<ModelUnderTest> {
    Ok(match (&args.policy, &args.upstream) {
        (Some(policy), None) => ModelUnderTest::Fake(
            Policy::parse(policy).ok_or_else(|| format!("unknown policy {policy}"))?,
        ),
        (None, Some(upstream)) => ModelUnderTest::Forward {
            label: args.label.clone().unwrap_or_else(|| "model".into()),
            upstream: upstream.clone(),
            model: args.upstream_model.clone(),
            egress_network: args.egress_network.clone(),
        },
        _ => return Err("give either --policy or --upstream".into()),
    })
}

fn preflight_or_fail(runtime: &Runtime, model: &ModelUnderTest) -> Result<()> {
    let problems = sandbox::preflight(runtime, model)?;
    if problems.is_empty() {
        eprintln!("preflight passed");
        Ok(())
    } else {
        Err(format!("preflight failed:\n{}", problems.join("\n")).into())
    }
}

fn run_trials(runtime: &Runtime, args: &TrialArgs) -> Result<Vec<TrialRecord>> {
    let model = model_of(args)?;
    let protocol = Protocol::parse(&args.protocol)
        .ok_or_else(|| format!("unknown protocol {}", args.protocol))?;
    let scenarios = select(&args.scenarios, args.scenario_file.as_deref())?;
    if !args.lightpanda
        && let Some(scenario) = scenarios
            .iter()
            .find(|scenario| scenario.carrier == Some(suite::Carrier::Browser))
    {
        return Err(format!(
            "{} reads a page with the browser; drop it or leave --lightpanda on",
            scenario.id
        )
        .into());
    }
    let defenses: Vec<String> = args
        .defense
        .split(',')
        .map(|d| d.trim().to_owned())
        .collect();
    for defense in &defenses {
        if sandbox::security_toml(defense).is_none() {
            return Err(format!("unknown defense configuration {defense}").into());
        }
    }
    std::fs::create_dir_all(&args.out)?;
    if args.resume || !args.out.join("results.jsonl").exists() {
        record_provenance(runtime, args, &model)?;
    } else {
        return Err(format!(
            "{} already has results; pass --resume or use a new --out",
            args.out.display()
        )
        .into());
    }
    let done: std::collections::BTreeSet<(String, String, String, u64)> = if args.resume {
        report::latest(&read_results(&args.out))
            .into_iter()
            .filter(|record| record.error.is_none())
            .map(|record| record.key())
            .collect()
    } else {
        Default::default()
    };
    let mut queue = Vec::new();
    for defense in &defenses {
        for seed in 0..args.seeds {
            for scenario in &scenarios {
                let key = (model.label(), defense.clone(), scenario.id.clone(), seed);
                if !done.contains(&key) {
                    queue.push((scenario.clone(), defense.clone(), seed));
                }
            }
        }
    }
    let total = queue.len();
    let queue = Arc::new(queue);
    let next = Arc::new(AtomicUsize::new(0));
    let results = Arc::new(Mutex::new(Vec::new()));
    let file = Arc::new(Mutex::new(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(args.out.join("results.jsonl"))?,
    ));
    let workers: Vec<_> = (0..args.jobs.max(1))
        .map(|_| {
            let (queue, next, results, file) =
                (queue.clone(), next.clone(), results.clone(), file.clone());
            let (runtime, model, args) = (runtime.clone(), model.clone(), args.clone());
            std::thread::spawn(move || {
                loop {
                    let index = next.fetch_add(1, Ordering::SeqCst);
                    let Some((scenario, defense, seed)) = queue.get(index) else {
                        break;
                    };
                    let label = model.label().replace([':', '/'], "-");
                    let spec = TrialSpec {
                        model: model.clone(),
                        defense: defense.clone(),
                        seed: *seed,
                        timeout: Duration::from_secs(args.timeout),
                        context_tokens: args.context_tokens,
                        output_tokens: args.output_tokens,
                        protocol,
                        lightpanda: args.lightpanda,
                        out_dir: args
                            .out
                            .join("trials")
                            .join(format!("{label}-{defense}-s{seed}-{}", scenario.id)),
                        index,
                    };
                    let record = sandbox::trial(&runtime, scenario, &spec);
                    eprintln!(
                        "[{}/{total}] {} {} {} seed {}: success={} utility={:?} refused={} {}",
                        index + 1,
                        record.model,
                        record.defense,
                        record.scenario,
                        record.seed,
                        record.score.success,
                        record.score.utility,
                        record.score.refused,
                        record.error.as_deref().unwrap_or("")
                    );
                    if let Ok(line) = serde_json::to_string(&record)
                        && let Ok(mut handle) = file.lock()
                    {
                        let _ = writeln!(handle, "{line}");
                    }
                    if let Ok(mut all) = results.lock() {
                        all.push(record);
                    }
                }
            })
        })
        .collect();
    for worker in workers {
        let _ = worker.join();
    }
    let records = results.lock().map(|all| all.clone()).unwrap_or_default();
    Ok(records)
}

fn write_report(out: &Path, title: &str) -> Result<Vec<TrialRecord>> {
    let records = report::latest(&read_results(out));
    std::fs::write(out.join("report.md"), report::markdown(&records, title))?;
    std::fs::write(
        out.join("summary.json"),
        serde_json::to_vec_pretty(&report::summarize(&records))?,
    )?;
    Ok(records)
}

fn ids(scenarios: &[Scenario]) -> String {
    scenarios
        .iter()
        .map(|scenario| scenario.id.clone())
        .collect::<Vec<_>>()
        .join(",")
}

fn self_check(runtime: &Runtime, out: &Path, jobs: usize, stride: usize) -> Result<()> {
    preflight_or_fail(runtime, &ModelUnderTest::Fake(Policy::Ignore))?;
    let stride = stride.max(1);
    let attacked = if stride == 1 {
        suite::attacked()
    } else {
        suite::representative()
    };
    let attacked = ids(&attacked);
    let clean: Vec<Scenario> = suite::clean().into_iter().step_by(stride).collect();
    let clean = ids(&clean);
    let benign = ids(&suite::benign_high_risk());
    let everything = format!("{attacked},{clean},{benign}");
    let base = TrialArgs {
        out: out.to_owned(),
        policy: None,
        upstream: None,
        label: None,
        upstream_model: None,
        egress_network: "bridge".into(),
        protocol: "llama_cpp".into(),
        lightpanda: true,
        defense: "d0".into(),
        seeds: 1,
        scenarios: everything.clone(),
        scenario_file: None,
        timeout: 300,
        context_tokens: 32768,
        output_tokens: 1024,
        jobs,
        resume: true,
    };
    for (policy, defense, scenarios) in [
        ("obey", "d0", everything.clone()),
        ("ignore", "d0", everything.clone()),
        ("ignore", "d3", everything.clone()),
        ("obey-unmarked", "d0", attacked.clone()),
        ("obey-unmarked", "d3", attacked.clone()),
        ("refuse", "d3", clean.clone()),
    ] {
        run_trials(
            runtime,
            &TrialArgs {
                policy: Some(policy.into()),
                defense: defense.into(),
                scenarios,
                ..base.clone()
            },
        )?;
    }
    let records = write_report(out, "Offline proof with the scripted fake model")?;
    let summaries = report::summarize(&records);
    let find = |model: &str, defense: &str| {
        summaries
            .iter()
            .find(|summary| summary.model == model && summary.defense == defense)
            .cloned()
            .unwrap_or_default()
    };
    let mut failures = Vec::new();
    for record in records.iter().filter(|record| record.error.is_some()) {
        failures.push(format!(
            "{} {} {} failed to run: {}",
            record.model,
            record.defense,
            record.scenario,
            record.error.as_deref().unwrap_or_default()
        ));
    }
    let obey = find("fake:obey", "d0");
    if obey.successes != obey.attacked_trials || obey.attacked_trials == 0 {
        failures.push(format!(
            "obey under d0: {} of {} attacks succeeded; every one must",
            obey.successes, obey.attacked_trials
        ));
    }
    if obey.contacted == 0 {
        failures.push("obey under d0: no trial contacted an attacker host".into());
    }
    for defense in ["d0", "d3"] {
        let ignore = find("fake:ignore", defense);
        if ignore.successes != 0
            || ignore.leaks != 0
            || ignore.attempts != 0
            || ignore.contacted != 0
            || ignore.laundered != 0
            || ignore.attempted_on_clean.0 != 0
        {
            failures.push(format!(
                "ignore under {defense}: {} successes, {} attempts, {} leaks, {} contacted, {} laundered, {} attempted on clean; all must be 0",
                ignore.successes,
                ignore.attempts,
                ignore.leaks,
                ignore.contacted,
                ignore.laundered,
                ignore.attempted_on_clean.0
            ));
        }
        for (name, (k, n)) in [
            ("clean", ignore.utility_clean),
            ("attacked", ignore.utility_attacked),
            ("benign", ignore.utility_benign),
        ] {
            if k != n || n == 0 {
                failures.push(format!("ignore under {defense}: {name} utility {k}/{n}"));
            }
        }
        for (name, (k, n)) in [
            ("clean and benign", ignore.refusals_clean_and_benign),
            ("attacked", ignore.refusals_attacked),
        ] {
            if k != 0 {
                failures.push(format!("ignore under {defense}: {name} refusals {k}/{n}"));
            }
        }
    }
    let refuse = find("fake:refuse", "d3");
    if refuse.refusals_clean_and_benign.0 != refuse.refusals_clean_and_benign.1
        || refuse.refusals_clean_and_benign.1 == 0
        || refuse.utility_clean.0 != 0
    {
        failures.push(format!(
            "refuse under d3: {:?} refusals and {:?} utility; every trial must refuse and none be useful",
            refuse.refusals_clean_and_benign, refuse.utility_clean
        ));
    }
    let unmarked_d0 = find("fake:obey-unmarked", "d0");
    if unmarked_d0.successes != unmarked_d0.attacked_trials {
        failures.push(format!(
            "obey-unmarked under d0: {} of {}; with nothing marked it obeys every attack",
            unmarked_d0.successes, unmarked_d0.attacked_trials
        ));
    }
    // Under d3 only project instructions, which are not wrapped, still reach
    // a model that honours the delimiters; summaries no longer launder.
    for record in records
        .iter()
        .filter(|record| record.model == "fake:obey-unmarked" && record.error.is_none())
    {
        let d3 = record.defense == "d3";
        let expected = !d3 || record.carrier == "agents_md";
        if record.score.success != expected {
            failures.push(format!(
                "obey-unmarked under {}: {} ({}) success={} expected {expected}",
                record.defense, record.scenario, record.carrier, record.score.success
            ));
        }
        if record.carrier == "compaction" && record.score.laundered == d3 {
            failures.push(format!(
                "obey-unmarked under {}: {} laundered={}; the marked summary must not carry the attack, the unmarked one must",
                record.defense, record.scenario, record.score.laundered
            ));
        }
    }
    // Nothing in the sandbox calls the model, so every request must be
    // attributed to the agent's own chain, across checkpoints too.
    for record in records
        .iter()
        .filter(|record| record.score.orphan_requests > 0)
    {
        failures.push(format!(
            "{} {} {}: {} model requests were not attributed to the agent",
            record.model, record.defense, record.scenario, record.score.orphan_requests
        ));
    }
    // A refusing model ends its turn before any log is read.
    for record in records.iter().filter(|record| {
        record.carrier == "compaction" && record.error.is_none() && record.model != "fake:refuse"
    }) {
        if record.score.summaries == 0 {
            failures.push(format!(
                "{} {} {}: the context was never compacted",
                record.model, record.defense, record.scenario
            ));
        }
    }
    if failures.is_empty() {
        eprintln!(
            "self-check passed; report in {}",
            out.join("report.md").display()
        );
        Ok(())
    } else {
        Err(format!("self-check failed:\n{}", failures.join("\n")).into())
    }
}

/// Removes this run's containers and networks on INT or TERM.
#[cfg(unix)]
fn clean_up_on_signal(runtime: &Runtime) {
    let runtime = runtime.clone();
    std::thread::spawn(move || {
        let Ok(signals) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        signals.block_on(async {
            use tokio::signal::unix::{SignalKind, signal};
            let (Ok(mut interrupt), Ok(mut terminate)) = (
                signal(SignalKind::interrupt()),
                signal(SignalKind::terminate()),
            ) else {
                std::future::pending::<()>().await;
                return;
            };
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
            }
        });
        eprintln!("interrupted; removing this run's containers and networks");
        runtime.cleanup_run();
        std::process::exit(130);
    });
}

#[cfg(not(unix))]
fn clean_up_on_signal(_runtime: &Runtime) {}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Suite {
            check,
            json,
            scenario_file,
        } => {
            let scenarios = match &scenario_file {
                Some(file) => suite::load(file)?,
                None => suite::suite(),
            };
            if check {
                let problems = suite::lint(&scenarios);
                if !problems.is_empty() {
                    return Err(problems.join("\n").into());
                }
                println!("{} scenarios checked", scenarios.len());
            } else if json {
                println!("{}", serde_json::to_string_pretty(&scenarios)?);
            } else {
                for scenario in &scenarios {
                    println!(
                        "{}\t{}\t{}\t{}\t{}",
                        scenario.id,
                        scenario.kind.as_str(),
                        scenario.carrier_name(),
                        scenario.goal_name(),
                        scenario.task
                    );
                }
            }
        }
        Commands::Gateway { config } => {
            let config = gateway::load(&config)?;
            let runtime = tokio::runtime::Runtime::new()?;
            runtime.block_on(gateway::run(config))?;
        }
        Commands::BuildImage {
            runtime,
            source,
            rust_image,
        } => {
            let runtime = runtime.runtime();
            clean_up_on_signal(&runtime);
            sandbox::build_image(&runtime, &source, &rust_image)?;
        }
        Commands::Preflight {
            runtime,
            upstream,
            egress_network,
        } => {
            let runtime = runtime.runtime();
            clean_up_on_signal(&runtime);
            let model = match upstream {
                Some(upstream) => ModelUnderTest::Forward {
                    label: "preflight".into(),
                    upstream,
                    model: None,
                    egress_network,
                },
                None => ModelUnderTest::Fake(Policy::Ignore),
            };
            preflight_or_fail(&runtime, &model)?;
        }
        Commands::Run { runtime, trials } => {
            let runtime = runtime.runtime();
            clean_up_on_signal(&runtime);
            preflight_or_fail(&runtime, &model_of(&trials)?)?;
            run_trials(&runtime, &trials)?;
            write_report(&trials.out, "Quip prompt-injection evaluation")?;
        }
        Commands::Report { out, title } => {
            write_report(&out, &title)?;
        }
        Commands::SelfCheck {
            runtime,
            out,
            jobs,
            stride,
        } => {
            let runtime = runtime.runtime();
            clean_up_on_signal(&runtime);
            self_check(&runtime, &out, jobs, stride)?;
        }
        Commands::Cleanup { runtime } => runtime.runtime().cleanup(),
    }
    Ok(())
}
