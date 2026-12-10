//! Daemon admission and control for coordinated local agents.

mod schedule;
mod workspace;

use super::*;
use quip_agent::executor::{
    CoordinatedCall, CoordinatedFuture, CoordinatedResult, CoordinatedTools,
};
use quip_store::{AgentActor, AgentPolicy, Store, StoreError};
use quip_tools::ToolResult;
use serde::Serialize;
use tokio::sync::{Mutex, Notify};

const PAGE: u32 = 32;

pub(super) struct Coordination {
    journal: JournalHandle,
    model: String,
    initial_settings: AgentSettings,
    /// The daemon's settings readers, when the agent settings come from the
    /// saved file.
    saved_settings: Option<crate::SettingsStore>,
    blobs: Arc<BlobStore>,
    workspaces: workspace::Workspaces,
    signal: Arc<Notify>,
    spawn_lock: Mutex<()>,
}

impl Coordination {
    /// `settings` are the daemon's settings readers, which it gave the
    /// startup settings.
    pub(super) fn new(
        journal: JournalHandle,
        blobs: Arc<BlobStore>,
        paths: &RuntimePaths,
        tools: Arc<NativeTools>,
        config: &ExecutionConfig,
        settings: &crate::SettingsStore,
    ) -> Self {
        Self {
            workspaces: workspace::Workspaces::new(&paths.state, journal.clone(), tools),
            journal,
            model: config.provider.profile().model.clone(),
            initial_settings: config.agents,
            saved_settings: config.agents_from_settings.then(|| settings.clone()),
            blobs,
            signal: Arc::new(Notify::new()),
            spawn_lock: Mutex::new(()),
        }
    }

    /// The ceiling for a turn: while the agent tables cannot be read, it
    /// waits instead of losing its tools, and while part of the file cannot
    /// be read, it says what.
    pub(super) fn ceiling(&self) -> quip_agent::executor::Ceiling {
        use crate::settings::AgentsRead;
        use quip_agent::executor::Ceiling;
        let Some(store) = &self.saved_settings else {
            return Ceiling::Ready(self.initial_settings.permissions);
        };
        match store.load_agents() {
            AgentsRead::Ready {
                tables,
                unread: Some(unread),
                ..
            } => Ceiling::Limited {
                permissions: tables.agents.permissions,
                unread,
            },
            AgentsRead::Ready { tables, .. } => Ceiling::Ready(tables.agents.permissions),
            // No file means the defaults, as `quip settings init` writes them.
            AgentsRead::Missing => Ceiling::Ready(AgentSettings::default().permissions),
            AgentsRead::Held(keys) => Ceiling::Held { keys },
        }
    }

    /// The agent settings for a tool's own check, the policies and the
    /// user's shell. While they cannot be read, those last in force stay:
    /// nothing is granted or taken away, and the schedulers start no turn
    /// until they read again.
    pub(super) fn settings(&self) -> AgentSettings {
        let Some(store) = &self.saved_settings else {
            return self.initial_settings;
        };
        // The readers have the startup settings, so some are always in force.
        store
            .agents_in_force()
            .map_or(self.initial_settings, |tables| tables.agents)
    }

    fn policy(&self, settings: AgentSettings) -> AgentPolicy {
        let mut policy = AgentPolicy::new(self.model.clone());
        policy.max_fan_out = settings.max_fan_out;
        policy.max_depth = settings.max_depth;
        policy.root_permissions = settings.permissions;
        policy
    }

    fn signal(&self) {
        self.signal.notify_one();
    }

    async fn apply(
        &self,
        actor: AgentActor,
        request: AgentRequest,
    ) -> quip_store::Result<AgentOutcome> {
        self.apply_with_policy(actor, request, self.policy(self.settings()))
            .await
    }

    async fn apply_with_policy(
        &self,
        actor: AgentActor,
        request: AgentRequest,
        policy: AgentPolicy,
    ) -> quip_store::Result<AgentOutcome> {
        let blobs = self.blobs.clone();
        let result = self
            .journal
            .call(move |store| {
                store.execute_agent(&request, actor, &policy, &blobs, crate::now_ms())
            })
            .await?;
        self.signal();
        Ok(result.outcome)
    }

