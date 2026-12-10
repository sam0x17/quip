//! Daemon admission and control for coordinated local agents.

mod schedule;
mod workspace;

use super::*;
use quip_agent::executor::{
    CoordinatedCall, CoordinatedFuture, CoordinatedResult, CoordinatedTools, NOT_RUN,
};
use quip_store::{AgentActor, AgentPolicy, Store, StoreError};
use quip_tools::ToolResult;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{Mutex, Notify};

const PAGE: u32 = 32;

/// Gives reads of agent mail the current policy: whether the engine admits
/// turns and what child mail does to a paused root.
#[derive(Clone)]
pub(crate) struct MailViews(Arc<Coordination>);

impl MailViews {
    pub(crate) fn view(&self) -> quip_store::MailView {
        let policy = self.0.policy(self.0.settings());
        quip_store::MailView {
            engine_available: policy.engine_available,
            paused_root: policy.paused_root,
        }
    }
}

pub(super) struct Coordination {
    journal: JournalHandle,
    model: String,
    initial_settings: AgentSettings,
    saved_settings: Option<crate::SettingsStore>,
    settings_seen: AtomicBool,
    blobs: Arc<BlobStore>,
    workspaces: workspace::Workspaces,
    signal: Arc<Notify>,
    spawn_lock: Mutex<()>,
    engine_routes: Option<Arc<crate::engine::EngineRoutes>>,
}

impl Coordination {
    pub(super) fn new(
        journal: JournalHandle,
        blobs: Arc<BlobStore>,
        paths: &RuntimePaths,
        tools: Arc<NativeTools>,
        config: &ExecutionConfig,
    ) -> Result<Self> {
        let saved_settings = config
            .agents_from_settings
            .then(|| crate::SettingsStore::open(&paths.config))
            .transpose()
            .map_err(|error| RuntimeError::State(error.to_string()))?;
        let settings_seen = saved_settings
            .as_ref()
            .is_some_and(|store| !matches!(store.load(), Err(crate::SettingsError::Missing)));
        Ok(Self {
            workspaces: workspace::Workspaces::new(&paths.state, journal.clone(), tools),
            journal,
            model: config.provider.profile().model.clone(),
            initial_settings: config.agents,
            saved_settings,
            settings_seen: AtomicBool::new(settings_seen),
            blobs,
            signal: Arc::new(Notify::new()),
            spawn_lock: Mutex::new(()),
            engine_routes: config.engine_routes.clone(),
        })
    }

