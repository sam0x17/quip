//! Select an existing measurement. Only the daemon can change settings.
//! An older daemon must reject the new command without starting a probe.

use super::{
    CapacityClient, CapacityCommand, CapacityPhase, CapacityStart, Clock, CtrlC, DaemonCapacity,
    Interrupts, Output, Result, RuntimePaths, SystemClock, exit_code, finish, follow_run, grouped,
    parse_wait, refused_as_busy,
};
use crate::exit::{CliExit, ExitCode};
use quip_runtime::capacity::{MacPlans, mac_plans};
use serde_json::json;
use std::{
    fmt,
    io::{self, IsTerminal},
    str::FromStr,
};

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Show the saved choice and measured options without starting the engine.
    Plans {
        /// Print the available plans as a single JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Ask the daemon to switch plans after running turns finish.
    Use(Use),
}

#[derive(clap::Args)]
pub(crate) struct Use {
    /// "automatic" or an exact ID from `quip capacity plans`, such as 2x65536.
    plan: Plan,
    /// Wait only for current model requests. Running turns may resume with the new limits.
    #[arg(long)]
    at_request_boundary: bool,
    /// How long to wait for work to finish, from 1s to 1h (default 10m).
    #[arg(long, value_name = "DURATION", value_parser = parse_wait)]
    wait: Option<u64>,
    /// Print progress and final status as JSON lines.
    #[arg(long)]
    json: bool,
}

#[derive(Clone, Copy)]
pub(super) struct Plan(Option<(u8, u64)>);

impl fmt::Display for Plan {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some((count, window)) => write!(out, "{count}x{window}"),
            None => out.write_str("automatic"),
        }
    }
}

impl FromStr for Plan {
    type Err = &'static str;

    fn from_str(id: &str) -> std::result::Result<Self, Self::Err> {
        if id == "automatic" {
            return Ok(Self(None));
        }
        if let Some((count, window)) = id.split_once('x')
            && let (Ok(count), Ok(window)) = (count.parse::<u8>(), window.parse::<u64>())
            && count > 1
            && window > 0
            && id == format!("{count}x{window}")
        {
            return Ok(Self(Some((count, window))));
        }
        Err("use automatic or a plan ID from `quip capacity plans`, such as 2x65536")
    }
}

pub(crate) async fn run(paths: &RuntimePaths, command: Command) -> Result<()> {
    let plans = mac_plans(paths)?;
    match command {
        Command::Plans { json } => {
            println!("{}", listing(&plans, json));
            Ok(())
        }
        Command::Use(args) => {
            let request = args.request(plans)?;
            let mut client = DaemonCapacity(crate::exit::connect(paths).await?);
            let terminal = io::stdout().is_terminal() && io::stderr().is_terminal();
            let mut output = Output::new(args.json, terminal);
            apply(
                request,
                &mut client,
                &mut output,
                SystemClock,
                CtrlC::listening(),
            )
            .await
        }
    }
}

pub(super) fn listing(plans: &MacPlans, json: bool) -> String {
    let saved = Plan(plans.saved);
    let available = plans.saved.is_none() || plans.saved == plans.fixed;
    if json {
        let mut choices = vec![json!({"id": "automatic", "window_tokens": plans.automatic})];
        if let Some((count, window)) = plans.fixed {
            choices.push(json!({
                "id": Plan(plans.fixed).to_string(),
                "sequences": count,
                "window_tokens": window,
            }));
        }
        return json!({
            "model": plans.model, "saved": saved.to_string(),
            "saved_verified": available, "plans": choices,
        })
        .to_string();
    }
    let note = if available {
        ""
    } else {
        " (no matching measurement)"
    };
    let mut text = format!(
        "{} · saved {saved}{note}\n  automatic  {} tokens",
        crate::terminal_safe(&plans.model),
        grouped(plans.automatic)
    );
    match plans.fixed {
        Some((count, window)) => text.push_str(&format!(
            "\n  {}  {count} concurrent requests, {} tokens each",
            Plan(plans.fixed),
            grouped(window)
        )),
        None => text.push_str("\nNo fixed plan has a matching measurement."),
    }
    text
}

impl Use {
    pub(super) fn request(&self, plans: MacPlans) -> Result<CapacityCommand> {
        let rows = self.plan.0;
        if rows.is_some() && rows != plans.fixed {
            let message = format!(
                "{} has no matching measurement. Run `quip capacity plans` for available choices.",
                self.plan
            );
            return Err(CliExit::new(ExitCode::Blocked, message).into());
        }
        if plans.saved == rows {
            return Err(CliExit::new(
                ExitCode::Blocked,
                format!(
                    "{} is already saved. Check the active limits with `quip status`.",
                    self.plan
                ),
            )
            .into());
        }
        Ok(CapacityCommand::ApplyPlan {
            revision: plans.stamp.revision,
            digest: plans.stamp.digest,
            model: plans.model,
            rows,
            start: if self.at_request_boundary {
                CapacityStart::RequestBoundary
            } else {
                CapacityStart::TurnBoundary
            },
            wait_seconds: self.wait,
        })
    }
}

// Submit exactly once. Never join a different client's run on a busy reply.
pub(super) async fn apply(
    request: CapacityCommand,
    client: &mut impl CapacityClient,
    output: &mut Output,
    clock: impl Clock,
    interrupts: impl Interrupts,
) -> Result<()> {
    let CapacityCommand::ApplyPlan { rows, .. } = &request else {
        return Err("expected a capacity plan change".into());
    };
    let plan = Plan(*rows);
    let accepted = match client.request(request).await {
        Err(error) if refused_as_busy(error.as_ref()) => {
            return Err(CliExit::new(ExitCode::Blocked, error.to_string()).into());
        }
        result => result?,
    };
    let run = accepted
        .run
        .as_ref()
        .ok_or("the daemon returned no plan change")?;
    output.changing_plan = Some(plan);
    output.line(&format!(
        "Changing capacity plan to {plan} (run {}).",
        run.run_id
    ))?;
    output.event(&accepted, clock.now())?;
    let status = if run.phase.is_finished() || run.phase == CapacityPhase::Unknown {
        output.finished(&accepted, None)?;
        accepted
    } else {
        follow_run(
            client,
            output,
            clock,
            interrupts,
            run.run_id.clone(),
            accepted.current,
            false,
        )
        .await?
    };
    finish(match status.run {
        Some(run) if run.phase != CapacityPhase::Proposed => exit_code(run.phase),
        _ => 1,
    })
}