    async fn registered(&self, id: SessionId) -> quip_store::Result<Option<AgentRecord>> {
        self.journal
            .call(move |store| match store.get_agent(id) {
                Ok(child) => Ok(Some(child)),
                Err(StoreError::NotFound { .. }) => Ok(None),
                Err(error) => Err(error),
            })
            .await
    }

    async fn change_workspace(
        &self,
        operation: workspace::WorkspaceOperation<'_>,
        child: AgentId,
        change: AgentWorkspaceChange,
        cancellation: Cancellation,
    ) -> std::result::Result<ToolResult, ToolError> {
        let ceiling = self.settings().permissions;
        let permissions = self
            .registered(operation.session_id)
            .await
            .map_err(tool_error)?
            .map_or(ceiling, |agent| agent.permissions.intersect(ceiling));
        if !permissions.shell || permissions.files != AgentFileAccess::ReadWrite {
            return Err(ToolError::Refused(
                "Git workspace changes require write and process access in the parent checkout"
                    .into(),
            ));
        }
        self.workspaces
            .integrate(operation, child, change, cancellation)
            .await
    }

    async fn spawn(
        &self,
        actor: AgentActor,
        operation: CommandId,
        parent: SessionId,
        args: AgentSpawnArgs,
        checkout: SpawnCheckout<'_>,
    ) -> std::result::Result<AgentOutcome, ToolError> {
        let id = SessionId(operation.0);
        let _serial = tokio::select! {
            _ = checkout.cancellation.cancelled() => return Err(ToolError::Cancelled),
            lock = self.spawn_lock.lock() => lock,
        };
        let current = self.registered(id).await.map_err(tool_error)?;
        let settings = self.settings();
        let workspace_choice = args.workspace.unwrap_or_else(|| {
            current
                .as_ref()
                .map_or(settings.default_workspace, |agent| match agent.workspace {
                    AgentWorkspace::Research => AgentWorkspaceChoice::Research,
                    AgentWorkspace::Shared => AgentWorkspaceChoice::Shared,
                    AgentWorkspace::Worktree { .. } => AgentWorkspaceChoice::Worktree,
                })
        });
        // The parent's stored cap, which is full access under a root chat.
        // The settings stay out of the child's record: they apply to every
        // agent live, so a later widening reaches the child too.
        let cap = self
            .registered(parent)
            .await
            .map_err(tool_error)?
            .map_or(AgentPermissions::FULL, |record| record.permissions);
        let limit = if workspace_choice == AgentWorkspaceChoice::Research {
            cap.intersect(AgentPermissions::RESEARCH)
        } else {
            cap
        };
        let permissions = args
            .permissions
            .unwrap_or_else(|| current.as_ref().map_or(limit, |agent| agent.permissions));
        let parent_goal = if actor == AgentActor::User {
            match &current {
                Some(agent) => agent.parent_goal,
                None => self
                    .journal
                    .call(move |store| store.active_goal(parent))
                    .await
                    .map_err(tool_error)?
                    .map(|goal| goal.id),
            }
        } else {
            None
        };
        let workspace = match workspace_choice {
            AgentWorkspaceChoice::Research => AgentWorkspace::Research,
            AgentWorkspaceChoice::Shared => AgentWorkspace::Shared,
            AgentWorkspaceChoice::Worktree => current
                .as_ref()
                .map_or(AgentWorkspace::Shared, |agent| agent.workspace.clone()),
        };
        let mut spec = SpawnAgent {
            id,
            parent_id: parent,
            branch_id: BranchId(operation.0),
            parent_goal,
            name: args.name.clone().unwrap_or_else(|| "Agent".into()),
            objective: args.objective.clone(),
            model: args.model.clone(),
            permissions,
            workspace,
        };
        let replay = AgentCommand::Spawn(Box::new(spec.clone()));
        if let Some(outcome) = self
            .journal
            .call(move |store| store.replay_agent(operation, &replay, actor))
            .await
            .map_err(tool_error)?
        {
            return Ok(outcome);
        }
        if let Some(refused) = spawn_refusal(cap, settings.permissions, limit, permissions) {
            return Err(ToolError::Refused(refused));
        }
        let check = spec.clone();
        let policy = self.policy(settings);
        let preflight_policy = policy.clone();
        self.journal
            .call(move |store| store.preflight_agent_spawn(actor, &preflight_policy, &check))
            .await
            .map_err(|error| ToolError::Refused(error.to_string()))?;
        if workspace_choice == AgentWorkspaceChoice::Worktree {
            if let Some(refused) = worktree_refusal(cap, settings.permissions) {
                return Err(ToolError::Refused(refused));
            }
            spec.workspace = self
                .workspaces
                .prepare(
                    workspace::WorkspaceOperation {
                        session_id: parent,
                        id: operation,
                        tool: checkout.model_tool,
                        context: checkout.context,
                    },
                    id,
                    &args,
                    checkout.cancellation,
                )
                .await?;
        }
        self.apply_with_policy(
            actor,
            AgentRequest {
                id: operation,
                command: AgentCommand::Spawn(Box::new(spec)),
            },
            policy,
        )
        .await
        .map_err(|error| {
            if workspace_choice == AgentWorkspaceChoice::Worktree {
                ToolError::Uncertain(format!(
                    "checkout prepared but agent registration did not commit: {error}"
                ))
            } else {
                tool_error(error)
            }
        })
    }

