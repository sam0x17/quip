use clap::{Args, Subcommand};
use quip_runtime::{Client, RuntimeError, RuntimePaths};
use quip_types::{
    Billing, ChatModelState, ClientAction, CommandId, ErrorCode, GoalId, GoalRequest, GoalSpec,
    GoalTarget, GoalUserCommand, ServerResult, SessionId,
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
    #[command(visible_alias = "clear")]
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
    let (goal_id, mut command) = match args.command {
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
            let (target, stopped) =
                resolve_with_turn(&mut client, session_id, target.goal_id).await?;
            let command = match stopped {
                Some(lease) => GoalUserCommand::ResumeAfterChat {
                    target,
                    retry_item,
                    lease,
                },
                None => GoalUserCommand::Resume { target, retry_item },
            };
            (target.id, command)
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
    let mut refreshes = 0;
    let result = loop {
        let sent = client
            .request(ClientAction::GoalCommand(Box::new(GoalRequest {
                id: request_id,
                session_id,
                command: command.clone(),
            })))
            .await;
        match sent {
            Err(RuntimeError::Remote(error))
                if error.code == ErrorCode::Conflict && refreshes < STOP_REFRESHES =>
            {
                match refreshed(&mut client, session_id, &command).await? {
                    Some(current) => {
                        command = current;
                        refreshes += 1;
                    }
                    None => return Err(RuntimeError::Remote(error).into()),
                }
            }
            sent => break sent?,
        }
    };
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

/// How many times a pause or cancel goes again to a goal that moved on.
const STOP_REFRESHES: u32 = 4;

/// `command` aimed at the goal's current revision, when it is a pause or a
/// cancel refused because the goal moved on since it was read. The command
/// line reads the revision itself, just before the command, and shows it to
/// no one, while a running goal advances it at every attempt. A stop means
/// the same at any revision of its goal, so it goes again to the same goal;
/// the goal's state now decides whether it applies. `None` for another
/// command, whose meaning can depend on what the goal was, and when the
/// goal has not moved on, so the refusal had another reason.
async fn refreshed(
    client: &mut Client,
    session_id: SessionId,
    command: &GoalUserCommand,
) -> Result<Option<GoalUserCommand>> {
    let (GoalUserCommand::Pause { target } | GoalUserCommand::Cancel { target }) = command else {
        return Ok(None);
    };
    let current = resolve(client, session_id, Some(target.id)).await?;
    if current.revision == target.revision {
        return Ok(None);
    }
    Ok(Some(match command {
        GoalUserCommand::Pause { .. } => GoalUserCommand::Pause { target: current },
        _ => GoalUserCommand::Cancel { target: current },
    }))
}

async fn resolve(
    client: &mut Client,
    session_id: SessionId,
    goal_id: Option<GoalId>,
) -> Result<GoalTarget> {
    Ok(resolve_with_turn(client, session_id, goal_id).await?.0)
}

async fn resolve_with_turn(
    client: &mut Client,
    session_id: SessionId,
    goal_id: Option<GoalId>,
) -> Result<(GoalTarget, Option<quip_types::RunLease>)> {
    let result = client
        .request(ClientAction::GetGoal {
            session_id,
            goal_id,
        })
        .await?;
    let ServerResult::Goal(Some(goal)) = result else {
        return Err("no matching goal in this session".into());
    };
    Ok((
        GoalTarget {
            id: goal.record.id,
            revision: goal.record.revision,
        },
        goal.stopped_chat_turn,
    ))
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
            turn_preferences: None,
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
            switch_effort: Default::default(),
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

#[cfg(test)]
mod retry_tests {
    use super::*;
    use quip_types::{
        BlobRef, GoalCheckpoint, GoalOperationOutcome, GoalRecord, GoalSlot, GoalStatusKind,
        GoalView, ProtocolError,
    };
    use std::sync::{Arc, Mutex};

    fn view(id: GoalId, session_id: SessionId, revision: u64) -> ServerResult {
        ServerResult::Goal(Some(Box::new(GoalView {
            stopped_chat_turn: None,
            record: GoalRecord {
                id,
                session_id,
                revision,
                slot: GoalSlot::Active,
                queue_order: None,
                checkpoint: GoalCheckpoint {
                    controller_revision: revision,
                    status: GoalStatusKind::Running,
                    wake_at: None,
                    attempt: None,
                    state: BlobRef {
                        sha256: "00".repeat(32),
                        byte_length: 0,
                        media_type: "application/json".into(),
                    },
                },
            },
            spec: GoalSpec {
                objective: "keep going".into(),
                criteria: Vec::new(),
            },
            reason: None,
            work_items: Vec::new(),
        })))
    }

    /// A daemon whose goal is at `revision`, which advances by one after
    /// each status read while `advancing`, as a running goal's attempts do
    /// between a read and a command. A command must name the revision the
    /// goal is at, or it is refused as the daemon refuses it.
    fn moving_goal(
        paths: &RuntimePaths,
        id: GoalId,
        revision: Arc<Mutex<u64>>,
        advancing: usize,
    ) -> tokio::task::JoinHandle<Vec<ClientAction>> {
        let mut reads = 0;
        crate::fake_daemon::serve(paths, move |action| {
            let mut current = revision.lock().unwrap();
            match action {
                ClientAction::GetGoal { session_id, .. } => {
                    let answer = view(id, *session_id, *current);
                    if reads < advancing {
                        *current += 1;
                    }
                    reads += 1;
                    Ok(answer)
                }
                ClientAction::GoalCommand(request) => {
                    let (GoalUserCommand::Pause { target }
                    | GoalUserCommand::Cancel { target }
                    | GoalUserCommand::Edit { target, .. }) = &request.command
                    else {
                        panic!("unexpected command {request:?}");
                    };
                    if target.revision != *current {
                        return Err(ProtocolError::new(
                            ErrorCode::Conflict,
                            "conflict: goal changed; refresh its status and retry",
                        ));
                    }
                    *current += 1;
                    Ok(ServerResult::GoalCommand(GoalOperationOutcome {
                        command_id: request.id,
                        first_event: 1,
                        last_event: 1,
                    }))
                }
                other => panic!("unexpected request {other:?}"),
            }
        })
    }

    /// The revisions the commands named, in order, and the goals the status
    /// reads asked for.
    fn sent(asked: &[ClientAction]) -> (Vec<u64>, Vec<Option<GoalId>>) {
        let mut revisions = Vec::new();
        let mut reads = Vec::new();
        for action in asked {
            match action {
                ClientAction::GetGoal { goal_id, .. } => reads.push(*goal_id),
                ClientAction::GoalCommand(request) => match &request.command {
                    GoalUserCommand::Pause { target }
                    | GoalUserCommand::Cancel { target }
                    | GoalUserCommand::Edit { target, .. } => revisions.push(target.revision),
                    _ => unreachable!(),
                },
                _ => unreachable!(),
            }
        }
        (revisions, reads)
    }

    /// A goal that runs on between the command line's read and its pause
    /// or cancel is paused or cancelled at the revision it reached, and the
    /// command goes again to the goal it read first, not to whichever goal
    /// is active then.
    #[tokio::test]
    async fn a_stop_goes_again_to_the_same_goal_when_it_moved_on() {
        for stop in [
            GoalAction::Pause(TargetArgs { goal_id: None }),
            GoalAction::Cancel(TargetArgs { goal_id: None }),
        ] {
            let (_root, paths) = crate::fake_daemon::paths();
            let id = GoalId::new();
            let session_id = SessionId::new();
            let daemon = moving_goal(&paths, id, Arc::new(Mutex::new(4)), 2);
            let args = GoalArgs {
                session_id,
                command: stop,
            };
            run(paths.clone(), args).await.unwrap();
            let (revisions, reads) = sent(&daemon.await.unwrap());
            assert_eq!(revisions, [4, 5, 6]);
            assert_eq!(reads, [None, Some(id), Some(id)]);
        }
    }

    /// A stop refused while the goal stayed where it was read is refused
    /// for another reason, and is not sent again; nor is a goal that keeps
    /// moving on followed for ever. An edit is never sent again.
    #[tokio::test]
    async fn only_a_stop_to_a_goal_that_moved_on_goes_again_and_only_a_few_times() {
        let (_root, paths) = crate::fake_daemon::paths();
        let id = GoalId::new();
        let revision = Arc::new(Mutex::new(4));
        let session_id = SessionId::new();
        // The goal is at 4 but refuses the command as if it were not.
        let refusing = crate::fake_daemon::serve(&paths, move |action| match action {
            ClientAction::GetGoal { session_id, .. } => Ok(view(id, *session_id, 4)),
            ClientAction::GoalCommand(_) => Err(ProtocolError::new(
                ErrorCode::Conflict,
                "conflict: goal command ID was already used with another request",
            )),
            other => panic!("unexpected request {other:?}"),
        });
        let args = GoalArgs {
            session_id,
            command: GoalAction::Cancel(TargetArgs { goal_id: None }),
        };
        let refused = run(paths.clone(), args).await.unwrap_err();
        assert!(refused.to_string().contains("already used"), "{refused}");
        let (revisions, reads) = sent(&refusing.await.unwrap());
        assert_eq!(revisions, [4]);
        assert_eq!(reads, [None, Some(id)]);

        let (_root, paths) = crate::fake_daemon::paths();
        let daemon = moving_goal(&paths, id, revision.clone(), usize::MAX);
        let args = GoalArgs {
            session_id,
            command: GoalAction::Pause(TargetArgs { goal_id: Some(id) }),
        };
        let refused = run(paths.clone(), args).await.unwrap_err();
        assert!(refused.to_string().contains("goal changed"), "{refused}");
        let (revisions, _) = sent(&daemon.await.unwrap());
        assert_eq!(revisions.len(), 1 + STOP_REFRESHES as usize);

        let (_root, paths) = crate::fake_daemon::paths();
        *revision.lock().unwrap() = 4;
        let daemon = moving_goal(&paths, id, revision, 1);
        let args = GoalArgs {
            session_id,
            command: GoalAction::Edit {
                spec: SpecArgs {
                    objective: "keep going further".into(),
                    criteria: Vec::new(),
                },
                target: TargetArgs { goal_id: None },
            },
        };
        let refused = run(paths.clone(), args).await.unwrap_err();
        assert!(refused.to_string().contains("goal changed"), "{refused}");
        let (revisions, reads) = sent(&daemon.await.unwrap());
        assert_eq!(revisions, [4]);
        assert_eq!(reads, [None]);
    }
}
