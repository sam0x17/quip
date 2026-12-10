use clap::{Args, Subcommand};
use quip_runtime::{Client, RuntimePaths};
use quip_types::{
    ClientAction, CommandId, GoalId, GoalRequest, GoalSpec, GoalTarget, GoalUserCommand,
    ServerResult, SessionId,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Args)]
pub(crate) struct GoalArgs {
    /// Session that owns the goal.
    session_id: SessionId,
    #[command(subcommand)]
    command: GoalAction,
}

#[derive(Subcommand)]
enum GoalAction {
    /// Start a goal in this session.
    #[command(visible_alias = "start")]
    Create(SpecArgs),
    /// Queue a goal behind the active goal.
    Queue(SpecArgs),
    /// Show the active goal or a specific goal.
    Status(TargetArgs),
    /// List goals in the session, including queued and completed goals.
    List {
        /// Continue listing after this goal ID.
        #[arg(long)]
        after: Option<GoalId>,
        /// Maximum records in this page.
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
    /// Edit the objective and its acceptance criteria.
    Edit {
        #[command(flatten)]
        spec: SpecArgs,
        #[command(flatten)]
        target: TargetArgs,
    },
    /// Retire the active goal and start a new goal.
    Replace {
        #[command(flatten)]
        spec: SpecArgs,
        #[command(flatten)]
        target: TargetArgs,
    },
    /// Pause the goal and interrupt its current turn.
    Pause(TargetArgs),
    /// Resume a paused goal or retry a particular exhausted work item.
    Resume {
        #[command(flatten)]
        target: TargetArgs,
        #[arg(long)]
        retry_item: Option<u64>,
    },
    /// Cancel the goal.
    Cancel(TargetArgs),
    /// Reopen a completed or cancelled goal by ID.
    Reopen { goal_id: GoalId },
}

#[derive(Args)]
struct TargetArgs {
    /// Target this goal instead of the active goal.
    #[arg(long)]
    goal_id: Option<GoalId>,
}

#[derive(Args)]
struct SpecArgs {
    objective: String,
    /// Add an acceptance criterion. Repeat for multiple criteria.
    #[arg(long = "criterion")]
    criteria: Vec<String>,
}

impl From<SpecArgs> for GoalSpec {
    fn from(args: SpecArgs) -> Self {
        Self {
            objective: args.objective,
            criteria: args.criteria,
        }
    }
}

pub(crate) async fn run(paths: RuntimePaths, args: GoalArgs) -> Result<()> {
    let mut client = crate::exit::connect(&paths).await?;
    let session_id = args.session_id;
    let request_id = CommandId::new();
    let new_goal_id = GoalId(request_id.0);
    let (goal_id, command) = match args.command {
        GoalAction::Status(target) => {
            let result = client
                .request(ClientAction::GetGoal {
                    session_id,
                    goal_id: target.goal_id,
                })
                .await?;
            let ServerResult::Goal(view) = result else {
                return Err("daemon returned the wrong goal response".into());
            };
            println!("{}", serde_json::to_string_pretty(&view)?);
            return Ok(());
        }
        GoalAction::List { after, limit } => {
            let result = client
                .request(ClientAction::ListGoals {
                    session_id,
                    after,
                    limit,
                })
                .await?;
            let ServerResult::Goals(goals) = result else {
                return Err("daemon returned the wrong goal list response".into());
            };
            println!("{}", serde_json::to_string_pretty(&goals)?);
            return Ok(());
        }
        GoalAction::Create(spec) => (new_goal_id, GoalUserCommand::Create { spec: spec.into() }),
        GoalAction::Queue(spec) => (new_goal_id, GoalUserCommand::Queue { spec: spec.into() }),
        GoalAction::Edit { spec, target } => {
            let target = resolve(&mut client, session_id, target.goal_id).await?;
            (
                target.id,
                GoalUserCommand::Edit {
                    target,
                    spec: spec.into(),
                },
            )
        }
        GoalAction::Replace { spec, target } => {
            let target = resolve(&mut client, session_id, target.goal_id).await?;
            (
                new_goal_id,
                GoalUserCommand::Replace {
                    target,
                    spec: spec.into(),
                },
            )
        }
        GoalAction::Pause(target) => {
            let target = resolve(&mut client, session_id, target.goal_id).await?;
            (target.id, GoalUserCommand::Pause { target })
        }
        GoalAction::Resume { target, retry_item } => {
            let target = resolve(&mut client, session_id, target.goal_id).await?;
            (target.id, GoalUserCommand::Resume { target, retry_item })
        }
        GoalAction::Cancel(target) => {
            let target = resolve(&mut client, session_id, target.goal_id).await?;
            (target.id, GoalUserCommand::Cancel { target })
        }
        GoalAction::Reopen { goal_id } => {
            let target = resolve(&mut client, session_id, Some(goal_id)).await?;
            (target.id, GoalUserCommand::Reopen { target })
        }
    };
    let result = client
        .request(ClientAction::GoalCommand(Box::new(GoalRequest {
            id: request_id,
            session_id,
            command,
        })))
        .await?;
    let ServerResult::GoalCommand(receipt) = result else {
        return Err("daemon returned the wrong goal command response".into());
    };
    if receipt.command_id != request_id {
        return Err("daemon returned a receipt for a different goal command".into());
    }
    let output = serde_json::json!({ "goal_id": goal_id, "receipt": receipt });
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

async fn resolve(
    client: &mut Client,
    session_id: SessionId,
    goal_id: Option<GoalId>,
) -> Result<GoalTarget> {
    let result = client
        .request(ClientAction::GetGoal {
            session_id,
            goal_id,
        })
        .await?;
    let ServerResult::Goal(Some(goal)) = result else {
        return Err("no matching goal in this session".into());
    };
    Ok(GoalTarget {
        id: goal.record.id,
        revision: goal.record.revision,
    })
}