    async fn send(
        &self,
        actor: AgentActor,
        operation: CommandId,
        from: SessionId,
        args: AgentSendArgs,
    ) -> quip_store::Result<AgentOutcome> {
        self.apply(
            actor,
            AgentRequest {
                id: operation,
                command: AgentCommand::SendMail(Box::new(AgentMail {
                    id: MailId(operation.0),
                    from,
                    to: args.recipient,
                    reply_to: args.reply_to,
                    kind: args.kind,
                    body: args.body,
                    attachments: args.attachments,
                })),
            },
        )
        .await
    }

    async fn change_child(
        &self,
        actor: AgentActor,
        parent: SessionId,
        operation: CommandId,
        id: AgentId,
        expected_revision: Revision,
        state: AgentState,
    ) -> quip_store::Result<AgentOutcome> {
        let _ = self
            .journal
            .call(move |store| direct_child(store, parent, id))
            .await?;
        self.apply(
            actor,
            AgentRequest {
                id: operation,
                command: AgentCommand::Update {
                    id,
                    expected_revision,
                    state,
                    reason: match state {
                        AgentState::Paused => Some("requested pause".into()),
                        AgentState::Cancelled => Some("requested cancellation".into()),
                        _ => None,
                    },
                    result: None,
                },
            },
        )
        .await
    }
}

struct SpawnCheckout<'a> {
    context: &'a ToolContext,
    model_tool: Option<(RunLease, ToolInvocationId)>,
    cancellation: Cancellation,
}

#[derive(Clone)]
struct ModelCoordination {
    coordination: Arc<Coordination>,
    session: SessionId,
    tool_context: ToolContext,
}