    /// Hold the lock that serializes spawns, so a test can stop a spawn
    /// while it waits.
    #[cfg(test)]
    pub(super) async fn hold_spawn_lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.spawn_lock.lock().await
    }

    pub(super) fn settings(&self) -> AgentSettings {
        let Some(store) = &self.saved_settings else {
            return self.initial_settings;
        };
        match store.load_cached() {
            Ok(snapshot) => {
                self.settings_seen.store(true, Ordering::Relaxed);
                snapshot.settings.agents
            }
            Err(crate::SettingsError::Missing) if !self.settings_seen.load(Ordering::Relaxed) => {
                self.initial_settings
            }
            // Once configured, a deleted or unreadable policy cannot grant tools.
            Err(_) => AgentSettings {
                permissions: AgentPermissions {
                    files: AgentFileAccess::None,
                    shell: false,
                    browser: false,
                    spawn: false,
                },
                ..self.initial_settings
            },
        }
    }

    fn policy(&self, settings: AgentSettings) -> AgentPolicy {
        let mut policy = AgentPolicy::new(self.model.clone());
        policy.max_fan_out = settings.max_fan_out;
        policy.max_depth = settings.max_depth;
        policy.root_permissions = settings.permissions;
        policy.paused_root = settings.mail.paused_root;
        policy.engine_available = self
            .engine_routes
            .as_ref()
            .is_none_or(|routes| routes.is_available());
        policy
    }

    fn signal(&self) {
        self.signal.notify_one();
    }

    /// What wakes the agent scheduler.
    pub(super) fn signal_handle(&self) -> Arc<Notify> {
        self.signal.clone()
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

    /// Apply a model's coordination command and report a known outcome. A
    /// refused command changed nothing. After any other error the receipt,
    /// written in the same transaction as the effect, says whether it applied.
    async fn apply_known(
        &self,
        actor: AgentActor,
        request: AgentRequest,
        policy: AgentPolicy,
        act: Act,
    ) -> std::result::Result<AgentOutcome, ToolError> {
        let (id, command) = (request.id, request.command.clone());
        let error = match self.apply_with_policy(actor, request, policy).await {
            Ok(outcome) => return Ok(outcome),
            Err(error) if refusable(&error) => {
                return Err(ToolError::Refused(refusal(act, &error)));
            }
            Err(error) => error,
        };
        match self
            .journal
            .call(move |store| store.replay_agent(id, &command, actor))
            .await
        {
            Ok(Some(outcome)) => {
                self.signal();
                Ok(outcome)
            }
            Ok(None) => Err(ToolError::Refused(not_applied(act, &error))),
            Err(lookup) => Err(ToolError::Uncertain(format!(
                "{error}; checking whether it was applied also failed: {lookup}"
            ))),
        }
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
            .map_err(|error| refused(Act::Change, &error))?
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
            _ = checkout.cancellation.cancelled() => return Err(ToolError::Refused(NOT_RUN.into())),
            lock = self.spawn_lock.lock() => lock,
        };
        // Everything before the registration command only reads, so its
        // failures are refusals: nothing has changed yet.
        let current = self
            .registered(id)
            .await
            .map_err(|error| refused(Act::Start, &error))?;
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
        let ceiling = self
            .registered(parent)
            .await
            .map_err(|error| refused(Act::Start, &error))?
            .map_or(settings.permissions, |record| {
                record.permissions.intersect(settings.permissions)
            });
        let limit = if workspace_choice == AgentWorkspaceChoice::Research {
            ceiling.intersect(AgentPermissions::RESEARCH)
        } else {
            ceiling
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
                    .map_err(|error| refused(Act::Start, &error))?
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
            .map_err(|error| refused(Act::Start, &error))?
        {
            return Ok(outcome);
        }
        if !limit.spawn || !limit.allows(permissions) {
            return Err(ToolError::Refused(
                "Not started: the child's permissions exceed yours or its workspace's. Nothing was changed."
                    .into(),
            ));
        }
        let check = spec.clone();
        let policy = self.policy(settings);
        let preflight_policy = policy.clone();
        self.journal
            .call(move |store| store.preflight_agent_spawn(actor, &preflight_policy, &check))
            .await
            .map_err(|error| refused(Act::Start, &error))?;
        if workspace_choice == AgentWorkspaceChoice::Worktree {
            if !ceiling.shell || ceiling.files != AgentFileAccess::ReadWrite {
                return Err(ToolError::Refused("Not started: a Git worktree needs write and process access in the parent checkout. Nothing was changed.".into()));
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
        let request = AgentRequest {
            id: operation,
            command: AgentCommand::Spawn(Box::new(spec)),
        };
        if workspace_choice != AgentWorkspaceChoice::Worktree {
            return self.apply_known(actor, request, policy, Act::Start).await;
        }
        // The checkout exists on disk whether or not registration commits.
        self.apply_with_policy(actor, request, policy)
            .await
            .map_err(|error| {
                ToolError::Uncertain(format!(
                    "checkout prepared but agent registration did not commit: {error}"
                ))
            })
    }

    async fn send(
        &self,
        actor: AgentActor,
        operation: CommandId,
        from: SessionId,
        args: AgentSendArgs,
    ) -> quip_store::Result<AgentOutcome> {
        let request = self.mail_request(operation, from, args).await?;
        self.apply(actor, request).await
    }

    /// The message a send asks for. A reply that names no recipient goes to
    /// the other participant of the message it replies to. An answer that
    /// names neither answers the only open question anyone asked the sender.
    async fn mail_request(
        &self,
        operation: CommandId,
        from: SessionId,
        args: AgentSendArgs,
    ) -> quip_store::Result<AgentRequest> {
        let mut reply_to = args.reply_to;
        let to = match (args.recipient, args.reply_to) {
            (Some(recipient), _) => recipient,
            (None, Some(reply_to)) => {
                self.journal
                    .call(move |store| store.reply_recipient(from, reply_to))
                    .await?
            }
            (None, None) if args.kind == MailKind::Answer => {
                let (asker, question) = self
                    .journal
                    .call(move |store| store.implicit_answer(from, MailId(operation.0)))
                    .await?;
                reply_to = Some(question);
                asker
            }
            (None, None) => {
                return Err(StoreError::Invalid(
                    "Not sent: set recipient, or set reply_to to the message you are replying to."
                        .into(),
                ));
            }
        };
        Ok(AgentRequest {
            id: operation,
            command: AgentCommand::SendMail(Box::new(AgentMail {
                id: MailId(operation.0),
                from,
                to,
                reply_to,
                kind: args.kind,
                body: args.body,
                attachments: args.attachments,
            })),
        })
    }

    /// A model's message, with its outcome known: sent, or refused unchanged.
    async fn send_known(
        &self,
        actor: AgentActor,
        operation: CommandId,
        from: SessionId,
        args: AgentSendArgs,
    ) -> std::result::Result<AgentOutcome, ToolError> {
        let policy = self.policy(self.settings());
        let request = self
            .mail_request(operation, from, args)
            .await
            .map_err(|error| refused(Act::Send, &error))?;
        self.apply_known(actor, request, policy, Act::Send).await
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
            change_request(operation, id, expected_revision, state),
        )
        .await
    }
}

fn change_request(
    operation: CommandId,
    id: AgentId,
    expected_revision: Revision,
    state: AgentState,
) -> AgentRequest {
    let reason = match state {
        AgentState::Paused => Some(REQUESTED_PAUSE_REASON.into()),
        AgentState::Cancelled => Some("requested cancellation".into()),
        _ => None,
    };
    update_request(operation, id, expected_revision, state, reason)
}

fn update_request(
    operation: CommandId,
    id: AgentId,
    expected_revision: Revision,
    state: AgentState,
    reason: Option<String>,
) -> AgentRequest {
    AgentRequest {
        id: operation,
        command: AgentCommand::Update {
            id,
            expected_revision,
            state,
            reason,
            result: None,
        },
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
                return Err(ToolError::Refused(NOT_RUN.into()));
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
                        .send_known(actor, operation, session, args)
                        .await?;
                    let AgentCommandResult::Mail(mail) = outcome.result else {
                        return Err(ToolError::Uncertain(
                            "unexpected coordinated mail receipt".into(),
                        ));
                    };
                    mail_output(&mail)
                }
                CoordinatedCall::FollowUp(args) => {
                    let mail = args.objective.map(|objective| {
                        Box::new(AgentMail {
                            id: MailId(operation.0),
                            from: session,
                            to: args.agent_id,
                            reply_to: None,
                            kind: MailKind::Redirect,
                            body: objective,
                            attachments: Vec::new(),
                        })
                    });
                    let policy = coordination.policy(coordination.settings());
                    let outcome = coordination
                        .apply_known(
                            actor,
                            AgentRequest {
                                id: operation,
                                command: AgentCommand::FollowUp {
                                    id: args.agent_id,
                                    mail,
                                },
                            },
                            policy,
                            Act::Change,
                        )
                        .await?;
                    match outcome.result {
                        AgentCommandResult::Mail(mail) => mail_output(&mail),
                        AgentCommandResult::Agent(child) => ToolResult::text(format!(
                            "Resumed {}; it continues its assignment.",
                            child.id
                        )),
                    }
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
                        .map_err(|error| refused(Act::Read, &error))?;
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
                        .map_err(|error| refused(Act::Read, &error))?;
                    output(&(result.id, result.state, result.reason, result.result))?
                }
                CoordinatedCall::MailRead(args) => {
                    let items = coordination
                        .journal
                        .call(move |store| store.read_agent_mail(session, &args.mail))
                        .await
                        .map_err(|error| refused(Act::Read, &error))?;
                    let mut result =
                        ToolResult::text(quip_agent::context::whole_mail(session, &items));
                    // The text carries the bodies; the record names what was read.
                    let read = items
                        .iter()
                        .map(|item| item.item.mail.id)
                        .collect::<Vec<_>>();
                    result.structured_content = serde_json::json!({ "mail": read });
                    result
                }
                CoordinatedCall::Interrupt(args) => {
                    let child = coordination
                        .journal
                        .call(move |store| direct_child(store, session, args.agent_id))
                        .await
                        .map_err(|error| refused(Act::Pause, &error))?;
                    let policy = coordination.policy(coordination.settings());
                    // The parent's reason, bounded as any agent reason is,
                    // stays on the pause record for the child to read.
                    let reason = args.reason.unwrap_or_else(|| REQUESTED_PAUSE_REASON.into());
                    let outcome = coordination
                        .apply_known(
                            actor,
                            update_request(
                                operation,
                                child.id,
                                child.revision,
                                AgentState::Paused,
                                Some(reason),
                            ),
                            policy,
                            Act::Pause,
                        )
                        .await?;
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
                    let registered = coordination
                        .journal
                        .call(move |store| {
                            store.register_agent_wait(lease, invocation, &wait, crate::now_ms())
                        })
                        .await;
                    let waiting = match registered {
                        Ok(waiting) => waiting,
                        Err(error) if refusable(&error) => {
                            return Err(ToolError::Refused(refusal(Act::Wait, &error)));
                        }
                        Err(error) => match coordination
                            .journal
                            .call(move |store| store.registered_agent_wait(lease, invocation))
                            .await
                        {
                            Ok(Some(waiting)) => waiting,
                            Ok(None) => {
                                return Err(ToolError::Refused(not_applied(Act::Wait, &error)));
                            }
                            Err(lookup) => {
                                return Err(ToolError::Uncertain(format!(
                                    "{error}; checking whether the wait was registered also failed: {lookup}"
                                )));
                            }
                        },
                    };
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
        return Err(StoreError::Invalid(format!(
            "agent {id} is not your direct child; you can only act on agents you started"
        )));
    }
    Ok(record)
}

/// A sent message's result: what its delivery decided, then its identity
/// and mailbox position.
fn mail_output(mail: &AgentMailEnvelope) -> ToolResult {
    let mut result = ToolResult::text(mail.receipt_text());
    result.structured_content = mail.receipt_details();
    result
}

fn output(value: &impl Serialize) -> std::result::Result<ToolResult, ToolError> {
    let value =
        serde_json::to_value(value).map_err(|error| ToolError::Artifact(error.to_string()))?;
    let mut result = ToolResult::text(value.to_string());
    result.structured_content = value;
    Ok(result)
}

/// What a refused coordination call did not do, for its result text.
#[derive(Clone, Copy)]
enum Act {
    Send,
    Start,
    Wait,
    Pause,
    Read,
    Change,
}

impl Act {
    const fn verb(self) -> &'static str {
        match self {
            Self::Send => "Not sent",
            Self::Start => "Not started",
            Self::Wait => "Not waiting",
            Self::Pause => "Not paused",
            Self::Read => "Not read",
            Self::Change => "Not changed",
        }
    }
}

