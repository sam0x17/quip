//! `quip probe`: what a capacity probe would decide on this host.

use clap::Args;
use quip_runtime::{
    RuntimePaths, Settings, SettingsError, SettingsStore,
    capacity::{
        host::{EligibilityOptions, HostFacts, NvidiaSmi},
        plan::{PlanContext, ProbePlan},
    },
    engine::runs_managed_llama,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Args)]
pub(crate) struct ProbeArgs {
    /// Print the host facts, eligibility, receipt state, pins and predicted
    /// decision without starting the daemon or an engine.
    #[arg(long)]
    plan: bool,
    /// Print the plan as JSON.
    #[arg(long, requires = "plan")]
    json: bool,
}

pub(crate) fn run(paths: &RuntimePaths, args: &ProbeArgs) -> Result<()> {
    if !args.plan {
        return Err("this release plans capacity but does not measure it yet; \
                    run `quip probe --plan`"
            .into());
    }
    let settings = match SettingsStore::open(&paths.config)?.load() {
        Ok(snapshot) => snapshot.settings,
        Err(SettingsError::Missing) => Settings::default(),
        Err(error) => return Err(error.into()),
    };
    // The facts this process reads once, as every capacity record lookup in
    // it does.
    let facts = HostFacts::current();
    let gpus = NvidiaSmi::system();
    let plan = ProbePlan::build(&PlanContext {
        settings: &settings,
        state_dir: &paths.state,
        config_dir: &paths.config,
        facts,
        gpus: &gpus,
        options: EligibilityOptions::default(),
        quip_process: &|pid| runs_managed_llama(&paths.state, pid),
    });
    if args.json {
        println!("{}", serde_json::to_string_pretty(&plan)?);
    } else {
        print!("{}", plan.render());
    }
    Ok(())
}