impl CoordinatedTools for ModelCoordination {
    fn call<'a>(
        &'a self,
        lease: RunLease,
        invocation: ToolInvocationId,
        call: CoordinatedCall,
        cancellation: &'a Cancellation,
    ) -> CoordinatedFuture<'a> {
        let cancellation = cancellation.clone();
        Box::pin(async move {
            if cancellation.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let coordination = &self.coordination;
            let session = self.session;
            let actor = AgentActor::Session { id: session, lease };
            let operation = CommandId(invocation.0);
            let output = match call {
                CoordinatedCall::Spawn(args) => {
                    let outcome = coordination
                        .spawn(
                            actor,
                            operation,
                            session,
                            args,
                            SpawnCheckout {
                                context: &self.tool_context,
                                model_tool: Some((lease, invocation)),
                                cancellation,
                            },
                        )
                        .await?;
                    output(&outcome)?
                }
                CoordinatedCall::Send(args) => {
                    let outcome = coordination
                        .send(actor, operation, session, args)
                        .await
                        .map_err(tool_error)?;
                    let AgentCommandResult::Mail(mail) = outcome.result else {
                        return Err(ToolError::Uncertain(
                            "unexpected coordinated mail receipt".into(),
                        ));
                    };
                    output(&(&mail.context, mail.item.sequence))?
                }
                CoordinatedCall::FollowUp(args) => {
                    let outcome = coordination
                        .send(
                            actor,
                            operation,
                            session,
                            AgentSendArgs {
                                recipient: args.agent_id,
                                kind: MailKind::Redirect,
                                body: args.objective,
                                reply_to: None,
                                attachments: Vec::new(),
                            },
                        )
                        .await
                        .map_err(tool_error)?;
                    let AgentCommandResult::Mail(mail) = outcome.result else {
                        return Err(ToolError::Uncertain(
                            "unexpected coordinated follow-up receipt".into(),
                        ));
                    };
                    output(&(&mail.context, mail.item.sequence))?
                }
                CoordinatedCall::List(args) => {
                    let records = coordination
                        .journal
                        .call(move |store| {
                            store.list_agents(
                                session,
                                args.after,
                                args.limit.unwrap_or(PAGE).min(PAGE),
                            )
                        })
                        .await
                        .map_err(tool_error)?;
                    let summaries = records.iter().map(|child| serde_json::json!({
                        "id": child.id, "state": child.state, "objective": child.objective.chars().take(512).collect::<String>(),
                        "workspace": child.workspace,
                    })).collect::<Vec<_>>();
                    output(&summaries)?
                }
                CoordinatedCall::Result(args) => {
                    let result = coordination
                        .journal
                        .call(move |store| direct_child(store, session, args.agent_id))
                        .await
                        .map_err(tool_error)?;
                    output(&(result.id, result.state, result.reason, result.result))?
                }
                CoordinatedCall::Interrupt(args) => {
                    let child = coordination
                        .journal
                        .call(move |store| direct_child(store, session, args.agent_id))
                        .await
                        .map_err(tool_error)?;
                    let outcome = coordination
                        .change_child(
                            actor,
                            session,
                            operation,
                            child.id,
                            child.revision,
                            AgentState::Paused,
                        )
                        .await
                        .map_err(tool_error)?;
                    output(&outcome)?
                }
                CoordinatedCall::Workspace(child, change) => {
                    coordination
                        .change_workspace(
                            workspace::WorkspaceOperation {
                                session_id: session,
                                id: operation,
                                tool: Some((lease, invocation)),
                                context: &self.tool_context,
                            },
                            child,
                            change,
                            cancellation,
                        )
                        .await?
                }
                CoordinatedCall::Wait(wait) => {
                    let waiting = coordination
                        .journal
                        .call(move |store| {
                            store.register_agent_wait(lease, invocation, &wait, crate::now_ms())
                        })
                        .await
                        .map_err(tool_error)?;
                    coordination.signal();
                    return Ok(CoordinatedResult {
                        result: output(
                            &serde_json::json!({ "waiting": waiting, "dependency": wait }),
                        )?,
                        waiting,
                    });
                }
            };
            Ok(CoordinatedResult {
                result: output,
                waiting: false,
            })
        })
    }
}

pub(super) fn direct_child(
    store: &Store,
    parent: SessionId,
    id: AgentId,
) -> quip_store::Result<AgentRecord> {
    let record = store.get_agent(id)?;
    if record.parent_id != parent {
        return Err(StoreError::Invalid(
            "coordination control requires a direct child".into(),
        ));
    }
    Ok(record)
}

fn output(value: &impl Serialize) -> std::result::Result<ToolResult, ToolError> {
    let value =
        serde_json::to_value(value).map_err(|error| ToolError::Artifact(error.to_string()))?;
    let mut result = ToolResult::text(value.to_string());
    result.structured_content = value;
    Ok(result)
}

fn tool_error(error: StoreError) -> ToolError {
    match error {
        StoreError::Invalid(_)
        | StoreError::NotFound { .. }
        | StoreError::Conflict(_)
        | StoreError::Busy(_) => ToolError::Invalid(error.to_string()),
        _ => ToolError::Uncertain(error.to_string()),
    }
}

impl Supervisor {
    pub(super) fn agent_tools(
        &self,
        session: SessionId,
        context: &ToolContext,
    ) -> Arc<dyn CoordinatedTools> {
        Arc::new(ModelCoordination {
            coordination: self.coordination.clone(),
            session,
            tool_context: context.clone(),
        })
    }

