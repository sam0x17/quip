//! Daemon admission and control for coordinated local agents.

mod approval;
mod external;
mod inspection;
mod media;
mod memory;
use crate::chat_memory::{Memory, Working};
mod schedule;
pub(super) mod secrets;
pub(super) mod workspace;

pub(crate) use external::deliver_without_engine as deliver_external_without_engine;

use super::*;
use quip_agent::executor::{
    AgentRoom, Cause, CoordinatedCall, CoordinatedFuture, CoordinatedResult, CoordinatedTools,
    NOT_RUN, permission_refusal_with,
};
use quip_store::{AgentActor, AgentPolicy, Store, StoreError};
use quip_tools::ToolResult;
use serde::Serialize;
use tokio::sync::{Mutex, Notify};

pub(super) const PAGE: u32 = 32;

/// Gives reads of agent mail the current policy: whether the engine admits
/// turns and what child mail does to a paused root.
#[derive(Clone)]
pub(crate) struct MailViews(Arc<Coordination>, Arc<jobs::JobMonitor>);

impl MailViews {
    pub(crate) async fn job_output(
        &self,
        session: SessionId,
        jobs: &mut [quip_types::BackgroundJob],
    ) {
        self.1.add_previews(session, jobs).await;
    }

    /// Wake the same scheduler for steering between goal attempts.
    pub(crate) fn signal_handle(&self) -> Arc<Notify> {
        self.0.signal_handle()
    }

    pub(crate) fn gent_reviews(&self) -> Option<(&crate::mcp::Reviews, &crate::SettingsStore)> {
        Some((&self.0.gent_reviews, self.0.saved_settings.as_ref()?))
    }

    pub(crate) fn view(&self) -> quip_store::MailView {
        self.0.policy(self.0.settings()).mail_view()
    }
}

