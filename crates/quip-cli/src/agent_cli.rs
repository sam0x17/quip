use clap::{Args, Subcommand, ValueEnum, value_parser};
use quip_runtime::{Client, RuntimeError, RuntimePaths};
use quip_types::*;
use std::time::Duration;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Args)]
pub(crate) struct AgentArgs {
    /// Acting chat or agent session ID.
    session_id: SessionId,
    #[command(subcommand)]
    command: AgentAction,
}

#[derive(Subcommand)]
enum AgentAction {
    /// Start a delegated agent in its assigned workspace.
    Spawn {
        objective: String,
        /// Give this agent an independent copy of the current chat's memory.
        #[arg(long)]
        inherit_memory: bool,
        #[arg(long)]
        name: Option<String>,
        /// Child model ID or alias. Omit to inherit the acting chat's model.
        #[arg(long)]
        model: Option<String>,
        /// Reasoning level for the child. Use max for the model's highest level.
        #[arg(long)]
        effort: Option<String>,
        /// Briefly explain the choice of model or effort.
        #[arg(long)]
        reason: Option<String>,
        /// Child window (default, full, or a decimal token count).
        #[arg(long)]
        context: Option<ContextRequest>,
        #[arg(long, value_enum)]
        workspace: Option<Workspace>,
        /// Narrow the assigned permissions with a JSON permission object. A
        /// field left out keeps the acting session's, within the workspace.
        #[arg(long, value_parser = parse_permissions)]
        permissions: Option<AgentPermissionRequest>,
        #[command(flatten)]
        request: RequestId,
    },
    /// List this session's direct agents, including completed ones.
    List {
        #[arg(long)]
        after: Option<AgentId>,
        #[command(flatten)]
        page: Page,
    },
    /// Show an agent's assignment and status. Defaults to the acting agent.
    Status { agent_id: Option<AgentId> },
    /// Read incoming mail and its user or agent provenance, including
    /// Quip's reminders of questions the chat has not answered. Each item
    /// shows when it was accepted and its state: pending, queued, held,
    /// deferred, staged, read, answered, or undelivered when its recipient
    /// was cancelled or deleted before reading it.
    #[command(visible_alias = "mail")]
    Inbox {
        #[arg(long, default_value_t = 0)]
        after: MailSequence,
        /// Only mail the chat's model has not read yet, and the questions it
        /// has not answered.
        #[arg(long)]
        unread: bool,
        /// Newest first.
        #[arg(long)]
        newest: bool,
        /// Only mail before this mailbox position, to page newest first.
        #[arg(long)]
        before: Option<MailSequence>,
        #[command(flatten)]
        page: Page,
    },
    /// Send a user-authored update, question, answer, or redirect.
    Send {
        recipient: AgentId,
        body: String,
        #[arg(long, value_enum, default_value = "update")]
        kind: MailType,
        #[arg(long)]
        reply_to: Option<MailId>,
        #[command(flatten)]
        request: RequestId,
    },
    /// Give a direct child another task or add guidance to its current task.
    FollowUp {
        agent_id: AgentId,
        objective: String,
        #[command(flatten)]
        request: RequestId,
    },
    /// Pause a direct child at its next boundary: its model stops and
    /// started tools finish. With --stop, also stop its turn now, as Esc
    /// does. A paused child still answers mail in one turn.
    #[command(visible_alias = "interrupt")]
    Pause {
        #[command(flatten)]
        target: RevisionTarget,
        /// Stop the child's turn now instead of at its boundary.
        #[arg(long)]
        stop: bool,
    },
    /// Resume a paused direct child.
    Resume(RevisionTarget),
    /// Cancel a direct child and its descendants.
    Cancel(RevisionTarget),
    /// Record the verified outcome of a tool call whose outcome is unknown
    /// in this session or a direct child: `reconcile <agent> [tool]
    /// succeeded|failed`. The tool may be omitted when only one is unknown.
    /// Nothing resumes; the agent reads a quiet notice.
    Reconcile {
        agent_id: AgentId,
        /// An optional tool invocation ID, then `succeeded` or `failed`.
        #[arg(num_args = 1..=2, required = true, value_names = ["TOOL", "OUTCOME"])]
        rest: Vec<String>,
    },
    /// Let update and status mail between this session and a direct child
    /// start turns again after an exchange of update-only turns stopped them,
    /// and let mail start a turn for a child whose last mail-started turn
    /// failed before it read its mail.
    Wake {
        agent_id: AgentId,
        #[command(flatten)]
        request: RequestId,
    },
    /// Wait for an agent to finish. Ctrl-C detaches from the wait.
    Wait {
        agent_id: Option<AgentId>,
        /// Stop waiting after this many seconds and exit with an error. The
        /// agent keeps running.
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<u64>,
    },
    /// Read recorded results for an agent, including checks and changed paths.
    Result { agent_id: Option<AgentId> },
    /// Fast-forward the parent checkout to the recorded child work.
    Integrate(WorkspaceTarget),
    /// Remove an integrated, clean child worktree while keeping its branch.
    Cleanup(WorkspaceTarget),
}