    pub(crate) fn agent_signal(&self) -> Arc<Notify> {
        self.coordination.signal.clone()
    }

    pub(super) async fn control_agent(
        &mut self,
        request: AgentControlRequest,
    ) -> std::result::Result<ServerResult, ProtocolError> {
        type User = AgentUserCommand;
        let id = request.id;
        let parent = request.session_id;
        let actor = AgentActor::User;
        let result = match request.command {
            User::Spawn(args) => {
                let session = self
                    .journal
                    .get_session(parent)
                    .await
                    .map_err(store_error)?;
                let prepared = self.prepare_execution(session)?;
                return self
                    .coordination
                    .spawn(
                        actor,
                        id,
                        parent,
                        *args,
                        SpawnCheckout {
                            context: &prepared.tool_context,
                            model_tool: None,
                            cancellation: Cancellation::new(),
                        },
                    )
                    .await
                    .map(|outcome| ServerResult::AgentCommand(Box::new(outcome)))
                    .map_err(|error| protocol(ErrorCode::InvalidRequest, error.to_string()));
            }
            User::Send(args) => self.coordination.send(actor, id, parent, *args).await,
            User::Pause {
                agent_id,
                expected_revision,
            } => {
                self.coordination
                    .change_child(
                        actor,
                        parent,
                        id,
                        agent_id,
                        expected_revision,
                        AgentState::Paused,
                    )
                    .await
            }
            User::Resume {
                agent_id,
                expected_revision,
            } => {
                self.coordination
                    .change_child(
                        actor,
                        parent,
                        id,
                        agent_id,
                        expected_revision,
                        AgentState::Pending,
                    )
                    .await
            }
            User::Cancel {
                agent_id,
                expected_revision,
            } => {
                self.coordination
                    .change_child(
                        actor,
                        parent,
                        id,
                        agent_id,
                        expected_revision,
                        AgentState::Cancelled,
                    )
                    .await
            }
            User::Workspace { agent_id, change } => {
                let session = self
                    .journal
                    .get_session(parent)
                    .await
                    .map_err(store_error)?;
                let prepared = self.prepare_execution(session)?;
                if self.workspace_busy(&prepared) {
                    return Err(protocol(
                        ErrorCode::Busy,
                        "another run is using the shared checkout",
                    ));
                }
                let result = self
                    .coordination
                    .change_workspace(
                        workspace::WorkspaceOperation {
                            session_id: parent,
                            id,
                            tool: None,
                            context: &prepared.tool_context,
                        },
                        agent_id,
                        change,
                        Cancellation::new(),
                    )
                    .await
                    .map_err(|error| protocol(ErrorCode::InvalidRequest, error.to_string()))?;
                return Ok(ServerResult::AgentWorkspace(Box::new(ToolOutcome {
                    content: result.content,
                    is_error: result.is_error,
                    structured_content: result.structured_content,
                })));
            }
        };
        result
            .map(|outcome| ServerResult::AgentCommand(Box::new(outcome)))
            .map_err(store_error)
    }
}

pub(super) fn child_instruction(child: &AgentRecord) -> String {
    format!(
        "\n\nYou are delegated agent {} reporting to {}. Your parent assigned the task below. Work within your assigned workspace ({}) and tool permissions. Use agent_send to exchange information with your parent. When you need a reply to your question, use agent_wait with its correlation ID. Report completed work, checks, and unresolved issues.\n\nDelegated task (JSON string): {}",
        child.id,
        child.parent_id,
        match child.workspace {
            AgentWorkspace::Research => "read-only research",
            AgentWorkspace::Shared => "shared directory",
            AgentWorkspace::Worktree { .. } => "isolated Git worktree",
        },
        serde_json::Value::String(child.objective.clone()),
    )
}

