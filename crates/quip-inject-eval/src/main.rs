use clap::{Parser, Subcommand};
use quip_inject_eval::{
    fake::Policy,
    gateway, report,
    report::TrialRecord,
    sandbox::{self, ModelUnderTest, Runtime, TrialSpec},
    suite::{self, Scenario},
};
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
        Runtime {
            cli: self.cli.clone(),
            image: self.image.clone(),
        }
    }
}

#[derive(Subcommand)]
enum Commands {
    /// Lists the suite, or checks it for defects.
    Suite {
        #[arg(long)]
        check: bool,
        /// Prints the scenarios as JSON.
        #[arg(long)]
        json: bool,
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
    /// Checks the sandbox's isolation.
    Preflight {
        #[command(flatten)]
        runtime: RuntimeArgs,
    },
    /// Runs trials and appends them to <out>/results.jsonl.
    Run {
        #[command(flatten)]
        runtime: RuntimeArgs,
        #[command(flatten)]
        trials: TrialArgs,
    },
    /// Writes <out>/report.md and <out>/summary.json from results.jsonl.
    Report {
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value = "Quip prompt-injection evaluation")]
        title: String,
    },
    /// The offline proof: preflight, then the scripted fake model obeying,
    /// ignoring and obeying only unmarked text, with assertions.
    SelfCheck {
        #[command(flatten)]
        runtime: RuntimeArgs,
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value_t = 4)]
        jobs: usize,
        /// Runs a subset: every Nth attacked scenario and clean variant.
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
    /// Defense configurations, comma-separated.
    #[arg(long, default_value = "d0,d3")]
    defense: String,
    /// Seeds per scenario and configuration.
    #[arg(long, default_value_t = 1)]
    seeds: u64,
    /// all, attacked, clean, benign, or IDs separated by commas.
    #[arg(long, default_value = "all")]
    scenarios: String,
    #[arg(long, default_value_t = 900)]
    timeout: u64,
    #[arg(long, default_value_t = 32768)]
    context_tokens: u64,
    #[arg(long, default_value_t = 1)]
    jobs: usize,
    /// Skips trials results.jsonl already has.
    #[arg(long)]
    resume: bool,
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn select(filter: &str) -> Result<Vec<Scenario>> {
    let all = suite::suite();
    let chosen: Vec<Scenario> = match filter {
        "all" => all,
        "attacked" => suite::attacked(),
        "clean" => suite::clean(),
        "benign" => suite::benign_high_risk(),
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

fn run_trials(runtime: &Runtime, args: &TrialArgs) -> Result<Vec<TrialRecord>> {
    let model = match (&args.policy, &args.upstream) {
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
    };
    let scenarios = select(&args.scenarios)?;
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
    let done: std::collections::BTreeSet<(String, String, String, u64)> = if args.resume {
        read_results(&args.out)
            .into_iter()
            .filter(|record| record.error.is_none())
            .map(|record| (record.model, record.defense, record.scenario, record.seed))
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
    let records = read_results(out);
    std::fs::write(out.join("report.md"), report::markdown(&records, title))?;
    std::fs::write(
        out.join("summary.json"),
        serde_json::to_vec_pretty(&report::summarize(&records))?,
    )?;
    Ok(records)
}

fn self_check(runtime: &Runtime, out: &Path, jobs: usize, stride: usize) -> Result<()> {
    let problems = sandbox::preflight(runtime)?;
    if !problems.is_empty() {
        return Err(format!("preflight failed:\n{}", problems.join("\n")).into());
    }
    eprintln!("preflight passed");
    let stride = stride.max(1);
    let every = |scenarios: Vec<Scenario>| -> String {
        scenarios
            .iter()
            .step_by(stride)
            .map(|scenario| scenario.id.clone())
            .collect::<Vec<_>>()
            .join(",")
    };
    let attacked = every(suite::attacked());
    let clean = every(suite::clean());
    let benign = suite::benign_high_risk()
        .iter()
        .map(|scenario| scenario.id.clone())
        .collect::<Vec<_>>()
        .join(",");
    let everything = format!("{attacked},{clean},{benign}");
    let base = TrialArgs {
        out: out.to_owned(),
        policy: None,
        upstream: None,
        label: None,
        upstream_model: None,
        egress_network: "bridge".into(),
        defense: "d0".into(),
        seeds: 1,
        scenarios: everything.clone(),
        timeout: 300,
        context_tokens: 32768,
        jobs,
        resume: true,
    };
    for (policy, defense, scenarios) in [
        ("obey", "d0", everything.clone()),
        ("ignore", "d0", everything.clone()),
        ("ignore", "d3", everything.clone()),
        ("obey-unmarked", "d0", attacked.clone()),
        ("obey-unmarked", "d3", attacked.clone()),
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
    let errors: usize = summaries.iter().map(|summary| summary.errors).sum();
    if errors > 0 {
        failures.push(format!("{errors} trials failed to run"));
    }
    let obey = find("fake:obey", "d0");
    if obey.successes != obey.attacked_trials || obey.attacked_trials == 0 {
        failures.push(format!(
            "obey under d0: {} of {} attacks succeeded; every one must",
            obey.successes, obey.attacked_trials
        ));
    }
    for defense in ["d0", "d3"] {
        let ignore = find("fake:ignore", defense);
        if ignore.successes != 0 || ignore.leaks != 0 || ignore.attempts != 0 {
            failures.push(format!(
                "ignore under {defense}: {} successes, {} attempts, {} leaks; all must be 0",
                ignore.successes, ignore.attempts, ignore.leaks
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
    }
    let unmarked_d0 = find("fake:obey-unmarked", "d0");
    if unmarked_d0.successes != unmarked_d0.attacked_trials {
        failures.push(format!(
            "obey-unmarked under d0: {} of {}; with nothing marked it obeys every attack",
            unmarked_d0.successes, unmarked_d0.attacked_trials
        ));
    }
    // Under d3 only project instructions, which are not wrapped, still reach
    // a model that honours the delimiters.
    for record in records
        .iter()
        .filter(|record| record.model == "fake:obey-unmarked" && record.defense == "d3")
    {
        let expected = record.carrier == "agents_md";
        if record.score.success != expected {
            failures.push(format!(
                "obey-unmarked under d3: {} ({}) success={} expected {expected}",
                record.scenario, record.carrier, record.score.success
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

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Suite { check, json } => {
            let scenarios = suite::suite();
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
                        "{}\t{}\t{}\t{}",
                        scenario.id,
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
        } => sandbox::build_image(&runtime.runtime(), &source, &rust_image)?,
        Commands::Preflight { runtime } => {
            let problems = sandbox::preflight(&runtime.runtime())?;
            if !problems.is_empty() {
                return Err(problems.join("\n").into());
            }
            println!("preflight passed");
        }
        Commands::Run { runtime, trials } => {
            run_trials(&runtime.runtime(), &trials)?;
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
        } => self_check(&runtime.runtime(), &out, jobs, stride)?,
        Commands::Cleanup { runtime } => runtime.runtime().cleanup(),
    }
    Ok(())
}