#[derive(Args)]
struct Page {
    #[arg(long, default_value_t = 100, value_parser = value_parser!(u32).range(1..=i64::from(MAX_QUERY_ITEMS)))]
    limit: u32,
}

#[derive(Args)]
struct RequestId {
    /// Reuse this command ID when retrying the same request.
    #[arg(long)]
    command_id: Option<CommandId>,
}

#[derive(Args)]
struct RevisionTarget {
    agent_id: AgentId,
    /// Compare against this revision. Required when retrying with --command-id.
    #[arg(long)]
    expected_revision: Option<Revision>,
    #[command(flatten)]
    request: RequestId,
}

#[derive(Args)]
struct WorkspaceTarget {
    agent_id: AgentId,
    #[arg(long)]
    source_commit: String,
    #[arg(long)]
    target_branch: String,
    #[arg(long)]
    target_commit: String,
    #[command(flatten)]
    request: RequestId,
}

#[derive(Clone, Copy, ValueEnum)]
enum Workspace {
    Worktree,
    Shared,
    Research,
}

impl From<Workspace> for AgentWorkspaceChoice {
    fn from(workspace: Workspace) -> Self {
        match workspace {
            Workspace::Worktree => Self::Worktree,
            Workspace::Shared => Self::Shared,
            Workspace::Research => Self::Research,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum MailType {
    Update,
    Question,
    Answer,
    Redirect,
}

impl From<MailType> for MailKind {
    fn from(kind: MailType) -> Self {
        match kind {
            MailType::Update => Self::Update,
            MailType::Question => Self::Question,
            MailType::Answer => Self::Answer,
            MailType::Redirect => Self::Redirect,
        }
    }
}

fn parse_permissions(
    value: &str,
) -> std::result::Result<AgentPermissionRequest, serde_json::Error> {
    serde_json::from_str(value)
}

pub(crate) async fn run(paths: RuntimePaths, args: AgentArgs) -> Result<()> {
    let session = args.session_id;
    let (command, request) = match args.command {
        AgentAction::Spawn {
            objective,
            inherit_memory,
            name,
            model,
            effort,
            reason,
            context,
            workspace,
            permissions,
            request,
        } => {
            validate_agent_model_options(effort.as_deref(), reason.as_deref())?;
            let args = AgentSpawnArgs {
                inherit_memory,
                context,
                effort,
                reason,
                objective,
                name,
                model,
                workspace: workspace.map(Into::into),
                permissions,
            };
            (AgentUserCommand::Spawn(Box::new(args)), request)
        }
        AgentAction::List { after, page } => {
            let ServerResult::Agents(agents) = read(
                &paths,
                ClientAction::ListAgents {
                    parent_id: session,
                    after,
                    limit: page.limit,
                    visible_only: false,
                    include_capacity: false,
                },
            )
            .await?
            else {
                return Err("daemon returned the wrong agent list response".into());
            };
            return print(&agents);
        }
        AgentAction::Status { agent_id } => {
            return print(&record(&paths, session, agent_id).await?);
        }
        AgentAction::Inbox {
            after,
            unread,
            newest,
            before,
            page,
        } => {
            let ServerResult::AgentInbox(inbox) = read(
                &paths,
                ClientAction::ReadAgentInbox {
                    session_id: session,
                    after,
                    limit: page.limit,
                    unread_only: unread,
                    newest_first: newest,
                    before,
                },
            )
            .await?
            else {
                return Err("daemon returned the wrong agent inbox response".into());
            };
            return print(&inbox);
        }
        AgentAction::Send {
            recipient,
            body,
            kind,
            reply_to,
            request,
        } => (mail(recipient, kind.into(), body, reply_to), request),
        AgentAction::FollowUp {
            agent_id,
            objective,
            request,
        } => (mail(agent_id, MailKind::Redirect, objective, None), request),
        AgentAction::Wake { agent_id, request } => (AgentUserCommand::Wake { agent_id }, request),
        AgentAction::Wait { agent_id, timeout } => {
            let deadline =
                timeout.map(|seconds| tokio::time::Instant::now() + Duration::from_secs(seconds));
            loop {
                let record = record(&paths, session, agent_id).await?;
                if record.state.is_terminal() {
                    return print(&record);
                }
                let mut pause = Duration::from_millis(500);
                if let Some(deadline) = deadline {
                    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if left.is_zero() {
                        return Err(format!(
                            "Timed out after {} s; agent {} is still {}.",
                            timeout.unwrap_or_default(),
                            record.id,
                            serde_json::to_value(record.state)?
                                .as_str()
                                .unwrap_or("running")
                        )
                        .into());
                    }
                    pause = pause.min(left);
                }
                tokio::time::sleep(pause).await;
            }
        }
        AgentAction::Result { agent_id } => {
            let record = record(&paths, session, agent_id).await?;
            return print(
                &serde_json::json!({"id":record.id,"state":record.state,"reason":record.reason,"result":record.result}),
            );
        }
        AgentAction::Pause { target, stop } => {
            revision_command(&paths, session, target, |agent_id, expected_revision| {
                AgentUserCommand::Pause {
                    agent_id,
                    expected_revision,
                    stop,
                }
            })
            .await?
        }
        AgentAction::Reconcile { agent_id, rest } => {
            let agent = record(&paths, session, Some(agent_id)).await?;
            let (tool, succeeded) = reconcile_arguments(&rest)?;
            let mut client = crate::exit::connect(&paths).await?;
            let unknown = client.unknown_tools(agent.id).await?;
            let tool = match tool {
                Some(tool) if unknown.iter().any(|unknown| unknown.id == tool) => tool,
                Some(tool) => {
                    return Err(format!(
                        "{tool} is not a tool call with an unknown outcome in {agent_id}"
                    )
                    .into());
                }
                None => match unknown.as_slice() {
                    [only] => only.id,
                    [] => {
                        return Err(
                            format!("{agent_id} has no tool call with an unknown outcome").into(),
                        );
                    }
                    many => {
                        let ids: Vec<String> = many
                            .iter()
                            .map(|tool| format!("{} ({})", tool.id, tool.name))
                            .collect();
                        return Err(format!(
                            "{agent_id} has several tool calls with unknown outcomes; name one: {}",
                            ids.join(", ")
                        )
                        .into());
                    }
                },
            };
            return print(&client.reconcile_tool(tool, succeeded).await?);
        }
        AgentAction::Resume(target) => {
            revision_command(&paths, session, target, |agent_id, expected_revision| {
                AgentUserCommand::Resume {
                    agent_id,
                    expected_revision,
                }
            })
            .await?
        }
        AgentAction::Cancel(target) => {
            revision_command(&paths, session, target, |agent_id, expected_revision| {
                AgentUserCommand::Cancel {
                    agent_id,
                    expected_revision,
                }
            })
            .await?
        }
        AgentAction::Integrate(target) => {
            workspace_command(target, AgentWorkspaceChangeKind::Integrate)
        }
        AgentAction::Cleanup(target) => {
            workspace_command(target, AgentWorkspaceChangeKind::Cleanup)
        }
    };
    mutate(
        &paths,
        AgentControlRequest {
            id: request.command_id.unwrap_or_default(),
            session_id: session,
            command,
        },
    )
    .await
}

fn mail(
    recipient: AgentId,
    kind: MailKind,
    body: String,
    reply_to: Option<MailId>,
) -> AgentUserCommand {
    AgentUserCommand::Send(Box::new(AgentSendArgs {
        recipient: Some(recipient),
        kind,
        body,
        reply_to,
        attachments: Vec::new(),
    }))
}

async fn revision_command(
    paths: &RuntimePaths,
    session: SessionId,
    target: RevisionTarget,
    command: impl FnOnce(AgentId, Revision) -> AgentUserCommand,
) -> Result<(AgentUserCommand, RequestId)> {
    if target.request.command_id.is_some() && target.expected_revision.is_none() {
        return Err("--command-id on a revisioned command requires --expected-revision".into());
    }
    let revision = match target.expected_revision {
        Some(revision) => revision,
        None => {
            record(paths, session, Some(target.agent_id))
                .await?
                .revision
        }
    };
    Ok((command(target.agent_id, revision), target.request))
}

fn workspace_command(
    target: WorkspaceTarget,
    kind: AgentWorkspaceChangeKind,
) -> (AgentUserCommand, RequestId) {
    (
        AgentUserCommand::Workspace {
            agent_id: target.agent_id,
            change: AgentWorkspaceChange {
                kind,
                source_commit: target.source_commit,
                target_branch: target.target_branch,
                target_commit: target.target_commit,
            },
        },
        target.request,
    )
}

async fn record(
    paths: &RuntimePaths,
    session: SessionId,
    id: Option<AgentId>,
) -> Result<AgentRecord> {
    let agent_id = id.unwrap_or(session);
    let ServerResult::Agent(agent) = read(paths, ClientAction::GetAgent { agent_id }).await? else {
        return Err("daemon returned the wrong agent status response".into());
    };
    if agent.id != agent_id || (agent.id != session && agent.parent_id != session) {
        return Err("agent must be the acting session or one of its direct children".into());
    }
    Ok(*agent)
}

async fn query(paths: &RuntimePaths, action: ClientAction) -> quip_runtime::Result<ServerResult> {
    Client::connect(paths).await?.request(action).await
}

/// `query` for a request that changes nothing; no daemon exits 8.
async fn read(paths: &RuntimePaths, action: ClientAction) -> Result<ServerResult> {
    query(paths, action)
        .await
        .map_err(|error| crate::exit::connect_error(paths, error))
}

async fn mutate(paths: &RuntimePaths, request: AgentControlRequest) -> Result<()> {
    let workspace = matches!(request.command, AgentUserCommand::Workspace { .. });
    let action = ClientAction::AgentCommand(Box::new(request.clone()));
    let result = match query(paths, action.clone()).await {
        Ok(result) => result,
        Err(error @ RuntimeError::Remote(_)) => return Err(error.into()),
        // Nothing was sent, so there is no receipt to look for.
        Err(error) if crate::exit::is_no_daemon(&error) => {
            return Err(crate::exit::connect_error(paths, error));
        }
        Err(_) => query(paths, action).await.map_err(|error| {
            format!(
                "Agent receipt unavailable ({error}). To retry, use --command-id {}{}.",
                request.id,
                revision_hint(&request.command)
            )
        })?,
    };
    match result {
        ServerResult::AgentCommand(receipt) if !workspace && receipt.command_id == request.id => {
            print(&receipt)
        }
        ServerResult::AgentWorkspace(outcome) if workspace => {
            print(&outcome)?;
            if outcome.is_error {
                return Err("workspace operation reported an error".into());
            }
            Ok(())
        }
        _ => Err(format!(
            "Agent receipt did not match. To retry, use --command-id {}{}.",
            request.id,
            revision_hint(&request.command)
        )
        .into()),
    }
}

fn revision_hint(command: &AgentUserCommand) -> String {
    match command {
        AgentUserCommand::Pause {
            expected_revision, ..
        }
        | AgentUserCommand::Resume {
            expected_revision, ..
        }
        | AgentUserCommand::Cancel {
            expected_revision, ..
        } => format!(" --expected-revision {expected_revision}"),
        _ => String::new(),
    }
}

/// `[tool] succeeded|failed`: the optional tool ID and whether it succeeded.
fn reconcile_arguments(rest: &[String]) -> Result<(Option<ToolInvocationId>, bool)> {
    let (tool, outcome) = match rest {
        [outcome] => (None, outcome),
        [tool, outcome] => (Some(tool.parse::<ToolInvocationId>()?), outcome),
        _ => return Err("expected [tool] succeeded|failed".into()),
    };
    let succeeded = match outcome.as_str() {
        "succeeded" => true,
        "failed" => false,
        other => return Err(format!("expected succeeded or failed, not {other}").into()),
    };
    Ok((tool, succeeded))
}

fn print(value: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Action, Arguments};
    use clap::Parser;

    #[test]
    fn agent_spawn_preserves_default_workspace_and_accepts_explicit_research() {
        let session = SessionId::new().to_string();
        let parse = |tail: &[&str]| {
            let mut args = vec![
                "quip",
                "agents",
                &session,
                "spawn",
                "Review the latest commit",
            ];
            args.extend(tail);
            let Some(Action::Agents(parsed)) = Arguments::try_parse_from(args).unwrap().command
            else {
                panic!("expected an agent command");
            };
            let AgentAction::Spawn { workspace, .. } = parsed.command else {
                panic!("expected spawn");
            };
            workspace.map(AgentWorkspaceChoice::from)
        };
        assert_eq!(parse(&[]), None);
        assert_eq!(
            parse(&["--workspace", "research"]),
            Some(AgentWorkspaceChoice::Research)
        );
    }

    #[test]
    fn agent_spawn_keeps_max_effort_independent_of_the_context_window() {
        let AgentAction::Spawn {
            model,
            effort,
            reason,
            context,
            ..
        } = parse_agent_command(&[
            "spawn",
            "Review the plan",
            "--model",
            "fable",
            "--effort",
            "max",
            "--reason",
            "A second opinion",
        ])
        else {
            panic!("expected spawn");
        };
        assert_eq!(model.as_deref(), Some("fable"));
        assert_eq!(effort.as_deref(), Some("max"));
        assert_eq!(reason.as_deref(), Some("A second opinion"));
        assert_eq!(context, None);
    }

    #[test]
    fn agent_wake_names_a_child_and_accepts_a_command_id() {
        let session = SessionId::new().to_string();
        let child = SessionId::new();
        let command = CommandId::new();
        let args = [
            "quip",
            "agents",
            &session,
            "wake",
            &child.to_string(),
            "--command-id",
            &command.to_string(),
        ];
        let Some(Action::Agents(parsed)) = Arguments::try_parse_from(args).unwrap().command else {
            panic!("expected an agent command");
        };
        let AgentAction::Wake { agent_id, request } = parsed.command else {
            panic!("expected wake");
        };
        assert_eq!((agent_id, request.command_id), (child, Some(command)));
    }

    fn parse_agent_command(tail: &[&str]) -> AgentAction {
        let session = SessionId::new().to_string();
        let mut args = vec!["quip", "agents", &session];
        args.extend(tail);
        let Some(Action::Agents(parsed)) = Arguments::try_parse_from(args).unwrap().command else {
            panic!("expected an agent command");
        };
        parsed.command
    }

    #[test]
    fn agent_pause_stops_the_turn_only_with_stop() {
        let child = SessionId::new().to_string();
        for (tail, expected) in [(vec![], false), (vec!["--stop"], true)] {
            let mut args = vec!["pause", child.as_str()];
            args.extend(tail);
            let AgentAction::Pause { stop, .. } = parse_agent_command(&args) else {
                panic!("expected pause");
            };
            assert_eq!(stop, expected);
        }
    }

    #[test]
    fn agent_reconcile_names_an_optional_tool_and_an_outcome() {
        let child = SessionId::new().to_string();
        let tool = ToolInvocationId::new();
        let AgentAction::Reconcile { rest, .. } =
            parse_agent_command(&["reconcile", &child, "succeeded"])
        else {
            panic!("expected reconcile");
        };
        assert_eq!(reconcile_arguments(&rest).unwrap(), (None, true));
        let AgentAction::Reconcile { rest, .. } =
            parse_agent_command(&["reconcile", &child, &tool.to_string(), "failed"])
        else {
            panic!("expected reconcile");
        };
        assert_eq!(reconcile_arguments(&rest).unwrap(), (Some(tool), false));
        assert!(reconcile_arguments(&["maybe".into()]).is_err());
    }

    #[tokio::test]
    async fn retrying_a_revisioned_command_does_not_read_a_new_revision() {
        let paths = RuntimePaths::new("/unused-state", "/unused-config").unwrap();
        let parent = SessionId::new();
        let child = SessionId::new();
        let id = CommandId::new();
        let args = |expected_revision| RevisionTarget {
            agent_id: child,
            expected_revision,
            request: RequestId {
                command_id: Some(id),
            },
        };
        let pause = |agent_id, expected_revision| AgentUserCommand::Pause {
            agent_id,
            expected_revision,
            stop: false,
        };
        assert!(
            revision_command(&paths, parent, args(None), pause)
                .await
                .is_err()
        );
        let (command, request) = revision_command(&paths, parent, args(Some(4)), pause)
            .await
            .unwrap();
        assert_eq!(request.command_id, Some(id));
        assert_eq!(
            command,
            AgentUserCommand::Pause {
                agent_id: child,
                expected_revision: 4,
                stop: false,
            }
        );
    }
}