/// The store rejected a command before changing anything.
fn refusable(error: &StoreError) -> bool {
    matches!(
        error,
        StoreError::Invalid(_)
            | StoreError::NotFound { .. }
            | StoreError::Conflict(_)
            | StoreError::Busy(_)
    )
}

/// The model reads the store's own refusal when it already says what did not
/// happen; any other refusal is framed by what the call would have done.
fn refusal(act: Act, error: &StoreError) -> String {
    let detail = match error {
        StoreError::Invalid(detail) | StoreError::Conflict(detail) | StoreError::Busy(detail) => {
            detail.clone()
        }
        _ => error.to_string(),
    };
    if detail.starts_with("Not ") {
        return detail;
    }
    format!(
        "{}: {}. Nothing was changed.",
        act.verb(),
        detail.trim_end_matches('.')
    )
}

fn not_applied(act: Act, error: &StoreError) -> String {
    format!(
        "{}: {}. Nothing was changed.",
        act.verb(),
        error.to_string().trim_end_matches('.')
    )
}

/// Reads before a coordination command change nothing, so any failure is a
/// refusal the model can act on.
fn refused(act: Act, error: &StoreError) -> ToolError {
    ToolError::Refused(if refusable(error) {
        refusal(act, error)
    } else {
        not_applied(act, error)
    })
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

    /// What reads of agent mail on client connections take from this
    /// daemon's settings and engine.
    pub(crate) fn mail_views(&self) -> MailViews {
        MailViews(self.coordination.clone())
    }

    /// Abort the session's executing turn, as Esc does.
    async fn stop_session_run(
        &mut self,
        session: SessionId,
    ) -> std::result::Result<(), ProtocolError> {
        let Some(active) = self
            .active
            .values()
            .find(|active| active.session_id == session && active.ephemeral.is_none())
        else {
            return Ok(());
        };
        let (lease, cancellation) = (active.lease, active.cancellation.clone());
        let stopped = self
            .journal
            .call(move |store| {
                store.execute(
                    &CommandRequest::new(Command::RequestRunPause { lease }),
                    crate::now_ms(),
                )
            })
            .await;
        match stopped {
            Ok(_) | Err(StoreError::Conflict(_)) => {}
            Err(error) => return Err(store_error(error)),
        }
        cancellation.cancel();
        Ok(())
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
            User::Wake { agent_id } => {
                let _ = self
                    .journal
                    .call(move |store| direct_child(store, parent, agent_id))
                    .await
                    .map_err(store_error)?;
                self.coordination
                    .apply(
                        actor,
                        AgentRequest {
                            id,
                            command: AgentCommand::Wake { id: agent_id },
                        },
                    )
                    .await
            }
            User::Pause {
                agent_id,
                expected_revision,
                stop,
            } => {
                let result = self
                    .coordination
                    .change_child(
                        actor,
                        parent,
                        id,
                        agent_id,
                        expected_revision,
                        AgentState::Paused,
                    )
                    .await;
                // A stop aborts the child's turn now, as Esc does; a plain
                // pause lets it reach its boundary.
                if stop && result.is_ok() {
                    self.stop_session_run(agent_id).await?;
                }
                result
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
        "\n\nYou are delegated agent {} reporting to {}. Your parent assigned the task below. Work within your assigned workspace ({}) and tool permissions. Messages from your parent arrive automatically; do not poll. When you need an answer, send a question; you do not need agent_wait. If you end your turn with an unanswered question, Quip keeps you waiting and wakes you with the answer. Do not send acknowledgement-only messages. Report your result with agent_send kind result, or in your final message.\n\nDelegated task (JSON string): {}",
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