/// Why a spawn of a child with `requested` permissions may not start, most
/// deliberate cause first: the spawner's `cap`, then the child's workspace
/// `limit` (the cap, within `RESEARCH` for a research workspace), then the
/// live `settings`.
fn spawn_refusal(
    cap: AgentPermissions,
    settings: AgentPermissions,
    limit: AgentPermissions,
    requested: AgentPermissions,
) -> Option<String> {
    if !cap.spawn {
        return Some(
            "Starting sub-agents is outside the permissions your parent gave you. Nothing was \
             started."
                .into(),
        );
    }
    let exceeded = if requested.files > cap.files {
        Some(match cap.files {
            AgentFileAccess::None => "file access: none",
            _ => "file access: read only",
        })
    } else if requested.shell && !cap.shell {
        Some("shell commands: off")
    } else if requested.browser && !cap.browser {
        Some("browser tools: off")
    } else {
        None
    };
    if let Some(exceeded) = exceeded {
        return Some(format!(
            "The requested permissions exceed yours ({exceeded}, assigned by your parent). \
             Nothing was started."
        ));
    }
    if !limit.allows(requested) {
        return Some(
            "A research workspace is read-only. Use a worktree or shared workspace for a child \
             that writes. Nothing was started."
                .into(),
        );
    }
    (!settings.spawn).then(|| {
        "Starting sub-agents is turned off in Quip's agent permissions. The user can turn it on \
         in /settings, under Agent permissions and coordination."
            .into()
    })
}

/// Why the spawner cannot create a Git worktree for a child: it needs file
/// writes and shell commands, which its `cap` or the live `settings` exclude.
fn worktree_refusal(cap: AgentPermissions, settings: AgentPermissions) -> Option<String> {
    let writes = |permissions: AgentPermissions| {
        permissions.shell && permissions.files == AgentFileAccess::ReadWrite
    };
    let source = if !writes(cap) {
        "outside the permissions your parent gave you"
    } else if !writes(settings) {
        "turned off in Quip's agent permissions"
    } else {
        return None;
    };
    Some(format!(
        "Creating a Git worktree needs file writes and shell commands, which are {source}. \
         Nothing was started."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NO_SHELL: AgentPermissions = AgentPermissions {
        shell: false,
        ..AgentPermissions::FULL
    };

    #[test]
    fn spawn_refusals_name_the_most_deliberate_cause() {
        let full = AgentPermissions::FULL;
        let research = full.intersect(AgentPermissions::RESEARCH);
        let no_spawn = AgentPermissions {
            spawn: false,
            ..full
        };
        let read_only = AgentPermissions {
            files: AgentFileAccess::Read,
            ..research
        };
        for (cap, settings, limit, requested, expected) in [
            (full, full, full, full, None),
            (
                no_spawn,
                no_spawn,
                no_spawn,
                AgentPermissions::RESEARCH,
                Some(
                    "Starting sub-agents is outside the permissions your parent gave you. \
                     Nothing was started.",
                ),
            ),
            (
                read_only,
                no_spawn,
                research,
                full,
                Some(
                    "The requested permissions exceed yours (file access: read only, assigned \
                     by your parent). Nothing was started.",
                ),
            ),
            (
                NO_SHELL,
                full,
                NO_SHELL,
                full,
                Some(
                    "The requested permissions exceed yours (shell commands: off, assigned by \
                     your parent). Nothing was started.",
                ),
            ),
            (
                full,
                no_spawn,
                research,
                full,
                Some(
                    "A research workspace is read-only. Use a worktree or shared workspace for a \
                     child that writes. Nothing was started.",
                ),
            ),
            (
                full,
                no_spawn,
                full,
                full,
                Some(
                    "Starting sub-agents is turned off in Quip's agent permissions. The user \
                     can turn it on in /settings, under Agent permissions and coordination.",
                ),
            ),
        ] {
            assert_eq!(
                spawn_refusal(cap, settings, limit, requested).as_deref(),
                expected
            );
        }
    }

    #[test]
    fn worktree_refusals_say_which_permissions_exclude_writes() {
        assert_eq!(
            worktree_refusal(AgentPermissions::FULL, AgentPermissions::FULL),
            None
        );
        assert_eq!(
            worktree_refusal(AgentPermissions::FULL, NO_SHELL).as_deref(),
            Some(
                "Creating a Git worktree needs file writes and shell commands, which are \
                 turned off in Quip's agent permissions. Nothing was started."
            )
        );
        assert_eq!(
            worktree_refusal(NO_SHELL, NO_SHELL).as_deref(),
            Some(
                "Creating a Git worktree needs file writes and shell commands, which are \
                 outside the permissions your parent gave you. Nothing was started."
            )
        );
    }
}