pub(super) struct Coordination {
    pub(super) memory: Memory,
    pub(super) saved_contexts: chat_models::SavedContexts,
    journal: JournalHandle,
    model: String,
    initial_settings: AgentSettings,
    inference_slots: u32,
    live_settings: Option<Arc<crate::settings::LiveSettings>>,
    /// The `[tools]` table the daemon started with, in force while the
    /// settings do not come from the saved file.
    initial_tools: ToolSettings,
    /// The daemon's settings readers, when the agent and tool settings come
    /// from the saved file.
    saved_settings: Option<crate::SettingsStore>,
    blobs: Arc<BlobStore>,
    workspaces: workspace::Workspaces,
    signal: Arc<Notify>,
    approvals: approval::Pending,
    media: media::Setup,
    pub(super) gent_reviews: crate::mcp::Reviews,
    reviews: secrets::Registry,
    spawn_lock: Mutex<()>,
    engine_routes: Option<Arc<crate::engine::EngineRoutes>>,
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
        live_settings: Option<Arc<crate::settings::LiveSettings>>,
    ) -> Self {
        Self {
            memory: Memory::new(&paths.state),
            saved_contexts: chat_models::SavedContexts::new(config, tools.clone()),
            workspaces: workspace::Workspaces::new(
                &paths.state,
                journal.clone(),
                tools,
                config.process_inspector.clone(),
            ),
            journal,
            model: config.provider.profile().model.clone(),
            initial_settings: config.agents,
            inference_slots: config.inference_slots as u32,
            live_settings,
            initial_tools: config.tools.clone(),
            saved_settings: config.agents_from_settings.then(|| settings.clone()),
            blobs,
            signal: Arc::new(Notify::new()),
            approvals: approval::Pending::default(),
            media: media::Setup::new(paths, config),
            gent_reviews: crate::mcp::Reviews::default(),
            reviews: secrets::Registry::default(),
            spawn_lock: Mutex::new(()),
            engine_routes: config.engine_routes.clone(),
        }
    }

    /// Hold the lock that serializes spawns, so a test can stop a spawn
    /// while it waits.
    #[cfg(test)]
    pub(super) async fn hold_spawn_lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.spawn_lock.lock().await
    }

    /// The ceiling for a turn: while the agent tables or `[tools]` cannot
    /// be read, it waits instead of losing its tools, and while part of the
    /// file cannot be read, it says what. The agent tables are named first.
    pub(super) fn ceiling(&self) -> quip_agent::executor::Ceiling {
        use quip_agent::executor::Ceiling;
        let ceiling = self.agent_ceiling();
        if matches!(ceiling, Ceiling::Held { .. }) {
            return ceiling;
        }
        match self
            .saved_settings
            .as_ref()
            .map(crate::SettingsStore::load_tools)
        {
            Some(Err(keys)) => Ceiling::Held { keys },
            Some(Ok(_)) | None => ceiling,
        }
    }

    /// The `[tools]` settings for a chat's tool selection: the saved table
    /// in force, never wider than that of the last file read whole, which
    /// stays what it was while it cannot be read, as the ceiling then holds
    /// the work.
    pub(super) fn tools(&self) -> ToolSettings {
        self.saved_settings.as_ref().map_or_else(
            || self.initial_tools.clone(),
            crate::SettingsStore::tools_in_force,
        )
    }

    fn agent_ceiling(&self) -> quip_agent::executor::Ceiling {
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

    /// The agent settings for a tool's own check and the policies. While
    /// they cannot be read, those last in force stay: nothing is granted or
    /// taken away, and the schedulers start no turn until they read again.
    pub(super) fn settings(&self) -> AgentSettings {
        let Some(store) = &self.saved_settings else {
            return self.initial_settings;
        };
        // The readers have the startup settings, so some are always in force.
        store
            .agents_in_force()
            .map_or(self.initial_settings, |tables| tables.agents)
    }

    fn observed_settings(&self) -> Option<AgentSettings> {
        match &self.saved_settings {
            Some(store) => store.observed_agents(),
            None => Some(self.initial_settings),
        }
    }

    pub(super) fn policy(&self, settings: AgentSettings) -> AgentPolicy {
        let mut policy = AgentPolicy::new(self.model.clone());
        let sequences = self
            .engine_routes
            .as_ref()
            .map_or(self.inference_slots, |routes| routes.agent_sequences());
        policy.max_fan_out = settings.max_fan_out;
        policy.root_fan_out = Some(settings.root_children(sequences));
        policy.root_descendants = AgentSettings::root_descendants(sequences);
        policy.max_depth = settings.max_depth;
        policy.root_permissions = settings.permissions;
        policy.paused_root = settings.mail.paused_root;
        policy.provider_wakes = true;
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
        let spawner = match &request.command {
            AgentCommand::Spawn(_) => self.secret_spawner(actor),
            _ => None,
        };
        let result = self
            .journal
            .call(move |store| {
                let result =
                    store.execute_agent(&request, actor, &policy, &blobs, crate::now_ms())?;
                if result.disposition == CommandDisposition::Applied
                    && let Some(spawner) = spawner
                    && let AgentCommandResult::Agent(child) = &result.outcome.result
                {
                    spawner.record(child);
                }
                Ok(result)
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

    pub(super) async fn interrupted_workspace(&self, run: RunId, cwd: &Path) -> Option<String> {
        let (id, process) = self
            .journal
            .call(move |store| store.unresolved_workspace_process(run))
            .await
            .ok()??;
        self.workspaces.interrupted(id, &process, cwd)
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
            .map_err(|error| refused(Act::Change, &error))?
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
            _ = checkout.cancellation.cancelled() => {
                return Err(ToolError::Refused(NOT_RUN.into()).into());
            }
            lock = self.spawn_lock.lock() => lock,
        };
        // Check stored caps and replay before preparing any resources.
        let current = self
            .registered(id)
            .await
            .map_err(|error| refused(Act::Start, &error))?;
        let settings = self.settings();
        // The parent's stored cap, which is full access under a root chat.
        // The settings stay out of the child's record: they apply to every
        // agent live, so a later widening reaches the child too.
        let parent_record = self
            .registered(parent)
            .await
            .map_err(|error| refused(Act::Start, &error))?;
        let cap = parent_record
            .as_ref()
            .map_or(AgentPermissions::FULL, |record| record.permissions);
        let workspace_choice = args.workspace.unwrap_or_else(|| {
            // A research agent may delegate but cannot create a Git
            // checkout. Keep its implicit children read-only too. Explicit
            // worktree requests still go through the normal permission check.
            if current.is_none()
                && settings.default_workspace == AgentWorkspaceChoice::Worktree
                && (!cap.shell || !AgentCapability::FileWrite.allowed_by(cap))
            {
                return AgentWorkspaceChoice::Research;
            }
            current
                .as_ref()
                .map_or(settings.default_workspace, |agent| match agent.workspace {
                    AgentWorkspace::Research => AgentWorkspaceChoice::Research,
                    AgentWorkspace::Shared => AgentWorkspaceChoice::Shared,
                    AgentWorkspace::Worktree { .. } => AgentWorkspaceChoice::Worktree,
                })
        });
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
            effort: args.effort.clone(),
            reason: args.reason.clone(),
            context: args.context,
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
        // The daemon must stay available while the user is deciding. Keep
        // registration serialized, never the time spent awaiting an answer.
        drop(_serial);
        let selection = self
            .select_child(parent, actor, &args, &checkout, settings.permissions)
            .await?;
        let _serial = tokio::select! {
            biased;
            _ = checkout.cancellation.cancelled() => return Err(ToolError::Refused(NOT_RUN.into()).into()),
            lock = self.spawn_lock.lock() => lock,
        };
        // Another caller with this operation id may have completed while
        // the prompt was open. Replay before touching a workspace.
        let replay = AgentCommand::Spawn(Box::new(spec.clone()));
        if let Some(outcome) = self
            .journal
            .call(move |store| store.replay_agent(operation, &replay, actor))
            .await
            .map_err(|error| refused(Act::Start, &error))?
        {
            return Ok(Spawned {
                outcome,
                limit,
                settings: self.settings().permissions,
            });
        }
        if settings != self.settings() {
            return Err(approval::rejected(
                "The agent permissions changed before the child started",
            )
            .into());
        }
        let check = spec.clone();
        let mut policy = self.policy(settings);
        if !selection.external && (self.engine_routes.is_some() || args.context.is_some()) {
            // Approval can outlive a settings change. Price the child's
            // next turn using the same snapshot as the saved default.
            let hot = self.live_settings.as_ref().map(|live| live.current());
            let fresh = hot
                .as_ref()
                .map(|settings| self.saved_contexts.for_spawn(settings));
            let context = fresh
                .as_ref()
                .unwrap_or_else(|| checkout.inference.child_context());
            if let Some(routes) = &self.engine_routes {
                routes.child_grants(
                    &mut policy,
                    hot.as_ref()
                        .and_then(|settings| settings.default_model.as_deref()),
                    context,
                );
            } else {
                policy.context_grants = Some(context.endpoint_grants());
            }
        }
        policy.automatic_name = args.name.is_none();
        policy.child_model = Some(selection);
        let preflight_policy = policy.clone();
        self.journal
            .call(move |store| store.preflight_agent_spawn(actor, &preflight_policy, &check))
            .await
            .map_err(|error| refused(Act::Start, &error))?;
        if workspace_choice == AgentWorkspaceChoice::Worktree {
            let action = ("Creating a Git worktree", "Nothing was started.");
            if let Some(denied) = writes_refusal(action, user, cap, settings.permissions) {
                return Err(SpawnError::Denied(denied));
            }
        }
        let snapshot = if args.inherit_memory {
            let permissions = cap.intersect(self.settings().permissions);
            if permissions.files == AgentFileAccess::None
                || spec.permissions.files == AgentFileAccess::None
            {
                return Err(ToolError::Refused(
                    "Sharing notes requires file read permission for both chats.".into(),
                )
                .into());
            }
            let root = parent_record
                .as_ref()
                .map_or(parent, |record| record.root_id);
            let scrubber = self
                .reader_secrets(root, quip_agent::redact::SecretRedactor::default())
                .map_err(|error| ToolError::Refused(error.message))?;
            let memory = self.memory.clone().with_secrets(scrubber);
            tokio::task::spawn_blocking(move || memory.prepare_snapshot(parent, id))
                .await
                .map_err(|_| ToolError::Refused("Could not prepare chat memory.".into()))?
                .map_err(ToolError::Refused)?
        } else {
            None
        };
        if workspace_choice == AgentWorkspaceChoice::Worktree {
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
        if let Some(snapshot) = snapshot {
            let copy = if cap.intersect(self.settings().permissions).files == AgentFileAccess::None
            {
                Err("File read permission changed before copying chat memory.".into())
            } else {
                tokio::task::spawn_blocking(move || snapshot.publish())
                    .await
                    .unwrap_or_else(|_| Err("Could not confirm the chat memory copy.".into()))
            };
            // Git's durable receipt remains available for recovery.
            if let Err(reason) = copy {
                return Err(ToolError::Uncertain(
                    if workspace_choice == AgentWorkspaceChoice::Worktree {
                        format!(
                            "Checkout prepared for {id}, but child registration stopped. {reason}"
                        )
                    } else {
                        format!("Child registration stopped. {reason}")
                    },
                )
                .into());
            }
        }
        let request = AgentRequest {
            id: operation,
            command: AgentCommand::Spawn(Box::new(spec)),
        };
        let spawned = |outcome| Spawned {
            outcome,
            limit,
            settings: settings.permissions,
        };
        if workspace_choice != AgentWorkspaceChoice::Worktree {
            return self
                .apply_known(actor, request, policy, Act::Start)
                .await
                .map(spawned)
                .map_err(SpawnError::Tool);
        }
        // The checkout exists on disk whether or not registration commits.
        self.apply_with_policy(actor, request, policy)
            .await
            .map(spawned)
            .map_err(|error| {
                SpawnError::Tool(ToolError::Uncertain(format!(
                    "checkout prepared but agent registration did not commit: {error}"
                )))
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
}

impl Supervisor {
    async fn change_child(
        &self,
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
        let mut policy = self.coordination.policy(self.coordination.settings());
        policy.quiet_review = self.review_parents.get(&parent).copied();
        self.coordination
            .apply_with_policy(
                AgentActor::User,
                change_request(operation, id, expected_revision, state),
                policy,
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
        if child
            .context
            .is_some_and(|grant| grant.window_tokens.is_none())
        {
            result.content.push(ContentBlock::text(
                "The engine is stopped. The child's window will be set at its first request.",
            ));
        }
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

fn change_request(
    operation: CommandId,
    id: AgentId,
    expected_revision: Revision,
    state: AgentState,
) -> AgentRequest {
    let reason = match state {
        AgentState::Paused => Some(REQUESTED_PAUSE_REASON.into()),
        AgentState::Cancelled => Some(REQUESTED_CANCELLATION_REASON.into()),
        _ => None,
    };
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
    inference: &'a chat_models::ChatInference,
    model_tool: Option<(RunLease, ToolInvocationId)>,
    cancellation: Cancellation,
}

#[derive(Clone)]
pub(super) struct ModelCoordination {
    pub(super) first_prompt: bool,
    pub(super) writers: Vec<std::sync::Weak<SharedWriter>>,
    working: Option<Arc<Working>>,
    review: Option<Branch>,
    review_checkpoint: bool,
    review_index: Option<Arc<quip_agent::executor::ReviewIndex>>,
    pub(super) writable: bool,
    secret_work: Option<secrets::Service>,
    wake_timers: bool,
    inference: chat_models::ChatInference,
    coordination: Arc<Coordination>,
    session: SessionId,
    tool_context: ToolContext,
}

impl CoordinatedTools for ModelCoordination {
    fn shared_writers(&self) -> Vec<AgentId> {
        let mut ids: Vec<_> = self
            .writers
            .iter()
            .filter_map(|owner| owner.upgrade().map(|writer| writer.agent))
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    fn supports_memory(&self) -> bool {
        self.working.is_some()
    }
    fn memory_migration(&self) -> bool {
        self.review.is_some()
    }
    fn review_checkpoint_enabled(&self) -> bool {
        self.review.is_some() && self.review_checkpoint
    }
    fn review_index(&self) -> Option<&quip_agent::executor::ReviewIndex> {
        self.review_index.as_deref()
    }
    fn migration_branch(&self) -> Option<&Branch> {
        self.review.as_ref()
    }
    fn child_history(
        &self,
        agent_id: AgentId,
        secrets: Option<Arc<quip_agent::redact::SecretRedactor>>,
    ) -> quip_agent::executor::JournalFuture<'_, Option<(Branch, serde_json::Value)>> {
        Box::pin(async move {
            if self.review.is_some() {
                return Ok(None);
            }
            let parent = self.session;
            let mut snapshot = self
                .coordination
                .journal
                .call(move |store| inspection::snapshot(store, parent, agent_id))
                .await?;
            if let Some((_, summary)) = &mut snapshot {
                inspection::preview(summary, secrets.as_deref());
            }
            Ok(snapshot)
        })
    }
    fn memory_path(&self) -> Option<&Path> {
        self.working.as_ref().map(|w| w.path())
    }

    fn sync_memory(&self) -> std::result::Result<(), String> {
        if let Some(working) = &self.working
            && self.may_write()
        {
            working.flush()?;
        }
        Ok(())
    }

    fn settle_memory(&self) {
        if let Some(working) = &self.working {
            working.settle(|| self.may_write());
        }
    }

    fn resume_memory(&self) {
        if let Some(working) = &self.working {
            working.resume();
        }
    }

    fn recalled_memory(
        &self,
    ) -> std::pin::Pin<Box<dyn Future<Output = Option<String>> + Send + '_>> {
        self.recalled_memory_for(Vec::new())
    }

    fn recalled_memory_for(
        &self,
        queries: Vec<String>,
    ) -> std::pin::Pin<Box<dyn Future<Output = Option<String>> + Send + '_>> {
        Box::pin(async move {
            let working = self.working.clone()?;
            tokio::task::spawn_blocking(move || {
                let notes = working.notes().ok()?;
                Some(crate::chat_memory::preview(notes, &queries))
            })
            .await
            .ok()?
        })
    }

    fn observer_memory(
        &self,
    ) -> std::pin::Pin<Box<dyn Future<Output = Option<String>> + Send + '_>> {
        use quip_agent::executor::Ceiling;
        Box::pin(async move {
            let working = self.working.clone()?;
            let coordination = self.coordination.clone();
            let review = self.review.is_some();
            tokio::task::spawn_blocking(move || {
                let access = match coordination.ceiling() {
                    Ceiling::Ready(p) | Ceiling::Limited { permissions: p, .. } => p,
                    Ceiling::Held { .. } => return None,
                };
                if access.files == AgentFileAccess::None
                    || (review && access != AgentPermissions::FULL)
                {
                    return None;
                }
                working.notes().ok()
            })
            .await
            .ok()?
        })
    }

    fn refine_memory(
        &self,
        expected: String,
        revised: String,
    ) -> std::pin::Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        Box::pin(async move {
            let Some(working) = self.working.clone() else {
                return false;
            };
            let guard = self.clone();
            tokio::task::spawn_blocking(move || {
                working
                    .refine(&expected, &revised, || guard.may_write())
                    .is_ok()
            })
            .await
            .unwrap_or(false)
        })
    }

    fn secret_service(&self) -> Option<&dyn quip_agent::executor::SecretService> {
        let service = self.secret_work.as_ref()?;
        service.available().then_some(service)
    }

    fn supports_media_setup(&self) -> bool {
        self.coordination.media.installer.is_some() && self.coordination.saved_settings.is_some()
    }

    fn can_introduce_media_setup(&self) -> bool {
        self.first_prompt || self.coordination.approvals.attached(self.session)
    }

    fn supports_wake_timers(&self) -> bool {
        self.wake_timers
    }

    fn has_legacy_gent_reminder(
        &self,
        prefix: String,
    ) -> std::pin::Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        let session = self.session;
        Box::pin(async move {
            self.coordination
                .journal
                .call(move |store| store.has_legacy_gent_reminder(session, &prefix))
                .await
                .unwrap_or(false)
        })
    }

    fn independent_child_room(&self, model: &str, tokens: u64) -> Option<(u16, u16)> {
        self.coordination
            .engine_routes
            .as_ref()?
            .independent_child_room(model, tokens)
    }

    fn side_agent_room<'a>(
        &'a self,
        managed_model: Option<&'a str>,
    ) -> std::pin::Pin<Box<dyn Future<Output = Option<AgentRoom>> + Send + 'a>> {
        Box::pin(async move {
            let settings = self.coordination.settings();
            let policy = self.coordination.policy(settings);
            let session = self.session;
            let read = self.coordination.journal.call(move |store| {
                let chat = store.chat_model_preferences(session)?;
                if !chat
                    .encourage_side_agents
                    .unwrap_or(settings.encourage_side_agents)
                {
                    return Ok(None);
                }
                let room = store.agent_spawn_room(session, &policy)?;
                Ok(Some((room, chat.model)))
            });
            // An advisory read must not hold up a generation behind a busy journal.
            let (remaining, saved) =
                tokio::time::timeout(std::time::Duration::from_millis(100), read)
                    .await
                    .ok()?
                    .ok()??;
            // A withdrawn selection may have fallen back for this request.
            // The default spawn still uses the saved model, not the fallback.
            if let (Some(routed), Some(selected)) = (managed_model, saved.as_deref())
                && routed != selected
            {
                return None;
            }
            let child_window = managed_model
                .filter(|_| remaining > 0)
                .filter(|_| {
                    !self
                        .coordination
                        .engine_routes
                        .as_ref()
                        .is_some_and(|routes| routes.child_dispatch_held())
                })
                .and_then(|id| self.inference.default_child_window(id));
            Some(AgentRoom {
                remaining,
                child_window,
            })
        })
    }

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
                    let spawned = coordination
                        .spawn(
                            actor,
                            operation,
                            session,
                            args,
                            SpawnCheckout {
                                context: &self.tool_context,
                                inference: &self.inference,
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
                    let request = coordination
                        .mail_request(operation, session, args)
                        .await
                        .map_err(|error| refused(Act::Send, &error))?;
                    let outcome = coordination
                        .apply_mail(actor, request, Act::Send, &self.inference, &cancellation)
                        .await?;
                    let AgentCommandResult::Mail(mail) = outcome.result else {
                        return Err(ToolError::Uncertain(
                            "unexpected coordinated mail receipt".into(),
                        ));
                    };
                    mail_output(&mail)
                }
                CoordinatedCall::FollowUp(args) => {
                    let request = match (args.objective, args.question) {
                        (Some(_), Some(_)) => {
                            return Err(ToolError::Refused(
                                "Choose a question or a new objective for the follow-up.".into(),
                            ));
                        }
                        (None, Some(body)) => Some((MailKind::Question, body)),
                        (Some(body), None) => Some((MailKind::Redirect, body)),
                        (None, None) => None,
                    };
                    let mail = request.map(|(kind, body)| {
                        Box::new(AgentMail {
                            id: MailId(operation.0),
                            from: session,
                            to: args.agent_id,
                            reply_to: None,
                            kind,
                            body,
                            attachments: Vec::new(),
                        })
                    });
                    let outcome = coordination
                        .apply_mail(
                            actor,
                            AgentRequest {
                                id: operation,
                                command: AgentCommand::FollowUp {
                                    id: args.agent_id,
                                    mail,
                                },
                            },
                            Act::Change,
                            &self.inference,
                            &cancellation,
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
                CoordinatedCall::MediaSetup(kind) => {
                    coordination
                        .install_media(session, kind, self.first_prompt, &cancellation)
                        .await?
                }
                CoordinatedCall::BackgroundJobs => {
                    let Some(host) = self.tool_context.jobs.as_ref() else {
                        return Err(ToolError::Refused(
                            "Background jobs are unavailable on this turn.".into(),
                        ));
                    };
                    let jobs = coordination
                        .journal
                        .call(move |store| {
                            store
                                .running_jobs(Some(session))?
                                .into_iter()
                                .map(|job| Ok((store.is_monitor_job(&job)?, job)))
                                .collect::<quip_store::Result<Vec<_>>>()
                        })
                        .await
                        .map_err(|error| refused(Act::Read, &error))?;
                    let now = crate::now_ms();
                    let rows = jobs.into_iter().map(|(monitor, job)| {
                        serde_json::json!({
                            "job_id": job.id,
                            "short_id": job.id.short(),
                            "kind": if monitor { "monitor" } else { "shell" },
                            "elapsed_seconds": now.saturating_sub(job.started_at) / 1000,
                            "timeout_at_ms": (job.timeout_at != JobRecord::NO_TIMEOUT).then_some(job.timeout_at),
                            "command_preview": host.command_preview(&job.command),
                        })
                    }).collect::<Vec<_>>();
                    output(&serde_json::json!({"running_jobs": rows}))?
                }
                CoordinatedCall::List(args) if args.capacity => {
                    if args.models || args.after.is_some() || args.limit.is_some() {
                        return Err(ToolError::Refused("Use capacity=true by itself.".into()));
                    }
                    let capacity = self
                        .inference
                        .child_capacity(session, || coordination.policy(coordination.settings()))
                        .await
                        .map_err(ToolError::Refused)?;
                    output(&serde_json::json!({ "capacity": capacity }))?
                }
                CoordinatedCall::List(args) if args.models => {
                    output(&self.inference.child_models())?
                }
                CoordinatedCall::List(args) => {
                    let records = coordination
                        .journal
                        .call(move |store| {
                            store.agent_list_page(
                                session,
                                args.after,
                                args.limit.unwrap_or(PAGE).min(PAGE),
                            )
                        })
                        .await
                        .map_err(|error| refused(Act::Read, &error))?;
                    let ceiling = coordination.settings().permissions;
                    let entries: Vec<_> = records
                        .iter()
                        .map(|child| list_entry(child, ceiling))
                        .collect();
                    output(&entries)?
                }
                CoordinatedCall::Result(args) => {
                    let blobs = coordination.blobs.clone();
                    let report = coordination
                        .journal
                        .call(move |store| {
                            let child = direct_child(store, session, args.agent_id)?;
                            schedule::result_page(store, child, args.latest_answer)
                        })
                        .await
                        .map_err(|error| match error {
                            StoreError::NotFound { kind: "agent", .. } => {
                                ToolError::Refused(quip_types::AGENT_RESULT_TARGET_HINT.into())
                            }
                            _ => refused(Act::Read, &error),
                        })?;
                    let report = tokio::task::spawn_blocking(move || {
                        report.read(&blobs, args.offset, args.source)
                    })
                    .await
                    .map_err(|_| ToolError::Refused("Could not retrieve child text".into()))?
                    .map_err(|error| refused(Act::Read, &error))?;
                    output(&report)?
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
                    let act = match args.mode {
                        AgentInterruptMode::Pause => Act::Pause,
                        AgentInterruptMode::Close => Act::Close,
                    };
                    let child = coordination
                        .journal
                        .call(move |store| direct_child(store, session, args.agent_id))
                        .await
                        .map_err(|error| refused(act, &error))?;
                    let policy = coordination.policy(coordination.settings());
                    let outcome = coordination
                        .apply_known(
                            actor,
                            AgentRequest {
                                id: operation,
                                command: args.into_update(child.revision),
                            },
                            policy,
                            act,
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
                CoordinatedCall::WakeTimer(action) => {
                    if !self.wake_timers {
                        return Err(ToolError::Refused(
                            "Wake timers require an ordinary turn in a saved root chat.".into(),
                        ));
                    }
                    action
                        .validate()
                        .map_err(|why| ToolError::Refused(why.to_owned()))?;
                    let changing = !matches!(action, quip_types::WakeTimerAction::List);
                    let receipt = coordination
                        .journal
                        .call(move |store| {
                            store.wake_timer(lease, invocation, action, crate::now_ms())
                        })
                        .await
                        .map_err(|error| {
                            if refusable(&error) {
                                ToolError::Refused(refusal(Act::Change, &error))
                            } else {
                                ToolError::Uncertain(format!(
                                    "Could not confirm the timer change. {error}"
                                ))
                            }
                        })?;
                    if changing {
                        coordination.signal();
                    }
                    output(&receipt)?
                }
                CoordinatedCall::Wait(wait) => {
                    let registered = coordination
                        .journal
                        .call(move |store| {
                            store.register_agent_wait_receipt(
                                lease,
                                invocation,
                                &wait,
                                crate::now_ms(),
                            )
                        })
                        .await;
                    let dependency = match registered {
                        Ok(waiting) => waiting,
                        Err(error) if refusable(&error) => {
                            return Err(ToolError::Refused(refusal(Act::Wait, &error)));
                        }
                        Err(error) => match coordination
                            .journal
                            .call(move |store| {
                                match store.registered_agent_wait(lease, invocation)? {
                                    Some(true) => Ok(Some(store.agent_wait(session)?)),
                                    Some(false) => Ok(Some(None)),
                                    None => Ok(None),
                                }
                            })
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
                    let waiting = dependency.is_some();
                    return Ok(CoordinatedResult {
                        result: output(
                            &serde_json::json!({ "waiting": waiting, "dependency": dependency.unwrap_or(wait) }),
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

/// Show assignment restrictions even when settings leave them unchanged.
/// A separate effective value records any further limits from live settings.
fn list_entry(child: &quip_store::AgentListEntry, ceiling: AgentPermissions) -> serde_json::Value {
    let mut entry = serde_json::json!({
        "id": child.id, "model": child.model, "state": child.state,
        "objective": child.objective, "workspace": child.workspace,
    });
    if let Some(effort) = &child.effort {
        entry["effort"] = serde_json::json!(effort);
    }
    if child.permissions != AgentPermissions::FULL {
        entry["permissions"] = serde_json::json!(child.permissions);
    }
    let effective = child.permissions.intersect(ceiling);
    if effective != child.permissions {
        entry["effective_permissions"] = serde_json::json!(effective);
    }
    entry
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
    Close,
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
            Self::Close => "Not closed",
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
    #[cfg(test)]
    pub(super) fn agent_tools(
        &self,
        session: SessionId,
        context: &ToolContext,
    ) -> Arc<dyn CoordinatedTools> {
        Arc::new(self.agent_tools_for(
            session,
            context,
            self.chat_inference_for(&self.journal, &self.turn_settings()),
            false,
            None,
        ))
    }

    pub(super) fn agent_tools_for(
        &self,
        session: SessionId,
        context: &ToolContext,
        inference: chat_models::ChatInference,
        wake_timers: bool,
        registration: Option<&secrets::Registration>,
    ) -> ModelCoordination {
        ModelCoordination {
            first_prompt: false,
            writers: Vec::new(),
            working: None,
            review: None,
            review_checkpoint: false,
            review_index: None,
            writable: false,
            secret_work: registration.map(secrets::Registration::service),
            wake_timers,
            inference,
            coordination: self.coordination.clone(),
            session,
            tool_context: context.clone(),
        }
    }

    pub(crate) fn agent_signal(&self) -> Arc<Notify> {
        self.coordination.signal.clone()
    }

    /// What reads of agent mail on client connections take from this
    /// daemon's settings and engine.
    pub(crate) fn mail_views(&self) -> MailViews {
        MailViews(self.coordination.clone(), self.jobs.clone())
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

    /// Snapshot the current catalog without provider discovery. The
    /// connection polls the estimate so a stalled journal cannot hold up
    /// the supervisor, even if a client abandons its first page.
    pub(crate) fn agent_estimate(
        &self,
        parent: SessionId,
    ) -> Option<impl Future<Output = Option<AdditionalAgents>> + Send + 'static> {
        let hot = match &self.live_settings {
            Some(live) => Some(live.observed()?),
            None => None,
        };
        let turn = self.settings_from(hot);
        let coordination = self.coordination.clone();
        let settings = coordination.observed_settings()?;
        let inference = self.chat_inference_for(&self.journal, &turn);
        Some(async move {
            let report = inference
                .child_capacity_report(parent, || coordination.policy(settings))
                .await
                .ok()?;
            if let Some(live) = &coordination.live_settings
                && live.observed()?.generation != turn.generation
            {
                return None;
            }
            (coordination.observed_settings()? == settings).then_some(report.additional_agents)
        })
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
            User::DecideModel { .. } | User::DecideMedia { .. } => {
                return Err(protocol(
                    ErrorCode::InvalidRequest,
                    "Expected an attached terminal for this decision",
                ));
            }
            User::Spawn(args) => {
                let session = self
                    .journal
                    .get_session(parent)
                    .await
                    .map_err(store_error)?;
                let prepared = self.prepare_execution(session)?;
                let external = self.external_chat(&self.journal, parent, None).await;
                let inference = self
                    .chat_inference_for(&self.journal, &self.turn_settings())
                    .with_external(external);
                return self
                    .coordination
                    .spawn(
                        actor,
                        id,
                        parent,
                        *args,
                        SpawnCheckout {
                            context: &prepared.tool_context,
                            inference: &inference,
                            model_tool: None,
                            cancellation: Cancellation::new(),
                        },
                    )
                    .await
                    .map(|spawned| ServerResult::AgentCommand(Box::new(spawned.outcome)))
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
                    .change_child(parent, id, agent_id, expected_revision, AgentState::Paused)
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
                self.change_child(parent, id, agent_id, expected_revision, AgentState::Pending)
                    .await
            }
            User::Cancel {
                agent_id,
                expected_revision,
            } => {
                self.change_child(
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

pub(crate) fn child_instruction(child: &AgentRecord) -> String {
    format!(
        "\n\nYou are delegated agent {} reporting to {}. Your parent assigned the task below. Work within your assigned workspace ({}) and tool permissions. \
         If bash is unavailable, inspect files with read, grep, find or ls when offered. If still blocked, ask your parent for the missing evidence with agent_send kind=question when allowed, or return partial findings and say what remains unverified. \
         Do this assignment yourself by default. Avoid delegating small steps or adding optional work. Parent messages arrive automatically. Never poll. After asking a question, you do not need agent_wait. End your turn and Quip wakes you with the answer. When done, finish with your final message or send agent_send kind result alone. Use kind answer for a question during work. Do not repeat an answer or send acknowledgements.\n\nDelegated task (JSON string): {}",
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
        format!(
            "Turn {pronoun} on with /permissions or in /settings, under Agent permissions and \
             coordination."
        )
    } else {
        format!(
            "The user can turn {pronoun} on at any time with /permissions or in /settings, under \
             Agent permissions and coordination."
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

    #[tokio::test]
    async fn observer_memory_respects_the_turn_cap_and_the_separate_review_grant() {
        use crate::execution::tests::Fixture;
        for permissions in [NO_SHELL, AgentPermissions::FULL] {
            let fixture = Fixture::with(|_, config| config.agents.permissions = permissions).await;
            let run = fixture.begin().await;
            let session = fixture.journal.get_session(run.session_id).await.unwrap();
            let supervisor = &fixture.supervisor;
            let prepared = supervisor.prepare_execution(session).unwrap();
            let mut tools = supervisor.agent_tools_for(
                run.session_id,
                &prepared.tool_context,
                supervisor.chat_inference_for(&fixture.journal, &prepared.turn),
                false,
                None,
            );
            let copy = supervisor
                .coordination
                .memory
                .working(run.session_id)
                .unwrap();
            std::fs::write(copy.path(), "Original").unwrap();
            copy.flush().unwrap();
            tools.working = Some(Arc::new(copy));
            assert_eq!(tools.observer_memory().await.as_deref(), Some("Original"));
            assert!(!tools.refine_memory("Original".into(), "Edit".into()).await);

            // A reviewer also has a read-only assignment, with a dedicated
            // write grant to these notes while the ceiling remains full.
            tools.review = Some(fixture.journal.get_branch(run.branch_id).await.unwrap());
            let allowed = permissions == AgentPermissions::FULL;
            assert_eq!(tools.observer_memory().await.is_some(), allowed);
            assert_eq!(
                tools.refine_memory("Original".into(), "Edit".into()).await,
                allowed
            );
        }
    }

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
                     turn it on at any time with /permissions or in /settings, under Agent \
                     permissions and coordination. Nothing was started.",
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
                "Starting sub-agents is turned off in Quip's agent permissions. Turn it on with \
                 /permissions or in /settings, under Agent permissions and coordination. Nothing \
                 was started."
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
                       time with /permissions or in /settings, under Agent permissions and \
                       coordination. Nothing was started."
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
                 off in Quip's agent permissions. Turn them on with /permissions or in /settings, \
                 under Agent permissions and coordination. Nothing was started."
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
