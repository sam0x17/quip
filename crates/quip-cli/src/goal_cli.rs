use clap::{Args, Subcommand};
use quip_runtime::{Client, RuntimePaths};
use quip_types::{
    Billing, ChatModelState, ClientAction, CommandId, GoalId, GoalRequest, GoalSpec, GoalTarget,
    GoalUserCommand, ServerResult, SessionId,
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
    let starts = matches!(
        args.command,
        GoalAction::Create(_) | GoalAction::Queue(_) | GoalAction::Replace { .. }
    );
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
            spend_notice(&mut client, session_id).await;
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
    if starts {
        spend_notice(&mut client, session_id).await;
    }
    Ok(())
}

/// Names the external model an unattended goal spends on (EP §7.5), on
/// standard error so the JSON on standard output stays parseable. Nothing
/// for a local model or a free endpoint, or when the chat's models cannot
/// be read.
async fn spend_notice(client: &mut Client, session_id: SessionId) {
    if let Ok(ServerResult::ChatModels(state)) = client
        .request(ClientAction::GetChatModels { session_id })
        .await
        && let Some(notice) = goal_notice(&state)
    {
        eprintln!("{notice}");
    }
}

fn goal_notice(state: &ChatModelState) -> Option<String> {
    let model = state
        .models
        .iter()
        .find(|model| model.id == state.display.model)?;
    let external = model.external.as_ref()?;
    // A Claude subscription on the Claude-session transport draws on the
    // plan's usage limits, not metered usage (CT §13, §16).
    let subscription = state.providers.iter().any(|status| {
        status.provider_id == external.provider_id
            && status.transport.as_ref().is_some_and(|transport| {
                transport.transport == "claude-session"
                    && matches!(transport.kind.as_str(), "subscription" | "setup_token")
            })
    });
    match external.billing {
        _ if subscription => Some(format!(
            "Goal runs on {} {} through the Claude-session transport (your Claude plan's usage \
             limits)",
            model.provider,
            model.label()
        )),
        Billing::Metered | Billing::Unknown => Some(format!(
            "Goal runs on {} {} (metered API usage)",
            model.provider,
            model.label()
        )),
        Billing::Free => None,
    }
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

#[cfg(test)]
mod notice_tests {
    use super::*;
    use quip_types::{ChatModel, ChatModelPreferences, DisplayProfile, ExternalModelInfo};

    #[test]
    fn a_goal_on_a_billed_external_model_names_it_once() {
        let external = |billing| ExternalModelInfo {
            provider_id: quip_types::ExternalProviderId::Claude,
            wire_model: "claude-opus-5-5".into(),
            api_window: 1_000_000,
            efforts: Vec::new(),
            default_effort: None,
            image_tier: None,
            billing,
            endpoint_label: "llm-gateway.example.com".into(),
            via: None,
            untested: false,
        };
        let state = |model: ChatModel| ChatModelState {
            session_id: SessionId::new(),
            preferences: ChatModelPreferences::default(),
            display: DisplayProfile {
                model: model.id.clone(),
                thinking: "medium".into(),
                context_tokens: 400_000,
                automatic_compaction: true,
                context_policy: None,
            },
            models: vec![model],
            context_limit: 0,
            context_choices: Vec::new(),
            context_reason: String::new(),
            context_hint: String::new(),
            context_conservative: false,
            default_thinking: None,
            thinking_default: None,
            switch_thinking: Default::default(),
            providers: Vec::new(),
        };
        let claude = |billing| ChatModel {
            id: "claude/claude-opus-5-5".into(),
            name: "Claude Opus 5.5".into(),
            provider: "Claude".into(),
            display_id: Some("claude-opus-5-5".into()),
            external: Some(external(billing)),
            ..ChatModel::default()
        };
        for billing in [Billing::Metered, Billing::Unknown] {
            assert_eq!(
                goal_notice(&state(claude(billing))).as_deref(),
                Some("Goal runs on Claude claude-opus-5-5 (metered API usage)")
            );
        }
        assert_eq!(goal_notice(&state(claude(Billing::Free))), None);
        // On the Claude-session transport a subscription's plan limits are
        // named instead.
        let mut session = state(claude(Billing::Unknown));
        session.providers = vec![quip_types::ProviderStatus {
            provider_id: quip_types::ExternalProviderId::Claude,
            state: quip_types::ProviderState::Ready,
            code: String::new(),
            guidance: String::new(),
            credentials: Vec::new(),
            endpoint: "Claude session".into(),
            transport: Some(quip_types::ProviderTransport {
                transport: "claude-session".into(),
                kind: "subscription".into(),
                login: "Claude subscription".into(),
                plan_usage: None,
            }),
        }];
        assert_eq!(
            goal_notice(&session).as_deref(),
            Some(
                "Goal runs on Claude claude-opus-5-5 through the Claude-session transport (your \
                 Claude plan's usage limits)"
            )
        );
        let local = ChatModel {
            id: "qwen4".into(),
            ..ChatModel::default()
        };
        assert_eq!(goal_notice(&state(local)), None);
    }
}
