//! Daemon admission and control for coordinated local agents.

mod schedule;
pub(super) mod workspace;

use super::*;
use quip_agent::executor::{
    Cause, CoordinatedCall, CoordinatedFuture, CoordinatedResult, CoordinatedTools,
    permission_refusal_with,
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

    /// The saved settings file's key for the daemon's watch, which changes
    /// with every save or hand edit: `None` when the agent settings do not
    /// come from the file, so nothing the user does changes them, and
    /// `Some(None)` while the file is absent or cannot be opened.
    pub(super) fn settings_key(&self) -> Option<Option<crate::settings::filesystem::FileKey>> {
        self.saved_settings
            .as_ref()
            .map(crate::SettingsStore::file_key)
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
        let cap = self
            .registered(operation.session_id)
            .await
            .map_err(tool_error)?
            .map_or(AgentPermissions::FULL, |agent| agent.permissions);
        let user = operation.tool.is_none();
        let action = (
            "Integrating or cleaning up a child's Git worktree",
            "Nothing was changed.",
        );
        if let Some(denied) = writes_refusal(action, user, cap, ceiling) {
            return if user {
                Err(ToolError::Refused(denied.text))
            } else {
                Ok(denied.result())
            };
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
    ) -> std::result::Result<Spawned, SpawnError> {
        let id = SessionId(operation.0);
        let _serial = tokio::select! {
            _ = checkout.cancellation.cancelled() => return Err(ToolError::Cancelled.into()),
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
        let limit = workspace_limit(cap, workspace_choice == AgentWorkspaceChoice::Research);
        // A request is a deliberate cap, even above the settings, which
        // limit the child live. A field it leaves out keeps the parent's,
        // and one that only repeats the settings follows them. A retry
        // finds the cap its first attempt stored, whatever the settings now.
        let permissions = match (args.permissions, &current) {
            (Some(request), Some(agent)) if request.admits(agent.permissions) => agent.permissions,
            (Some(request), _) => request.cap(limit, settings.permissions),
            (None, current) => current.as_ref().map_or(limit, |agent| agent.permissions),
        };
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
            return Ok(Spawned {
                outcome,
                limit,
                settings: settings.permissions,
            });
        }
        let user = actor == AgentActor::User;
        if let Some(denied) = spawn_refusal(user, cap, settings.permissions, limit, permissions) {
            return Err(SpawnError::Denied(denied));
        }
        let check = spec.clone();
        let policy = self.policy(settings);
        let preflight_policy = policy.clone();
        self.journal
            .call(move |store| store.preflight_agent_spawn(actor, &preflight_policy, &check))
            .await
            .map_err(|error| ToolError::Refused(error.to_string()))?;
        if workspace_choice == AgentWorkspaceChoice::Worktree {
            let action = ("Creating a Git worktree", "Nothing was started.");
            if let Some(denied) = writes_refusal(action, user, cap, settings.permissions) {
                return Err(SpawnError::Denied(denied));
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
        .map(|outcome| Spawned {
            outcome,
            limit,
            settings: settings.permissions,
        })
        .map_err(|error| {
            SpawnError::Tool(if workspace_choice == AgentWorkspaceChoice::Worktree {
                ToolError::Uncertain(format!(
                    "checkout prepared but agent registration did not commit: {error}"
                ))
            } else {
                tool_error(error)
            })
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

/// A spawn or a change to a child's worktree that the agent permissions
/// refused before it did anything: the first capability excluded, the
/// restriction that excluded it, and the words for whoever asked.
#[derive(Debug, PartialEq)]
struct Denied {
    capability: AgentCapability,
    cause: Cause,
    text: String,
}

impl Denied {
    /// The result the model reads, recorded like a call refused before it
    /// started, so the journal and the goal checks can tell why.
    fn result(self) -> ToolResult {
        permission_refusal_with(self.text, self.capability, &self.cause)
    }
}

/// Why a spawn registered no child.
enum SpawnError {
    Denied(Denied),
    Tool(ToolError),
}

impl From<ToolError> for SpawnError {
    fn from(error: ToolError) -> Self {
        Self::Tool(error)
    }
}

impl std::fmt::Display for SpawnError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Denied(denied) => formatter.write_str(&denied.text),
            Self::Tool(error) => error.fmt(formatter),
        }
    }
}

/// A spawn's receipt, with what it was decided within.
struct Spawned {
    outcome: AgentOutcome,
    /// The most the child could have: the spawner's cap, within its
    /// workspace.
    limit: AgentPermissions,
    /// The settings' permissions when it spawned.
    settings: AgentPermissions,
}

impl Spawned {
    /// What the model reads for a child it started: the receipt, plus the
    /// child's `effective_permissions` while the settings narrow its cap,
    /// and a note when its cap keeps something from it that the settings
    /// also do, which a widening of the settings will then not give it.
    /// Nothing is read: the result of a committed spawn cannot fail on
    /// what it adds.
    fn result(&self) -> std::result::Result<ToolResult, ToolError> {
        let AgentCommandResult::Agent(child) = &self.outcome.result else {
            return output(&self.outcome);
        };
        let mut receipt = serde_json::to_value(&self.outcome)
            .map_err(|error| ToolError::Artifact(error.to_string()))?;
        let cap = child.permissions;
        let effective = cap.intersect(self.settings);
        if effective != cap {
            receipt["effective_permissions"] = serde_json::json!(effective);
        }
        let mut result = output(&receipt)?;
        let live = self.limit.intersect(self.settings);
        let kept = [
            AgentCapability::FileRead,
            AgentCapability::FileWrite,
            AgentCapability::Shell,
            AgentCapability::Browser,
            AgentCapability::Spawn,
        ]
        .into_iter()
        .any(|capability| {
            capability.allowed_by(self.limit)
                && !capability.allowed_by(cap)
                && !capability.allowed_by(live)
        });
        if kept {
            result.content.push(ContentBlock::text(format!(
                "Stored permissions: {}. These stay in force when the user widens the settings.",
                cap.summary()
            )));
        }
        Ok(result)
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
                    let spawned = coordination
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
                        .await;
                    match spawned {
                        Ok(spawned) => spawned.result()?,
                        Err(SpawnError::Denied(denied)) => denied.result(),
                        Err(SpawnError::Tool(error)) => return Err(error),
                    }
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
                    let ceiling = coordination.settings().permissions;
                    output(&with_effective(summaries, &records, ceiling))?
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

/// The most a child of a spawner with `cap` may have: the cap, within
/// `RESEARCH` in a `research` workspace. A spawn that leaves its
/// permissions out stores exactly this.
fn workspace_limit(cap: AgentPermissions, research: bool) -> AgentPermissions {
    if research {
        cap.intersect(AgentPermissions::RESEARCH)
    } else {
        cap
    }
}

/// Adds `effective_permissions` to each `agent_list` entry whose child the
/// settings narrow below its cap: what that child can use now. With the
/// settings at full access, as almost always, nothing is added.
fn with_effective(
    mut entries: Vec<serde_json::Value>,
    records: &[AgentRecord],
    ceiling: AgentPermissions,
) -> Vec<serde_json::Value> {
    for (entry, record) in entries.iter_mut().zip(records) {
        let effective = record.permissions.intersect(ceiling);
        if effective != record.permissions {
            entry["effective_permissions"] = serde_json::json!(effective);
        }
    }
    entries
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
                    .map(|spawned| ServerResult::AgentCommand(Box::new(spawned.outcome)))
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

/// How whoever asked lifts a refusal by the settings: the user, when
/// `user`, or the model, through the user.
fn turn_on(user: bool, pronoun: &str) -> String {
    if user {
        format!("Turn {pronoun} on in /settings, under Agent permissions and coordination.")
    } else {
        format!(
            "The user can turn {pronoun} on at any time in /settings, under Agent permissions \
             and coordination."
        )
    }
}

/// The limits a parent gave, in words for the user when `user`, or for the
/// model that has them.
const fn parent_gave(user: bool) -> &'static str {
    if user {
        "the permissions this agent's parent gave it"
    } else {
        "the permissions your parent gave you"
    }
}

/// Why a spawn of a child with `requested` permissions may not start, most
/// deliberate cause first: the spawner's `cap`, then the child's workspace
/// `limit` (the cap, within `RESEARCH` for a research workspace), then the
/// live `settings`. In words for the user when `user`.
fn spawn_refusal(
    user: bool,
    cap: AgentPermissions,
    settings: AgentPermissions,
    limit: AgentPermissions,
    requested: AgentPermissions,
) -> Option<Denied> {
    use AgentCapability::*;
    let denied = |capability, cause, text| {
        Some(Denied {
            capability,
            cause,
            text,
        })
    };
    if !cap.spawn {
        let text = format!(
            "Starting sub-agents is outside {}. Nothing was started.",
            parent_gave(user)
        );
        return denied(Spawn, Cause::Assignment, text);
    }
    let excluded = |limit: AgentPermissions| {
        [FileRead, FileWrite, Shell, Browser, Spawn]
            .into_iter()
            .find(|capability| capability.allowed_by(requested) && !capability.allowed_by(limit))
    };
    if let Some(capability) = excluded(cap) {
        let exceeded = match capability {
            FileRead => "file access: none",
            FileWrite => "file access: read only",
            Shell => "shell commands: off",
            Browser => "browser tools: off",
            Spawn | FullAccess => "sub-agents: off",
        };
        let (whose, by) = if user {
            ("this agent's", "its parent")
        } else {
            ("yours", "your parent")
        };
        let text = format!(
            "The requested permissions exceed {whose} ({exceeded}, assigned by {by}). Nothing \
             was started."
        );
        return denied(capability, Cause::Assignment, text);
    }
    if let Some(capability) = excluded(limit) {
        let text = "A research workspace is read-only. Use a worktree or shared workspace for a \
                    child that writes. Nothing was started.";
        return denied(capability, Cause::Workspace, text.into());
    }
    if !settings.spawn {
        let text = format!(
            "Starting sub-agents is turned off in Quip's agent permissions. {} Nothing was \
             started.",
            turn_on(user, "it")
        );
        return denied(Spawn, Cause::Settings, text);
    }
    None
}

/// Why `action`, which needs file writes and shell commands, may not run
/// under the spawner's `cap` and the live `settings`, in words for the user
/// when `user`. The text ends with `unchanged`.
fn writes_refusal(
    (action, unchanged): (&str, &str),
    user: bool,
    cap: AgentPermissions,
    settings: AgentPermissions,
) -> Option<Denied> {
    let excluded = |permissions: AgentPermissions| {
        [AgentCapability::Shell, AgentCapability::FileWrite]
            .into_iter()
            .find(|need| !need.allowed_by(permissions))
    };
    let (capability, cause, source) = match excluded(cap) {
        Some(capability) => (
            capability,
            Cause::Assignment,
            format!("outside {}.", parent_gave(user)),
        ),
        None => (
            excluded(settings)?,
            Cause::Settings,
            format!(
                "turned off in Quip's agent permissions. {}",
                turn_on(user, "them")
            ),
        ),
    };
    Some(Denied {
        capability,
        cause,
        text: format!(
            "{action} needs file writes and shell commands, which are {source} {unchanged}"
        ),
    })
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
        use AgentCapability::*;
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
                Some((
                    Spawn,
                    Cause::Assignment,
                    "Starting sub-agents is outside the permissions your parent gave you. \
                     Nothing was started.",
                )),
            ),
            (
                read_only,
                no_spawn,
                research,
                full,
                Some((
                    FileWrite,
                    Cause::Assignment,
                    "The requested permissions exceed yours (file access: read only, assigned \
                     by your parent). Nothing was started.",
                )),
            ),
            (
                NO_SHELL,
                full,
                NO_SHELL,
                full,
                Some((
                    Shell,
                    Cause::Assignment,
                    "The requested permissions exceed yours (shell commands: off, assigned by \
                     your parent). Nothing was started.",
                )),
            ),
            (
                full,
                no_spawn,
                research,
                full,
                Some((
                    FileWrite,
                    Cause::Workspace,
                    "A research workspace is read-only. Use a worktree or shared workspace for a \
                     child that writes. Nothing was started.",
                )),
            ),
            (
                full,
                no_spawn,
                full,
                full,
                Some((
                    Spawn,
                    Cause::Settings,
                    "Starting sub-agents is turned off in Quip's agent permissions. The user can \
                     turn it on at any time in /settings, under Agent permissions and \
                     coordination. Nothing was started.",
                )),
            ),
        ] {
            let expected = expected.map(|(capability, cause, text)| Denied {
                capability,
                cause,
                text: text.into(),
            });
            assert_eq!(
                spawn_refusal(false, cap, settings, limit, requested),
                expected
            );
        }
    }

    /// The user's own spawn, from a child's chat, reads about that agent's
    /// parent and where to turn sub-agents on, not words for the model.
    #[test]
    fn spawn_refusals_for_the_user_speak_to_the_user() {
        let full = AgentPermissions::FULL;
        let no_spawn = AgentPermissions {
            spawn: false,
            ..full
        };
        let text = |cap, settings, requested| {
            spawn_refusal(true, cap, settings, cap, requested).map(|denied| denied.text)
        };
        assert_eq!(
            text(no_spawn, full, NO_SHELL).as_deref(),
            Some(
                "Starting sub-agents is outside the permissions this agent's parent gave it. \
                 Nothing was started."
            )
        );
        assert_eq!(
            text(NO_SHELL, full, full).as_deref(),
            Some(
                "The requested permissions exceed this agent's (shell commands: off, assigned \
                 by its parent). Nothing was started."
            )
        );
        assert_eq!(
            text(full, no_spawn, full).as_deref(),
            Some(
                "Starting sub-agents is turned off in Quip's agent permissions. Turn it on in \
                 /settings, under Agent permissions and coordination. Nothing was started."
            )
        );
    }

    #[test]
    fn worktree_refusals_say_which_permissions_exclude_writes() {
        let worktree = ("Creating a Git worktree", "Nothing was started.");
        let refusal = |user, cap, settings| writes_refusal(worktree, user, cap, settings);
        assert_eq!(
            refusal(false, AgentPermissions::FULL, AgentPermissions::FULL),
            None
        );
        assert_eq!(
            refusal(false, AgentPermissions::FULL, NO_SHELL),
            Some(Denied {
                capability: AgentCapability::Shell,
                cause: Cause::Settings,
                text: "Creating a Git worktree needs file writes and shell commands, which are \
                       turned off in Quip's agent permissions. The user can turn them on at any \
                       time in /settings, under Agent permissions and coordination. Nothing was \
                       started."
                    .into(),
            })
        );
        let read_only = AgentPermissions {
            files: AgentFileAccess::Read,
            ..AgentPermissions::FULL
        };
        assert_eq!(
            refusal(false, read_only, NO_SHELL),
            Some(Denied {
                capability: AgentCapability::FileWrite,
                cause: Cause::Assignment,
                text: "Creating a Git worktree needs file writes and shell commands, which are \
                       outside the permissions your parent gave you. Nothing was started."
                    .into(),
            })
        );
        assert_eq!(
            refusal(true, NO_SHELL, NO_SHELL).map(|denied| denied.text),
            Some(
                "Creating a Git worktree needs file writes and shell commands, which are \
                 outside the permissions this agent's parent gave it. Nothing was started."
                    .into()
            )
        );
        assert_eq!(
            refusal(true, AgentPermissions::FULL, NO_SHELL).map(|denied| denied.text),
            Some(
                "Creating a Git worktree needs file writes and shell commands, which are turned \
                 off in Quip's agent permissions. Turn them on in /settings, under Agent \
                 permissions and coordination. Nothing was started."
                    .into()
            )
        );
    }

    /// The model reads a runtime refusal recorded like one decided before
    /// the call started, with its capability and source.
    #[test]
    fn a_runtime_refusal_records_its_capability_and_source() {
        let denied = writes_refusal(
            (
                "Integrating or cleaning up a child's Git worktree",
                "Nothing was changed.",
            ),
            false,
            NO_SHELL,
            AgentPermissions::FULL,
        )
        .unwrap();
        let result = denied.result();
        assert!(result.is_error);
        assert_eq!(
            result.content,
            [ContentBlock::text(
                "Integrating or cleaning up a child's Git worktree needs file writes and shell \
                 commands, which are outside the permissions your parent gave you. Nothing was \
                 changed."
            )]
        );
        assert_eq!(
            result.structured_content,
            serde_json::json!({
                "permission_denied": {"capability": "shell", "source": "assignment"},
                "not_started": true
            })
        );
    }
}
