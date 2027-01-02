//! Daemon-owned turn supervision. Clients only submit work and observe records.

mod agents;
mod branch_summary;
mod chat_models;
pub(crate) mod environment;
mod extension_commands;
pub(crate) mod external;
pub(crate) mod first_turn;
pub(crate) mod goals;
mod jobs;
mod mcp_controls;
pub(crate) mod reload;
mod supersede;
mod user_shell;
use agents::secrets::ReviewStart;
pub(crate) use agents::secrets::{ReviewRoot, SecretConnection};
pub(crate) use agents::{MailViews, child_instruction, deliver_external_without_engine};
pub(crate) use branch_summary::SummaryHistory;
pub(crate) use chat_models::{
    BackendModels, ContextChoices, DaemonDisplay, GenerationCapacity, ImportDestination,
};
pub use jobs::JobConfig;

use crate::{
    EnvironmentStore, LightpandaConfig, Result, RuntimeError, RuntimePaths,
    browser::Browsers,
    ephemeral::EphemeralChat,
    extensions::Extensions,
    journal::JournalHandle,
    live::LivePreviews,
    mcp::McpServers,
    resources::{BuiltinSkills, ChatSkillPaths, SkillOrder, TurnResources},
    trust::{ProjectTrust, TrustContext},
};
use quip_agent::{
    bridge::{RequestOptions, StoredArtifacts},
    compaction::{CompactionPolicy, SystemTokenCache},
    executor::{AnswerMode, Executor, Journal, RetryPolicy, RunOptions},
};
use quip_models::{
    EndpointConfig, OpenAiProvider, ProviderProfile, StreamLimits, vision::ImageTokenProfile,
};
pub use quip_store::MailLimits;
use quip_store::{BlobStore, CommandDisposition};
use quip_tools::skills::{DiscoveryLimits, SkillPaths, SkillSettings};
use quip_tools::{ToolError, native::*};
use quip_types::*;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{
    sync::{Semaphore, mpsc, oneshot},
    task::{Id, JoinError, JoinSet},
};

/// The daemon host supplies the installer. The model can choose only the
/// kind. The daemon creates the private directory after terminal approval.
pub type MediaInstaller = fn(
    PathBuf,
    MediaKind,
    tokio::sync::watch::Sender<MediaProgress>,
) -> std::pin::Pin<Box<dyn Future<Output = bool> + Send>>;

/// Explicit endpoint configuration for development and externally managed engines.
/// Managed settings and service ownership are added above this layer.
#[derive(Clone)]
pub struct ExecutionConfig {
    pub provider: OpenAiProvider,
    pub policy: CompactionPolicy,
    pub request_options: RequestOptions,
    pub exec_helper: PathBuf,
    pub media_installer: Option<MediaInstaller>,
    pub base_system_prompt: String,
    /// Shared with each run, so a long prompt is not copied per turn.
    pub custom_system_prompt: Arc<str>,
    /// Prompt-injection defenses without live settings. With them, each
    /// model request reads `[security]` again.
    pub security: quip_types::SecurityPreferences,
    pub inference_slots: usize,
    pub max_active_runs: usize,
    pub skill_settings: SkillSettings,
    /// The saved `[thinking]` levels the daemon started with. Saved settings
    /// replace them at each turn start; a daemon without them keeps these.
    pub thinking: ThinkingPreferences,
    /// `[providers]`, when the daemon has no live settings.
    pub providers: crate::settings::ProvidersSettings,
    /// The automatic retry of a transiently failed model request, when the
    /// daemon has no live settings; with them, each failure reads `[retry]`
    /// again. A configuration built here retries nothing; one built from
    /// saved settings takes their `[retry]`.
    pub retry: RetryPolicy,
    /// Explicit paths override captured HOME/CODEX_HOME/CLAUDE_CONFIG_DIR.
    pub skill_paths: Option<SkillPaths>,
    pub skill_limits: DiscoveryLimits,
    pub lightpanda: Option<LightpandaConfig>,
    pub(crate) managed_inference: Option<crate::engine::omlx::ManagedInference>,
    pub(crate) engine_routes: Option<Arc<crate::engine::EngineRoutes>>,
    pub(crate) chat_models: Arc<[ChatModel]>,
    pub agents: AgentSettings,
    /// The `[tools]` table the daemon started with, in force until the
    /// saved file's table reads.
    pub tools: ToolSettings,
    /// Rate limits on turns that agent mail starts. They are constants, not
    /// settings; tests override them here.
    pub mail_limits: MailLimits,
    /// When a long `bash` call detaches into a background job, and how many
    /// jobs may run. Constants as well.
    pub jobs: JobConfig,
    /// Read-only process evidence for interrupted workspace operations.
    pub process_inspector: Arc<dyn process::ProcessInspector>,
    pub(crate) agents_from_settings: bool,
    /// The effective context ceiling. For an endpoint Quip does not manage,
    /// `policy.context_window` matches its limit. A managed engine resolves
    /// it at each launch, and `policy` stays at the backend's maximum so
    /// each request's route can carry the generation's ceiling.
    pub(crate) capacity: crate::capacity::ContextCapacity,
    /// The profile whose capacity receipt lowers an external endpoint's
    /// configured limit at startup. Managed engines resolve their own at
    /// each launch.
    pub(crate) capacity_target: Option<crate::capacity::CapacityTarget>,
    /// What a managed launch applied, for `capacity/applied.json`. Only a
    /// launched generation has one.
    pub(crate) launched: Option<crate::capacity::AppliedCapacity>,
    /// The configured model passed the separate single-request trial.
    pub(crate) full_window: bool,
    /// Ordinary windows staged by model. A chat can request these without
    /// changing the automatic sizes recorded in the launch capacity.
    pub(crate) staged_windows: std::collections::BTreeMap<String, u64>,
    /// The capacity of each other model a managed generation serves beside
    /// the configured one, whose capacity is `capacity`. Empty while the
    /// engine serves one model.
    pub(crate) other_capacity: Vec<(String, crate::capacity::ContextCapacity)>,
    /// Linux placement and inference must update the same health record.
    pub(crate) worker_health:
        std::collections::BTreeMap<String, Arc<crate::capacity::health::HealthMonitor>>,
    /// Large system prompts counted by the backend's tokenizer. One daemon
    /// shares them between its runs, its display profiles and its imports,
    /// since clones share the counts.
    pub(crate) system_tokens: SystemTokenCache,
}

/// The policy a capacity receipt in `state_dir` gives `policy`, with the
/// capacity behind it. A measurement the policy cannot use is ignored, so the
/// configured limit applies.
pub(crate) fn receipt_policy(
    policy: CompactionPolicy,
    target: &crate::capacity::CapacityTarget,
    state_dir: &std::path::Path,
) -> (CompactionPolicy, crate::capacity::ContextCapacity) {
    let capacity = target.resolve(state_dir);
    match policy.with_ceiling(Some(capacity.limit)) {
        Ok(limited) => (limited, capacity),
        Err(_) => {
            let capacity = capacity.without_measurement();
            let limited = policy.with_ceiling(Some(capacity.limit)).unwrap_or(policy);
            (limited, capacity)
        }
    }
}

impl ExecutionConfig {
    pub fn qwen(
        endpoint: &str,
        model: &str,
        exec_helper: PathBuf,
        context_tokens: u64,
        output_tokens: u32,
    ) -> Result<Self> {
        Self::qwen_with_endpoint(
            EndpointConfig::new(endpoint)
                .map_err(|error| RuntimeError::State(error.to_string()))?,
            model,
            exec_helper,
            context_tokens,
            output_tokens,
        )
    }

    /// An endpoint Quip does not manage may preprocess images differently from
    /// oMLX, so image prompts are charged the largest Qwen4 expansion of the
    /// known backends.
    pub fn qwen_with_endpoint(
        endpoint: EndpointConfig,
        model: &str,
        exec_helper: PathBuf,
        context_tokens: u64,
        output_tokens: u32,
    ) -> Result<Self> {
        Self::with_profile(
            endpoint,
            Self::external_profile(model),
            exec_helper,
            context_tokens,
            output_tokens,
        )
    }

    pub(crate) fn external_profile(model: &str) -> ProviderProfile {
        ProviderProfile {
            image_tokens: ImageTokenProfile::Qwen4Conservative,
            ..ProviderProfile::qwen_omlx(model)
        }
    }

    /// An external endpoint's profile for its configured wire format. A
    /// llama.cpp server gets the template and reasoning format fields.
    /// Budgets and live controls require a managed route. Charge external
    /// images conservatively since Quip does not pin that server.
    pub(crate) fn external_profile_for(
        model: &str,
        protocol: crate::settings::ExternalProtocol,
    ) -> ProviderProfile {
        match protocol {
            crate::settings::ExternalProtocol::OpenAi => Self::external_profile(model),
            crate::settings::ExternalProtocol::LlamaCpp => ProviderProfile {
                image_tokens: ImageTokenProfile::Qwen4Conservative,
                ..ProviderProfile::qwen_llama_cpp(model)
            },
        }
    }

    /// The managed oMLX server, whose image preprocessing Quip pins.
    #[cfg(test)]
    pub(crate) fn omlx_with_endpoint(
        endpoint: EndpointConfig,
        model: &str,
        exec_helper: PathBuf,
        context_tokens: u64,
        output_tokens: u32,
    ) -> Result<Self> {
        Self::with_profile(
            endpoint,
            ProviderProfile::qwen_omlx(model),
            exec_helper,
            context_tokens,
            output_tokens,
        )
    }

    #[cfg(test)]
    pub(crate) fn llama_with_endpoint(
        endpoint: EndpointConfig,
        model: &str,
        exec_helper: PathBuf,
        context_tokens: u64,
        output_tokens: u32,
    ) -> Result<Self> {
        Self::with_profile(
            endpoint,
            ProviderProfile::qwen_llama_cpp(model),
            exec_helper,
            context_tokens,
            output_tokens,
        )
    }

    /// The configuration a daemon serves `backend`'s models with, through
    /// `endpoint`.
    pub(crate) fn for_backend(
        endpoint: EndpointConfig,
        backend: BackendModels,
        exec_helper: PathBuf,
    ) -> Result<Self> {
        let BackendModels {
            provider,
            models,
            profile,
            context_tokens,
            output_tokens,
            capacity_target,
            launch_target: _,
            other_targets: _,
            local: _,
        } = backend;
        let mut config = Self::with_profile(
            endpoint,
            profile,
            exec_helper,
            context_tokens,
            output_tokens,
        )?;
        config.configure_chat_models(provider, models.iter().map(String::as_str));
        config.capacity_target = capacity_target;
        Ok(config)
    }

    fn with_profile(
        endpoint: EndpointConfig,
        mut profile: ProviderProfile,
        exec_helper: PathBuf,
        context_tokens: u64,
        output_tokens: u32,
    ) -> Result<Self> {
        profile.max_output_tokens = output_tokens;
        let model = chat_models::chat_model(
            &profile.model,
            "OpenAI-compatible",
            profile.supports_reasoning(),
        );
        let provider = OpenAiProvider::new(endpoint, profile, StreamLimits::default())
            .map_err(|error| RuntimeError::State(error.to_string()))?;
        let policy = CompactionPolicy::for_capacity(context_tokens, u64::from(output_tokens))
            .map_err(|error| RuntimeError::State(error.to_string()))?;
        let mut config = Self {
            provider,
            policy,
            request_options: RequestOptions {
                max_output_tokens: Some(policy.output_tokens as u32),
                ..RequestOptions::default()
            },
            exec_helper,
            media_installer: None,
            base_system_prompt: quip_agent::context::DEFAULT_SYSTEM_PROMPT.into(),
            custom_system_prompt: Arc::default(),
            security: quip_types::SecurityPreferences::default(),
            inference_slots: 1,
            max_active_runs: 64,
            skill_settings: SkillSettings::default(),
            thinking: ThinkingPreferences::default(),
            providers: Default::default(),
            retry: RetryPolicy::DISABLED,
            skill_paths: None,
            skill_limits: DiscoveryLimits {
                max_index_bytes: 64 * 1024,
                ..DiscoveryLimits::default()
            },
            lightpanda: None,
            managed_inference: None,
            engine_routes: None,
            chat_models: Arc::from([model]),
            agents: AgentSettings::default(),
            tools: ToolSettings::default(),
            mail_limits: MailLimits::default(),
            jobs: JobConfig::default(),
            process_inspector: Arc::new(process::SystemInspector::default()),
            agents_from_settings: false,
            capacity: crate::capacity::ContextCapacity::configured(context_tokens),
            capacity_target: None,
            launched: None,
            full_window: false,
            staged_windows: Default::default(),
            other_capacity: Vec::new(),
            worker_health: Default::default(),
            system_tokens: SystemTokenCache::default(),
        };
        config.refresh_chat_model_limits();
        Ok(config)
    }

    /// Lower the configured ceiling to a matching capacity receipt in the
    /// private state directory. Without one the configured limit applies.
    /// Only an external endpoint has a target here; a managed engine
    /// resolves its receipt each time it launches a generation.
    pub(crate) fn apply_capacity_receipt(&mut self, state_dir: &std::path::Path) {
        let Some(target) = &self.capacity_target else {
            return;
        };
        let (policy, capacity) = receipt_policy(self.policy, target, state_dir);
        self.policy = policy;
        self.request_options.max_output_tokens =
            Some(u32::try_from(policy.output_tokens).unwrap_or(u32::MAX));
        self.capacity = capacity;
        self.refresh_chat_model_limits();
    }

    fn validate(&self) -> Result<()> {
        if !self.exec_helper.is_absolute() || !self.exec_helper.is_file() {
            return Err(RuntimeError::State(
                "execution helper must be an existing absolute file".into(),
            ));
        }
        if !(1..=64).contains(&self.inference_slots) || !(1..=64).contains(&self.max_active_runs) {
            return Err(RuntimeError::State(
                "inference and active-run limits must be between 1 and 64".into(),
            ));
        }
        Ok(())
    }
}

enum TurnStart {
    Prompt(Option<CommandId>, Option<Box<ReviewStart>>),
    Held(GoalTarget),
    Resume,
}

pub(crate) struct Control {
    pub review_start: Option<Box<ReviewStart>>,
    pub action: ClientAction,
    pub launch: Arc<LaunchResources>,
    pub reply: oneshot::Sender<std::result::Result<ServerResult, ProtocolError>>,
    pub ephemeral: Option<Arc<EphemeralChat>>,
    pub first: Option<first_turn::Preparation>,
    pub mcp_review: Option<Box<crate::trust::McpReview>>,
    /// One-use correlation generated by this connection. Never a wire ID.
    pub gent_submission: Option<CommandId>,
    pub _activity: Option<crate::lifecycle::Activity>,
    /// The traced request this answers (performance trace).
    pub caller: crate::perf_trace::daemon::Caller,
}

struct ActiveRun {
    /// A managed model chosen when this turn began. The saved default
    /// may change while it runs.
    turn_models: Option<Arc<chat_models::TurnModels>>,
    /// Rebuild unsent work when a chat saves a different window.
    context_updates: tokio::sync::watch::Sender<()>,
    ephemeral: Option<Arc<EphemeralChat>>,
    lease: RunLease,
    session_id: SessionId,
    directory: PathBuf,
    shared_writer: Option<Arc<SharedWriter>>,
    /// A one-turn answer run, which only reads and sends mail: it neither
    /// waits for a shared directory nor keeps one busy.
    answering: bool,
    coordinated_turn: bool,
    cancellation: Cancellation,
    /// Cancelled to pause the run at its next boundary; a child of
    /// `cancellation`.
    generation_stop: Cancellation,
    /// The goal controller already recorded a halt. Let this attempt
    /// finish its next tool before stopping, even if the client left.
    stop_after_tool: Option<Cancellation>,
    task: Id,
    goal: Option<GoalId>,
    /// For a goal attempt, the settings ceiling its checks last read.
    last_ceiling: Option<Arc<goals::LastCeiling>>,
}

enum RunOrigin {
    // The terminal cannot poll a promoted draft until it gets the receipt.
    FirstPrompt,
    Interactive(Option<Box<ReviewStart>>),
    Goal,
    Assignment,
    Unattended,
}

/// The active turn and every job it detaches share this marker. A parent
/// observes the marker weakly so it cannot extend the child's reservation.
#[derive(Debug)]
struct SharedWriter {
    parent: SessionId,
    agent: AgentId,
}

impl SharedWriter {
    fn for_child(child: &AgentRecord) -> Option<Arc<Self>> {
        (matches!(child.workspace, AgentWorkspace::Shared)
            && child.permissions.files == AgentFileAccess::ReadWrite)
            .then(|| {
                Arc::new(Self {
                    parent: child.parent_id,
                    agent: child.id,
                })
            })
    }
}

struct PreparedExecution {
    writers: Vec<std::sync::Weak<SharedWriter>>,
    session_id: SessionId,
    ephemeral: Option<Arc<EphemeralChat>>,
    tool_context: ToolContext,
    skill_paths: Option<ChatSkillPaths>,
    turn: TurnSettings,
    root_session: bool,
    child: Option<AgentRecord>,
    /// The chat's external provider context; `None` without a snapshot.
    external: Option<chat_models::ExternalChat>,
    /// Removes the chat's credential values from tool and `!` results.
    secrets: Arc<quip_agent::redact::SecretRedactor>,
}

/// The settings one run reads when it starts. A running turn keeps them;
/// `[providers]` is read again at each model request instead
/// (`chat_models::ProvidersSource`).
struct TurnSettings {
    /// Immutable selection for this requesting connection. Background
    /// work and delegated agents use their ordinary settings.
    launch: Arc<LaunchResources>,
    /// Changes whenever the values below change.
    generation: u64,
    custom_system_prompt: Arc<str>,
    skill_settings: SkillSettings,
    /// The daemon's compaction policy with the `[context]` settings.
    policy: CompactionPolicy,
    /// The saved default and per-model thinking levels.
    thinking: ThinkingPreferences,
    /// The saved model for a chat without a choice of its own. A managed
    /// run resolves it against the available models once at startup.
    default_model: Option<String>,
}

impl TurnSettings {
    fn has_launch_prompt(&self) -> bool {
        self.launch.system_prompt.is_some() || !self.launch.append_system_prompt.is_empty()
    }
}

pub(crate) struct Supervisor {
    resource_config_dir: PathBuf,
    /// The settings and state directories and the Lightpanda program a
    /// restricted agent may not write.
    protected_paths: quip_agent::executor::QuipPaths,
    /// The daemon's directories, canonical, which a `quip` run by a chat's
    /// processes connects to.
    quip_paths: RuntimePaths,
    /// The secret behind delimiter IDs, from `<state>/keys/untrusted-v1`.
    /// `None` when the file could not be read or created: executors then use
    /// a key made for this process.
    marker_key: Option<quip_agent::untrusted::MarkerKey>,
    /// The skills shipped with Quip, which chat inventories share.
    builtin_skills: BuiltinSkills,
    config: ExecutionConfig,
    journal: JournalHandle,
    pub(crate) ephemeral_chats: crate::ephemeral::EphemeralChats,
    environments: EnvironmentStore,
    tools: Arc<NativeTools>,
    blobs: Arc<BlobStore>,
    admission: Arc<Semaphore>,
    preparation_admission: Arc<Semaphore>,
    /// Saved settings read at each turn start. Without them the turn
    /// settings stay those in `config`.
    live_settings: Option<Arc<crate::settings::LiveSettings>>,
    /// How many goals startup recovery paused because the saved settings do
    /// not resume goals after a restart. Lifecycle inspections report it.
    goals_paused_at_startup: u64,
    /// Claude resolutions, endpoint memories and per-chat estimate state.
    external: Arc<external::ExternalProviders>,
    browsers: Option<Browsers>,
    mcp: McpServers,
    extensions: Extensions,
    /// Project trust, which the daemon's connections share.
    trust: Arc<ProjectTrust>,
    /// Notified when a turn adds a chat to the MCP or extension table.
    tool_signal: Arc<tokio::sync::Notify>,
    coordination: Arc<agents::Coordination>,
    /// Set while a scheduler held back a turn because the agent settings
    /// cannot be read, until the daemon's watch finds them readable.
    settings_watch: bool,
    /// While goal work waits for a permission, what the last check of that
    /// work read of the settings. A change at the watch's tick checks the
    /// work again.
    permission_watch: Option<goals::PermissionWatch>,
    jobs: Arc<jobs::JobMonitor>,
    stopping: bool,
    active: HashMap<RunId, ActiveRun>,
    goal_wake_at: Option<TimestampMs>,
    /// When rate limits let deferred agent mail start its turn.
    agent_wake_at: Option<TimestampMs>,
    /// One extra pass after a setup failure. Other signals and rate-limit
    /// checks can run earlier without consuming this retry.
    setup_retry_at: Option<TimestampMs>,
    /// When the next agent notice is due: a wait timeout, a cycle notice or
    /// a reminder.
    agent_notice_at: Option<TimestampMs>,
    /// When goals blocked on their chat's directory or snapshot, and agents
    /// paused for it, next check whether it came back; `None` while none is
    /// known.
    binding_recheck_at: Option<TimestampMs>,
    /// Skipped wakes, by chat and safe problem kind. Forget a diagnostic
    /// after successful preparation or an explicit binding change.
    binding_skips: std::collections::HashSet<(SessionId, &'static str)>,
    tasks: JoinSet<(RunLease, std::result::Result<(), String>)>,
    branch_summaries: branch_summary::BranchSummaries,
    review_parents: HashMap<SessionId, SessionId>,
    user_shells: user_shell::UserShells,
    pub(crate) previews: LivePreviews,
}

pub(crate) enum TaskCompletion {
    Turn(std::result::Result<(RunLease, std::result::Result<(), String>), JoinError>),
    BranchSummary(branch_summary::SummaryCompletion),
    UserShell(user_shell::Completion),
    ExtensionCommand,
}

impl Supervisor {
    pub fn new(
        config: ExecutionConfig,
        paths: &RuntimePaths,
        journal: JournalHandle,
        live_settings: Option<Arc<crate::settings::LiveSettings>>,
        guard_model_shells: bool,
    ) -> Result<Self> {
        config.validate()?;
        let blobs = Arc::new(
            BlobStore::open(paths.state.join("blobs"))
                .map_err(|error| RuntimeError::State(error.to_string()))?,
        );
        let tools = Arc::new(if guard_model_shells {
            NativeTools::new().with_shell_guard()
        } else {
            NativeTools::new()
        });
        let tool_signal = Arc::new(tokio::sync::Notify::new());
        // One set of settings readers, so every check knows what the others
        // last found, starting from the settings the daemon started with.
        let settings = crate::SettingsStore::open(&paths.config)
            .map_err(|error| RuntimeError::State(error.to_string()))?;
        settings.start_with(config.agents);
        settings.start_tools_with(config.tools.clone());
        // Written at start when the settings offer them, or else by the
        // first turn or inventory whose live settings do.
        let builtin_skills = BuiltinSkills::new(&paths.state);
        builtin_skills.root(&config.skill_settings);
        let coordination = Arc::new(agents::Coordination::new(
            journal.clone(),
            blobs.clone(),
            paths,
            tools.clone(),
            &config,
            &settings,
            live_settings.clone(),
        ));
        let trust = Arc::new(ProjectTrust::new(paths));
        let external = Arc::new(external::ExternalProviders::with_state(&paths.state));
        external.sweep_claude_sessions_at_start();
        if let Some(live) = &live_settings {
            let env = quip_external_config::EnvView::from_vars(std::env::vars_os());
            external.sweep_at_start(&live.current().providers, &env);
        }
        Ok(Self {
            resource_config_dir: paths.config.clone(),
            protected_paths: quip_agent::executor::QuipPaths {
                config: paths.config.clone(),
                state: paths.state.clone(),
                worktrees: agents::workspace::worktrees(&paths.state),
                programs: config
                    .lightpanda
                    .iter()
                    .map(|browser| browser.executable.clone())
                    .collect(),
            },
            // `new` resolves the existing directories to canonical paths.
            quip_paths: RuntimePaths::new(&paths.state, &paths.config)?,
            marker_key: quip_agent::untrusted::MarkerKey::load_or_create(
                &paths.state.join("keys").join("untrusted-v1"),
            )
            .ok(),
            builtin_skills,
            environments: EnvironmentStore::open(&paths.state)?,
            tools,
            jobs: jobs::JobMonitor::new(
                journal.clone(),
                config.jobs,
                coordination.signal_handle(),
                paths.state.join("jobs"),
                Arc::new(StoredArtifacts(blobs.clone())),
            ),
            coordination: coordination.clone(),
            settings_watch: false,
            permission_watch: None,
            blobs,
            stopping: false,
            admission: Arc::new(Semaphore::new(config.inference_slots)),
            preparation_admission: Arc::new(Semaphore::new(4)),
            live_settings,
            goals_paused_at_startup: 0,
            external,
            browsers: config
                .lightpanda
                .clone()
                .map(|browser| {
                    Browsers::new(browser, settings.clone(), config.agents_from_settings)
                })
                .transpose()?,
            mcp: McpServers::new(
                settings.clone(),
                crate::mcp::view::settings_path(paths),
                config.agents_from_settings,
                tool_signal.clone(),
                trust.clone(),
                coordination.gent_reviews.clone(),
            ),
            extensions: Extensions::new(
                settings,
                config.agents_from_settings,
                tool_signal.clone(),
                trust.clone(),
            ),
            trust,
            tool_signal,
            config,
            journal,
            ephemeral_chats: Default::default(),
            active: HashMap::new(),
            goal_wake_at: None,
            agent_wake_at: None,
            setup_retry_at: None,
            agent_notice_at: None,
            binding_recheck_at: None,
            binding_skips: std::collections::HashSet::new(),
            tasks: JoinSet::new(),
            branch_summaries: branch_summary::BranchSummaries::default(),
            review_parents: HashMap::new(),
            user_shells: Default::default(),
            previews: LivePreviews::default(),
        })
    }

    /// What hears the notices of each turn preview a client is handed: a
    /// one-time provider notice counts as shown only then (CP §3.4).
    fn notice_receipt(&self) -> crate::live::NoticeReceipt {
        let external = Arc::clone(&self.external);
        Arc::new(move |notices: &[String]| external.notices_delivered(notices))
    }

    fn engine_available(&self) -> bool {
        self.config
            .engine_routes
            .as_ref()
            .is_none_or(|routes| routes.is_available())
    }

    pub fn has_tasks(&self) -> bool {
        !self.tasks.is_empty()
            || !self.branch_summaries.tasks.is_empty()
            || !self.user_shells.tasks.is_empty()
            || self.extensions.has_commands()
    }

    pub fn has_owners(&self) -> bool {
        !self.active.is_empty() || self.has_tasks()
    }

    pub(crate) fn blocks_update(&self) -> bool {
        self.has_owners() || self.jobs.has_live_watchers()
    }

    /// Turns and summaries that use the engine, which a capacity probe's
    /// drain waits for.
    pub fn engine_owners(&self) -> usize {
        self.active.len() + self.branch_summaries.len()
    }

    /// Answer a capacity `status` with the chats a probe would affect, on
    /// a task of its own: the daemon's loop polls a running probe and its
    /// resource watchdog, so it never waits for the journal read.
    pub(crate) fn answer_capacity_status(
        &self,
        mut status: CapacityStatus,
        reply: oneshot::Sender<std::result::Result<ServerResult, ProtocolError>>,
    ) {
        let work = self.capacity_work();
        tokio::spawn(async move {
            status.work = Some(work.await);
            let _ = reply.send(Ok(ServerResult::Capacity(Box::new(status))));
        });
    }

    /// The chats a capacity probe would affect: those with a turn running
    /// and those whose goal continuation is due, which a probe holds. A
    /// journal error leaves a list empty: the answer only informs a plan.
    /// The read holds nothing of the supervisor.
    fn capacity_work(&self) -> impl Future<Output = CapacityWork> + Send + 'static {
        let mut running = Vec::new();
        for run in self.active.values() {
            if run.ephemeral.is_none() && !running.contains(&run.session_id) {
                running.push(run.session_id);
            }
        }
        let now = crate::now_ms();
        let journal = self.journal.clone();
        async move {
            journal
                .call(move |store| {
                    let chat = |session_id: SessionId| CapacityChat {
                        session_id,
                        name: store
                            .get_session(session_id)
                            .map(|session| session.name)
                            .unwrap_or_default(),
                    };
                    let mut waiting: Vec<CapacityChat> = Vec::new();
                    for goal in store.ready_goals(now, None, 16)? {
                        if !running.contains(&goal.session_id)
                            && !waiting
                                .iter()
                                .any(|chat| chat.session_id == goal.session_id)
                        {
                            waiting.push(chat(goal.session_id));
                        }
                    }
                    Ok(CapacityWork {
                        running: running.into_iter().map(chat).collect(),
                        waiting,
                    })
                })
                .await
                .unwrap_or_default()
        }
    }

    /// A capacity probe holds new turns, goal continuations, agent turns
    /// and summaries until it ends.
    pub(crate) fn dispatch_closed(&self) -> bool {
        self.config
            .engine_routes
            .as_ref()
            .is_some_and(|routes| routes.dispatch_closed())
    }

    /// Why a new turn or summary is refused while a capacity probe holds
    /// dispatch. The phrase "retry the same command ID" makes clients
    /// retry it.
    pub(crate) fn probe_hold(&self) -> Option<String> {
        self.config
            .engine_routes
            .as_ref()
            .and_then(|routes| routes.probe_hold())
    }

    fn at_active_work_limit(&self) -> bool {
        self.active.len() + self.branch_summaries.len() + self.user_shells.tasks.len()
            >= self.config.max_active_runs
    }

    /// Whether the periodic reap has anything to look at: tool sessions, or
    /// provider resolutions and ephemeral chat state that expire.
    pub fn has_tool_sessions(&self) -> bool {
        self.browsers.as_ref().is_some_and(Browsers::has_sessions)
            || self.mcp.has_chats()
            || self.extensions.has_chats()
            || self.external.has_expiring()
    }

    pub(crate) fn start_chat_discovery(&mut self) {
        self.mcp
            .start_registration(self.journal.clone(), self.quip_paths.clone());
    }

    /// Notified when a turn adds a chat to the MCP or extension table, from
    /// its own task, so the daemon evaluates [`Supervisor::has_tool_sessions`]
    /// again.
    pub fn tool_signal(&self) -> Arc<tokio::sync::Notify> {
        self.tool_signal.clone()
    }

    pub fn reap_tool_sessions(&mut self) {
        if let Some(browsers) = &mut self.browsers {
            browsers.reap_idle();
        }
        self.mcp.reap();
        self.extensions.reap();
        self.external.prune();
    }

    /// Whether the agent settings cannot be read, so the schedulers start
    /// no turn. Arms the daemon's settings watch while they cannot.
    fn settings_held(&mut self) -> bool {
        let held = matches!(
            self.coordination.ceiling(),
            quip_agent::executor::Ceiling::Held { .. }
        );
        self.settings_watch |= held;
        held
    }

    /// Reports the keys that hold turns while the agent settings cannot be
    /// read, for the status of a goal whose work waits.
    pub fn settings_hold(&self) -> goals::SettingsHold {
        let coordination = self.coordination.clone();
        Arc::new(move || match coordination.ceiling() {
            quip_agent::executor::Ceiling::Held { keys } => Some(keys),
            _ => None,
        })
    }

    /// Whether the daemon should watch the settings for the schedulers or
    /// for goal work that waits for a permission.
    pub fn watching_settings(&self) -> bool {
        self.settings_watch || self.permission_watch.is_some()
    }

    /// Runs every 500 ms while the settings watch is armed. Once the agent
    /// settings read again, both schedulers run, so the turns they held
    /// back start. Once the settings file, or the permissions it reads as,
    /// change while goal work waits for a permission, that work is checked
    /// again.
    pub async fn watch_settings(&mut self) -> Result<()> {
        if self.settings_watch
            && !matches!(
                self.coordination.ceiling(),
                quip_agent::executor::Ceiling::Held { .. }
            )
        {
            self.settings_watch = false;
            self.notify_agent_scheduler();
            self.goal_wake_at = Some(crate::now_ms());
        }
        if self.permission_settings_changed() {
            self.wake_permission_goals().await?;
        }
        Ok(())
    }

    pub fn cancel_all(&self) {
        for active in self.active.values() {
            active.cancellation.cancel();
        }
        self.branch_summaries.cancel_all();
        self.user_shells.cancel_all();
        self.extensions.cancel_commands();
    }

    pub async fn next_completion(&mut self) -> Option<TaskCompletion> {
        tokio::select! {
            result = self.tasks.join_next(), if !self.tasks.is_empty() => result.map(TaskCompletion::Turn),
            result = self.branch_summaries.tasks.join_next_with_id(), if !self.branch_summaries.tasks.is_empty() => result.map(TaskCompletion::BranchSummary),
            result = self.user_shells.tasks.join_next_with_id(), if !self.user_shells.tasks.is_empty() => result.map(TaskCompletion::UserShell),
            result = self.extensions.next_command(), if self.extensions.has_commands() => result.map(|()| TaskCompletion::ExtensionCommand),
            else => None,
        }
    }

    pub async fn finished(&mut self, result: TaskCompletion) -> Result<()> {
        let result = match result {
            TaskCompletion::Turn(result) => result,
            TaskCompletion::UserShell(result) => {
                self.finish_user_shell(result).await?;
                self.notify_agent_scheduler();
                return Ok(());
            }
            TaskCompletion::BranchSummary(result) => {
                self.finish_branch_summary(result).await;
                self.notify_agent_scheduler();
                return Ok(());
            }
            TaskCompletion::ExtensionCommand => return Ok(()),
        };
        let (lease, failure) = match result {
            Ok((lease, result)) => (Some(lease), result.err()),
            Err(error) => (
                self.active
                    .values()
                    .find_map(|run| (run.task == error.id()).then_some(run.lease)),
                Some("executor stopped before recording a terminal outcome".into()),
            ),
        };
        let Some(lease) = lease else {
            return Ok(());
        };
        let id = lease.run_id;
        let Some(run) = self.active.get(&id).filter(|run| run.lease == lease) else {
            return Ok(());
        };
        let journal = run
            .ephemeral
            .as_ref()
            .map_or(&self.journal, |chat| &chat.journal);
        if let Some(reason) = failure {
            let current = journal
                .get_run(id)
                .await
                .map_err(|error| RuntimeError::State(error.to_string()))?;
            // A stale lease fails harmlessly if the executor already fenced itself.
            // Otherwise this fences the actor and marks started effects unknown.
            let result = journal
                .execute_with_disposition(CommandRequest::new(Command::SetRunState {
                    lease: run.lease,
                    state: if current.pause_requested {
                        RunState::Paused
                    } else {
                        RunState::Interrupted
                    },
                    reason: Some(reason),
                }))
                .await;
            if let Err(error) = result {
                // A changed epoch proves this actor no longer owns the run. A
                // storage failure must stop admission instead of losing ownership.
                let current = journal
                    .get_run(id)
                    .await
                    .map_err(|error| RuntimeError::State(error.to_string()))?;
                if current.epoch == run.lease.epoch && !current.state.is_terminal() {
                    return Err(RuntimeError::State(store_error(error).message));
                }
            }
        }
        let (goal, coordinated_turn, shared_writer, ephemeral, session_id) = (
            run.goal,
            run.coordinated_turn,
            run.shared_writer.is_some(),
            run.ephemeral.is_some(),
            run.session_id,
        );
        if let Some(chat) = &run.ephemeral {
            self.journal
                .call(move |store| store.fence_ephemeral_effects(id))
                .await
                .map_err(|error| RuntimeError::State(error.to_string()))?;
            chat.previews.finish(lease);
            chat.set_active(false);
        } else {
            self.previews.finish(lease);
        }
        let last = run.last_ceiling.as_ref().and_then(|ceiling| ceiling.get());
        self.active.remove(&id);
        // Work that now waits for a permission the user granted during the
        // attempt is readied at once.
        if let Some(goal) = goal
            && self.settle_goal(goal, lease, last).await?
        {
            self.wake_permission_goals().await?;
        }
        if coordinated_turn {
            self.finish_agent_turn(id, self.stopping).await?;
            self.close_ended_child_mcp(session_id).await?;
        }
        // A root answering mail can hold a goal or a queued successor
        // just as a user turn can. Recheck after the answer controller
        // has restored the original run or released the chat.
        let independent = !ephemeral && goal.is_none();
        if !ephemeral && !self.stopping {
            // Agents whose mail this run left unread hear that it is held.
            let engine_available = self.engine_available();
            let paused_root = self.coordination.settings().mail.paused_root;
            let blobs = self.blobs.clone();
            let deferred = self
                .journal
                .call(move |store| {
                    let mut deferred = None;
                    if independent
                        && (!coordinated_turn || store.get_session(session_id)?.parent_id.is_none())
                    {
                        if let Some(record) = store.active_goal(session_id)? {
                            if record.checkpoint.status == GoalStatusKind::Blocked
                                && !store.has_chat_turn(session_id)?
                            {
                                deferred = Some(record);
                            }
                        } else {
                            goals::promote_idle_queue(store, &blobs, session_id)?;
                        }
                    }
                    store.notify_held_senders(
                        id,
                        engine_available,
                        paused_root,
                        crate::now_ms(),
                    )?;
                    Ok(deferred)
                })
                .await
                .map_err(|error| RuntimeError::State(error.to_string()))?;
            if let Some(record) = deferred {
                self.wake_after_chat(record).await?;
            }
        }
        if shared_writer || (independent && !self.stopping) {
            self.refresh_goal_wake()
                .await
                .map_err(|error| RuntimeError::State(error.to_string()))?;
        }
        self.notify_agent_scheduler();
        Ok(())
    }

    pub async fn handle(&mut self, control: Control) -> Result<()> {
        // A client may already have seen the journal's terminal event.
        // If select chose its control over a ready completion, reap the
        // returned actor first. Never wait for a still-running actor.
        while let Some(completed) = self.tasks.try_join_next() {
            self.finished(TaskCompletion::Turn(completed)).await?;
        }
        if control
            .ephemeral
            .as_ref()
            .is_some_and(|chat| chat.promoted())
        {
            let _ = control.reply.send(Err(protocol(
                ErrorCode::Conflict,
                "This draft has already been saved.",
            )));
            return Ok(());
        }
        let Some(control) = self.mcp_control(control).await else {
            return Ok(());
        };
        let Some(control) = self.extension_control(control).await else {
            return Ok(());
        };
        let response = match control.action {
            ClientAction::GetMcpStatus => self
                .mcp
                .status()
                .map(ServerResult::McpStatuses)
                .map_err(|error| protocol(ErrorCode::InvalidRequest, error.to_string())),
            ClientAction::GetChatModels { session_id } => {
                self.chat_models(session_id, None, control.ephemeral, control.launch)
                    .await
            }
            ClientAction::ListChatModels => {
                let mut turn = self.turn_settings();
                turn.launch = control.launch;
                Ok(ServerResult::ChatModelCatalog(
                    self.config.chat_model_catalog(
                        turn.default_model.as_deref(),
                        &self.context_choices(&turn),
                    ),
                ))
            }
            ClientAction::CheckProvider {
                session_id,
                provider,
            } => match self
                .provider_check(session_id, provider, control.ephemeral)
                .await
            {
                Ok(check) => {
                    // The checks spawn CLIs and wait on the network, so they
                    // run beside the supervisor's loop, not in it.
                    let reply = control.reply;
                    tokio::spawn(async move {
                        let _ = reply.send(Ok(check.await));
                    });
                    return Ok(());
                }
                Err(error) => Err(error),
            },
            ClientAction::SetChatModels(update) => {
                self.chat_models(
                    update.session_id,
                    Some(update),
                    control.ephemeral,
                    control.launch,
                )
                .await
            }
            ClientAction::StartFirstTurn(request) if control.ephemeral.is_none() => {
                match Box::pin(self.start_first(request, control.launch, control.first)).await {
                    Ok(result) => Ok(result),
                    Err(RuntimeError::Remote(error)) => Err(error),
                    Err(error) => return Err(error),
                }
            }
            ClientAction::StartFirstGoal(request) if control.ephemeral.is_none() => {
                match Box::pin(self.start_first(request, control.launch, control.first)).await {
                    Ok(result) => Ok(result),
                    Err(RuntimeError::Remote(error)) => Err(error),
                    Err(error) => return Err(error),
                }
            }
            ClientAction::CancelFirstShell(request) if control.ephemeral.is_none() => {
                Box::pin(self.cancel_first_shell(request, control.launch)).await
            }
            ClientAction::StartFirstShell(request) if control.ephemeral.is_none() => {
                match Box::pin(self.start_first(request, control.launch, control.first)).await {
                    Ok(result) => Ok(result),
                    Err(RuntimeError::Remote(error)) => Err(error),
                    Err(error) => return Err(error),
                }
            }
            ClientAction::StartTurn(request) => {
                self.start(
                    *request,
                    TurnStart::Prompt(control.gent_submission, control.review_start),
                    control.ephemeral,
                    control.launch,
                )
                .await
            }
            ClientAction::StartHeldTurn { request, target } => {
                self.start(
                    *request,
                    TurnStart::Held(target),
                    control.ephemeral,
                    control.launch,
                )
                .await
            }
            ClientAction::ResumeTurn(request) => {
                self.start(
                    *request,
                    TurnStart::Resume,
                    control.ephemeral,
                    control.launch,
                )
                .await
            }
            ClientAction::CancelTurn(request) => self.cancel(*request, control.ephemeral).await,
            ClientAction::CancelScheduledRetry { session_id } => {
                self.cancel_retry(session_id, control.ephemeral).await
            }
            ClientAction::Execute(request) => self.archive(*request, control.ephemeral).await,
            ClientAction::GoalCommand(request) => self.control_goal(*request).await,
            ClientAction::AgentCommand(request) => self.control_agent(*request).await,
            ClientAction::DecideMemoryMigration {
                session_id,
                prompt,
                run,
            } if control.ephemeral.is_none() => {
                Box::pin(self.decide_memory(session_id, prompt, run)).await
            }
            ClientAction::BranchSummary(action) => {
                self.branch_summary(*action, control.ephemeral).await
            }
            ClientAction::UserShell(action) => {
                self.user_shell(*action, control.ephemeral, control.launch)
                    .await
            }
            ClientAction::Compact(action) => self.compaction(*action, control.ephemeral).await,
            ClientAction::KillJob { job_id } => self
                .jobs
                .kill_by_user(job_id)
                .await
                .map(|job| ServerResult::Jobs(vec![job]))
                .map_err(|error| protocol(ErrorCode::InvalidRequest, error.to_string())),
            ClientAction::SessionEnvironment(request) => self.change_binding(*request).await,
            ClientAction::ReloadSessionResources { session_id } => {
                self.reload_resources(session_id, control.ephemeral).await
            }
            // gent-host
            ClientAction::DeliverExternalMail(request) => self.deliver_external(*request).await,
            _ => Err(protocol(
                ErrorCode::InvalidRequest,
                "unsupported execution control",
            )),
        };
        // Client disconnect does not cancel the accepted run.
        let _ = control.reply.send(response);
        Ok(())
    }

    /// Delete (archive) a chat only while nothing in its family executes.
    /// Durable state is checked again inside the archive transaction.
    async fn archive(
        &mut self,
        request: CommandRequest,
        ephemeral: Option<Arc<EphemeralChat>>,
    ) -> std::result::Result<ServerResult, ProtocolError> {
        let Command::ArchiveSession { session_id, .. } = request.command else {
            return Err(protocol(
                ErrorCode::InvalidRequest,
                "execution control does not match its command",
            ));
        };
        let journal = ephemeral
            .as_ref()
            .map_or(&self.journal, |chat| &chat.journal)
            .clone();
        let lookup = request.clone();
        if let Some(outcome) = journal
            .call(move |store| store.replay_command(&lookup))
            .await
            .map_err(store_error)?
        {
            return Ok(ServerResult::Command(Box::new(outcome)));
        }
        let family: Vec<SessionId> = journal
            .call(move |store| store.session_family(session_id))
            .await
            .map_err(store_error)?
            .into_iter()
            .map(|session| session.id)
            .collect();
        if let Some(active) = self
            .active
            .values()
            .find(|active| family.contains(&active.session_id))
        {
            return Err(protocol(
                ErrorCode::Busy,
                if active.session_id == session_id {
                    "This chat is still working. Press Esc to stop it, then delete it."
                } else {
                    "A delegated agent in this chat is still working. Wait for it or stop it, then delete the chat."
                },
            ));
        }
        if family
            .iter()
            .any(|id| self.branch_summaries.owns_session(*id))
        {
            return Err(protocol(
                ErrorCode::Busy,
                "This chat is still summarizing. Wait for it or press Esc to stop it, then delete it.",
            ));
        }
        if family.iter().any(|id| self.user_shells.owns_session(*id)) {
            return Err(protocol(
                ErrorCode::Busy,
                "A shell command in this chat is still running. Wait for it or press Esc to stop it, then delete the chat.",
            ));
        }
        let blobs = ephemeral
            .as_ref()
            .map_or_else(|| self.blobs.clone(), |chat| chat.blobs.clone());
        let outcome = journal
            .call(move |store| goals::archive_session(store, &blobs, &request))
            .await
            .map_err(store_error)?;
        // Deleted chats keep no estimate, seal or cached provider state.
        self.external.forget(&family);
        if ephemeral.is_none() {
            let memory = self.coordination.memory.clone();
            let _ = tokio::task::spawn_blocking(move || memory.forget_working_files(&family)).await;
            // The deleted chats' background jobs stop with them.
            self.jobs
                .kill_orphans()
                .await
                .map_err(|error| protocol(ErrorCode::Internal, error.to_string()))?;
            self.refresh_goal_wake().await.map_err(store_error)?;
            self.notify_agent_scheduler();
        }
        Ok(ServerResult::Command(Box::new(outcome)))
    }

    fn check_turn_capacity(&self) -> std::result::Result<(), ProtocolError> {
        if self.at_active_work_limit() {
            return Err(protocol(
                ErrorCode::Busy,
                "active-run limit reached; retry the same command ID",
            ));
        }
        if let Some(hold) = self.probe_hold() {
            return Err(protocol(ErrorCode::Busy, hold));
        }
        Ok(())
    }

    async fn start(
        &mut self,
        request: CommandRequest,
        start: TurnStart,
        ephemeral: Option<Arc<EphemeralChat>>,
        launch: Arc<LaunchResources>,
    ) -> std::result::Result<ServerResult, ProtocolError> {
        let command_id = request.id;
        let (held, gent_submission, review) = match (start, &request.command) {
            (TurnStart::Prompt(ticket, review), Command::BeginTurn { .. }) => {
                if review
                    .as_ref()
                    .is_some_and(|start| ticket.is_some() || !start.accepts(&request))
                {
                    return Err(protocol(
                        ErrorCode::InvalidRequest,
                        "Secret review start changed.",
                    ));
                }
                (None, ticket.filter(|_| ephemeral.is_none()), review)
            }
            (TurnStart::Resume, Command::ResumeRun { .. }) => (None, None, None),
            (
                TurnStart::Held(target),
                Command::BeginTurn {
                    from_queue: None, ..
                },
            ) => (Some(target), None, None),
            _ => {
                return Err(protocol(
                    ErrorCode::InvalidRequest,
                    "execution control does not match its command",
                ));
            }
        };
        let journal = ephemeral
            .as_ref()
            .map_or(&self.journal, |chat| &chat.journal);
        let lookup = request.clone();
        if let Some(outcome) = journal
            .call(move |store| store.replay_command(&lookup))
            .await
            .map_err(store_error)?
        {
            if review.is_some() {
                return Err(ReviewStart::replayed());
            }
            return Ok(ServerResult::Command(Box::new(outcome)));
        }
        if let Command::BeginTurn { id, .. } = request.command
            && self.active.contains_key(&id)
        {
            return Err(protocol(
                ErrorCode::Conflict,
                "run ID already has an active owner",
            ));
        }
        // A stale RPC client may resubmit creation and StartTurn together, even
        // after a crash. A retired turn that dispatched a tool cannot start anew.
        if ephemeral.is_some()
            && let Command::BeginTurn { id, .. } = request.command
            && self
                .journal
                .call(move |store| store.has_ephemeral_effects(id))
                .await
                .map_err(store_error)?
        {
            return Err(protocol(
                ErrorCode::Conflict,
                "a retired ephemeral run already recorded external effects",
            ));
        }
        if let Command::ResumeRun { run_id, .. } = &request.command
            && self.active.contains_key(run_id)
        {
            return Err(protocol(ErrorCode::Busy, EXECUTOR_FINISHING));
        }
        if let Some(refusal) = supersede::refusal(&request.command, &self.active) {
            return Err(refusal);
        }
        let (session_id, blocked) = match request.command {
            Command::BeginTurn { session_id, .. } => (session_id, None),
            Command::ResumeRun {
                run_id,
                expected_epoch,
            } => {
                let run = journal.get_run(run_id).await.map_err(store_error)?;
                let blocked = ephemeral.is_none()
                    && run.state == RunState::Blocked
                    && run.epoch == expected_epoch;
                (run.session_id, blocked.then_some(run_id))
            }
            _ => unreachable!("validated execution command"),
        };
        if self.branch_summaries.owns_session(session_id) {
            return Err(protocol(
                ErrorCode::Conflict,
                "wait for this chat's summary before starting a turn",
            ));
        }
        // Validate the execution environment before durably accepting the prompt.
        let session = journal.get_session(session_id).await.map_err(store_error)?;
        let mut prepared = self.prepare_scoped_execution(session, ephemeral.clone(), launch)?;
        let ordinary_start = ephemeral.is_none()
            && prepared.root_session
            && prepared.turn.launch.uses_chat_defaults()
            && held.is_none()
            && review.is_none()
            && matches!(
                request.command,
                Command::BeginTurn {
                    supersede: None,
                    from_queue: None,
                    ..
                }
            );
        // Keep durable delivery when the daemon cannot admit another run.
        let interactive = ordinary_start && !self.at_active_work_limit();
        let Some(writers) = self.workspace_access(&prepared, interactive) else {
            // Receipt lookup precedes admission. Only a definitively refused
            // fresh start may become an ordinary queued user message.
            if ordinary_start {
                return Err(protocol(
                    ErrorCode::Conflict,
                    "A shared agent is writing in this directory. Your message has not been sent.",
                )
                .with_detail(ErrorDetail::WorkspaceBusy));
            }
            return Err(protocol(
                ErrorCode::Busy,
                "a shared child is still working in this directory",
            ));
        };
        prepared.writers = writers;
        // A child may own both the directory and the last execution
        // slot. Recognize that wait before asking the client to retry.
        self.check_turn_capacity()?;
        let private = ephemeral.is_some();
        let previous_owner = matches!(request.command, Command::BeginTurn { .. })
            && self.active.values().any(|run| run.session_id == session_id);
        let mut execution = journal
            .call(move |store| {
                if !ordinary_start
                    && let Command::BeginTurn { branch_id, .. } = request.command
                    && store.has_workspace_inputs(branch_id)?
                {
                    return Err(quip_store::StoreError::Conflict(
                        "Wait for queued messages to run with their saved chat settings before sending this prompt.".into(),
                    ));
                }
                // A fresh run ID is no substitute for retiring the old actor.
                // Check in the same journal job as admission so a completion
                // between control dispatch and this point cannot slip through.
                if previous_owner && store.active_run(session_id)?.is_none() {
                    return Err(quip_store::StoreError::Busy(EXECUTOR_FINISHING.into()));
                }
                // Recheck before committing. An older message may be
                // waiting for delivery since the last terminal refresh.
                if let Some(start) = &review
                    && (private || !start.ready(store))
                {
                    return Err(quip_store::StoreError::Conflict(
                        "The chat changed before secret review. Check the chat and send your message again.".into()
                    ));
                }
                // The ephemeral journal cannot settle a call on behalf of
                // its separate durable effect log. Check the old run in the
                // same journal job that would accept the replacement.
                if private
                    && let Command::BeginTurn { supersede: Some(lease), .. } = request.command
                    && store.run_has_unsettled_tools(lease.run_id)?
                {
                    return Err(quip_store::StoreError::Conflict(
                        "This ephemeral turn has an unsettled tool. Check what it did before continuing in a new chat.".into(),
                    ));
                }
                match store.get_agent(session_id) {
                    Ok(_) => {
                        return Err(quip_store::StoreError::Busy(
                            "deliver guidance to a coordinated child through its agent mailbox"
                                .into(),
                        ));
                    }
                    Err(quip_store::StoreError::NotFound { .. }) => {}
                    Err(error) => return Err(error),
                }
                if let Some(goal) = store.active_goal(session_id)? {
                    // A held goal leaves the chat free. Its own run can
                    // only resume through the goal controller.
                    let allowed = goal.checkpoint.attempt.is_none()
                        && matches!(goal.checkpoint.status, quip_types::GoalStatusKind::Paused | quip_types::GoalStatusKind::Blocked)
                        && match request.command {
                            Command::BeginTurn { .. } => true,
                            Command::ResumeRun { run_id, expected_epoch } =>
                                store.stopped_chat_turn(session_id)? == Some(RunLease { run_id, epoch: expected_epoch }),
                            _ => false,
                        };
                    if !allowed {
                        return Err(quip_store::StoreError::Conflict(
                            "This chat has an active goal. Use /goal for status or /goal resume to continue.".into(),
                        ));
                    }
                    if matches!(request.command, Command::BeginTurn { supersede: None, .. })
                        && store.active_run(session_id)?.is_some()
                    {
                        // A stale prompt can never acquire a new lease on
                        // retry. Give back its draft instead of reconnecting.
                        return Err(quip_store::StoreError::Conflict(
                            "The current turn changed. Check the chat and send your message again.".into(),
                        ));
                    }
                }
                let result = match held {
                    Some(target) => store.start_held_turn(&request, crate::now_ms(), target),
                    None => store.execute_with_disposition(&request, crate::now_ms()),
                }?;
                let mut review = review;
                if result.disposition == CommandDisposition::Applied
                    && let Some(start) = &mut review
                    && let CommandResult::Run(run) = &result.outcome.result
                    && let Err(error) = start.activate(store, run, std::time::Instant::now)
                {
                    return Ok(Err(error));
                }
                Ok(Ok((result, review)))
            })
            .await
            .map_err(|error| match error {
                quip_store::StoreError::Busy(reason) if reason == EXECUTOR_FINISHING =>
                    protocol(ErrorCode::Busy, reason),
                other => store_error(other),
            });
        // A fenced model call cannot be replayed to read its workspace
        // receipt. Explain the interruption on the refused resume instead.
        if let Err(error) = &mut execution
            && error.code == ErrorCode::Conflict
            && let Some(run) = blocked
            && let Some(note) = self
                .coordination
                .interrupted_workspace(run, &prepared.tool_context.cwd)
                .await
        {
            error.message.push('\n');
            error.message.push_str(&note);
        }
        let (execution, review) = execution??;
        if execution.disposition == CommandDisposition::Applied {
            let CommandResult::Run(run) = &execution.outcome.result else {
                return Err(protocol(
                    ErrorCode::Internal,
                    "begin_turn did not return a run",
                ));
            };
            if let Some(ticket) = gent_submission {
                self.coordination
                    .gent_reviews
                    .applied(ticket, command_id, run);
            }
            self.spawn_run(
                run,
                prepared,
                None,
                None,
                RunOrigin::Interactive(review),
                None,
            );
        } else if review.is_some() {
            return Err(ReviewStart::replayed());
        }
        // A resumed root may let agents paused only by its pause resume.
        self.notify_agent_scheduler();
        Ok(ServerResult::Command(Box::new(execution.outcome)))
    }

    /// The retry policy as each failed model request reads it.
    fn retry_sampler(&self) -> Arc<dyn Fn() -> RetryPolicy + Send + Sync> {
        match &self.live_settings {
            Some(live) => {
                let live = Arc::clone(live);
                Arc::new(move || live.retry_policy())
            }
            None => {
                let retry = self.config.retry;
                Arc::new(move || retry)
            }
        }
    }

    /// `steering_mode` and `follow_up_mode` as each input boundary reads
    /// them. Without live settings the executor uses `QueueModes::default()`.
    fn queue_sampler(&self) -> Option<Arc<dyn Fn() -> QueueModes + Send + Sync>> {
        let live = self.live_settings.clone()?;
        Some(Arc::new(move || live.current().queue))
    }

    /// `[security]` as each model request reads it.
    fn security_sampler(&self) -> Arc<dyn Fn() -> quip_types::SecurityPreferences + Send + Sync> {
        match &self.live_settings {
            Some(live) => {
                let live = Arc::clone(live);
                Arc::new(move || live.current().security)
            }
            None => {
                let security = self.config.security;
                Arc::new(move || security)
            }
        }
    }

    fn turn_settings(&self) -> TurnSettings {
        self.settings_from(self.live_settings.as_ref().map(|live| live.current()))
    }

    fn settings_from(&self, hot: Option<Arc<crate::settings::HotSettings>>) -> TurnSettings {
        match hot {
            Some(hot) => TurnSettings {
                launch: Arc::default(),
                generation: hot.generation,
                custom_system_prompt: hot.custom_system_prompt.clone(),
                skill_settings: hot.skills.skill_settings(),
                policy: self.config.policy.with_overrides(hot.context.into()),
                thinking: hot.thinking.clone(),
                default_model: hot.default_model.clone(),
            },
            None => TurnSettings {
                launch: Arc::default(),
                generation: 0,
                custom_system_prompt: self.config.custom_system_prompt.clone(),
                skill_settings: self.config.skill_settings.clone(),
                policy: self.config.policy,
                thinking: self.config.thinking.clone(),
                default_model: None,
            },
        }
    }

    /// Whether a run's next model request blocks images, read from the saved
    /// settings before each request. Without live settings the executor
    /// keeps the value the daemon started with, in its request options.
    fn image_policy(&self) -> Option<Arc<dyn Fn() -> bool + Send + Sync>> {
        let live = self.live_settings.clone()?;
        Some(Arc::new(move || live.current().images.block_images))
    }

    /// Whether a model request sent now blocks images: the saved setting, or
    /// without live settings the value the daemon started with.
    fn images_blocked(&self) -> bool {
        self.live_settings
            .as_ref()
            .map_or(self.config.request_options.block_images, |live| {
                live.current().images.block_images
            })
    }

    /// What chat inventories need to list the skills and settings this
    /// supervisor's turns read: the configured discovery, the live settings
    /// and the skills shipped with Quip.
    pub(crate) fn turn_resources(&self) -> TurnResources {
        TurnResources::new(
            &self.config,
            self.live_settings.clone(),
            self.builtin_skills.clone(),
            self.trust.clone(),
        )
    }

    fn prepare_execution(
        &self,
        session: Session,
    ) -> std::result::Result<PreparedExecution, ProtocolError> {
        self.prepare_scoped_execution(session, None, Arc::default())
    }

    fn prepare_scoped_execution(
        &self,
        session: Session,
        ephemeral: Option<Arc<EphemeralChat>>,
        launch: Arc<LaunchResources>,
    ) -> std::result::Result<PreparedExecution, ProtocolError> {
        self.prepare_bound_execution(session, ephemeral, launch, None)
    }

    fn prepare_bound_execution(
        &self,
        session: Session,
        ephemeral: Option<Arc<EphemeralChat>>,
        launch: Arc<LaunchResources>,
        draft: Option<&EphemeralChat>,
    ) -> std::result::Result<PreparedExecution, ProtocolError> {
        // A chat runs with its own snapshot or not at all: the daemon's
        // environment is never used in its place.
        let (environment, blobs) = match &ephemeral {
            Some(chat) => (chat.environment.clone(), chat.blobs.clone()),
            None => {
                let id = session.environment.ok_or_else(|| {
                    environment::unavailable(&session, EnvironmentProblem::NotBound)
                })?;
                (
                    self.environments.load(id).map_err(|error| {
                        environment::unavailable(&session, EnvironmentStore::problem(&error))
                    })?,
                    self.blobs.clone(),
                )
            }
        };
        if draft.is_some_and(|chat| chat.environment != environment) {
            return Err(protocol(
                ErrorCode::Conflict,
                "The launch environment changed. Review the draft before sending.",
            ));
        }
        let mut turn = self.turn_settings();
        if session.parent_id.is_none() {
            turn.launch = launch;
        }
        let skill_paths = if turn.skill_settings.enabled {
            crate::resources::skill_paths(
                self.config.skill_paths.as_ref(),
                &environment,
                Path::new(session.effective_cwd()),
                &self.resource_config_dir,
                &mut turn.skill_settings,
                &turn.launch,
            )
            .map_err(|error| protocol(ErrorCode::InvalidRequest, error.to_string()))?
            .map(|(paths, labels)| {
                let paths = self.builtin_skills.add(paths, &turn.skill_settings);
                quip_tools::skills::validate_launch_roots(
                    &paths,
                    &turn.skill_settings,
                    &self.config.skill_limits,
                    &turn.launch.skills,
                )
                .map_err(|error| protocol(ErrorCode::InvalidRequest, error.to_string()))?;
                // The chat folder's trust orders the roots when the turn starts.
                let grant = ephemeral.as_ref().map(|chat| chat.trust_grant.clone());
                Ok::<_, ProtocolError>(ChatSkillPaths::new(
                    paths,
                    SkillOrder::new(&self.trust, &self.journal, &session, grant),
                    labels,
                ))
            })
            .transpose()?
        } else {
            None
        };
        let shell = environment
            .iter()
            .find(|(key, _)| key == "SHELL")
            .map(|(_, value)| PathBuf::from(value))
            .unwrap_or_else(|| PathBuf::from("/bin/sh"));
        if !shell.is_absolute() || !shell.is_file() {
            return Err(environment::invalid_shell(&session, ephemeral.is_some()));
        }
        // An override chosen for a missing stored directory moves execution
        // only; the stored `cwd` stays the chat's identity.
        let cwd = PathBuf::from(session.effective_cwd());
        if !cwd.is_absolute() || !cwd.is_dir() {
            return Err(environment::missing_directory(&session));
        }
        let session_id = session.id.to_string();
        // Providers resolve from where the chat runs, as its tools do.
        let chat_environment = match (&ephemeral, session.environment) {
            (Some(chat), _) => Some(external::ChatEnvironment::ephemeral(chat, cwd.clone())),
            (None, Some(id)) => Some(external::ChatEnvironment::stored(
                id,
                cwd.clone(),
                environment.clone(),
            )),
            (None, None) => None,
        };
        let external = chat_environment.map(|environment| chat_models::ExternalChat {
            providers: Arc::clone(&self.external),
            environment,
            settings: self.providers_source(),
        });
        let secrets = self.coordination.reader_secrets(
            session.root_id,
            chat_models::secret_redactor(&environment, external.as_ref()),
        )?;
        let mut tool_context = ToolContext {
            cwd,
            shell,
            exec_helper: self.config.exec_helper.clone(),
            environment,
            limits: ToolLimits::default(),
            artifacts: StoredArtifacts(blobs).for_chat(Some(&secrets)),
            process_observer: Arc::new(UnboundProcess),
            jobs: None,
        };
        // The bash tool, `!` commands, MCP servers and extensions of this
        // chat all see its id, and a `quip` they run reaches this daemon.
        tool_context.set_session_id(&session_id);
        tool_context.set_quip_dirs(&self.quip_paths.state, &self.quip_paths.config);
        tool_context
            .validate()
            .map_err(|error| protocol(ErrorCode::InvalidRequest, error.to_string()))?;
        Ok(PreparedExecution {
            writers: Vec::new(),
            session_id: session.id,
            ephemeral,
            tool_context,
            skill_paths,
            turn,
            root_session: session.parent_id.is_none(),
            child: None,
            external,
            secrets,
        })
    }

    fn spawn_run(
        &mut self,
        run: &Run,
        prepared: PreparedExecution,
        goal: Option<goals::GoalTurn>,
        wake_prompt: Option<String>,
        origin: RunOrigin,
        answer: Option<AnswerMode>,
    ) {
        let PreparedExecution {
            writers,
            session_id: _,
            ephemeral,
            mut tool_context,
            skill_paths,
            turn,
            root_session,
            child,
            external,
            secrets,
        } = prepared;
        if root_session && ephemeral.is_none() {
            self.mcp.discover_chat(run.session_id);
        }
        let directory = tool_context.cwd.clone();
        // An answer run reads and sends mail only, so it writes nothing to a
        // shared checkout.
        let answering = answer.is_some();
        let shared_writer = child
            .as_ref()
            .filter(|_| !answering)
            .and_then(SharedWriter::for_child);
        // A long `bash` call of a persistent chat's work turn may detach into
        // a background job. An answer run's single turn does not run one.
        if ephemeral.is_none() && answer.is_none() {
            tool_context.jobs = self.jobs.host(
                run,
                secrets.clone(),
                jobs::JobPlace {
                    directory: directory.clone(),
                    shared_writer: shared_writer.clone(),
                },
            );
        }
        let goal_id = goal.as_ref().map(|turn| turn.id);
        let retry_output = goal.as_ref().is_some_and(|turn| turn.retry_output);
        let automated_goal = goal.as_ref().is_some_and(|turn| !turn.awaiting_reply);
        // What a goal attempt's checks last read decides whether the
        // settings held it back when it settles.
        let last_ceiling = goal_id.map(|_| Arc::new(goals::LastCeiling::default()));
        let prompt = match (goal.map(|turn| turn.prompt), wake_prompt) {
            (Some(goal), Some(wake)) => Some(format!("{goal}\n\n{wake}")),
            (goal, wake) => goal.or(wake),
        };
        let lease = run.lease();
        // Roots receive these adapters, even with nothing enabled, so a
        // server or extension enabled later reaches the turn's next request.
        // A child gets only the MCP servers with one connection per chat.
        // Discovery and dispatch both require full access.
        let tool_session = ephemeral
            .as_ref()
            .map_or(run.session_id, |chat| chat.lifetime);
        let (mcp, extensions) = if root_session {
            (
                Some(self.mcp.for_turn(
                    tool_session,
                    lease,
                    &tool_context.environment,
                    ephemeral.is_some(),
                    TrustContext {
                        extensions: turn.launch.extensions.clone(),
                        session_id: run.session_id,
                        cwd: tool_context.cwd.clone(),
                        environment: tool_context.environment.clone(),
                        ephemeral: ephemeral.as_ref().map(|chat| chat.trust_grant.clone()),
                    },
                )),
                Some(self.extensions.for_turn(
                    turn.launch.extensions.clone(),
                    run.session_id,
                    lease,
                    &tool_context.cwd,
                    &tool_context.environment,
                    ephemeral.as_deref(),
                )),
            )
        } else {
            (
                self.child_mcp(
                    run.session_id,
                    lease,
                    &tool_context.environment,
                    ephemeral.is_some(),
                ),
                None,
            )
        };
        let provider = self.config.provider.clone();
        let permissions = child
            .as_ref()
            .map_or(AgentPermissions::FULL, |child| child.permissions);
        let research_workspace = child
            .as_ref()
            .is_some_and(|child| child.workspace == AgentWorkspace::Research);
        let coordination = self.coordination.clone();
        let (journal, blobs, previews, provider) = match &ephemeral {
            Some(chat) => {
                chat.set_active(true);
                (
                    &chat.journal,
                    &chat.blobs,
                    &chat.previews,
                    provider.without_cache_store(),
                )
            }
            None => (&self.journal, &self.blobs, &self.previews, provider),
        };
        let provider = provider.into();
        let resource_roots =
            crate::resources::ResourceRoots::new(&tool_context.environment, &tool_context.cwd);
        let resource_cwd = tool_context.cwd.clone();
        let resource_config = self.resource_config_dir.clone();
        let mut inference = self
            .chat_inference_for(journal, &turn)
            .with_external(external);
        let cancellation = EphemeralChat::cancellation(ephemeral.as_ref());
        let token = cancellation.clone();
        let generation_stop = cancellation.child_token();
        let stop = generation_stop.clone();
        // The executor task, rather than any clone of its tools, owns the
        // registration. Closing that task invalidates pending reviews.
        let first_prompt = matches!(origin, RunOrigin::FirstPrompt);
        let coordinated_turn = matches!(origin, RunOrigin::Assignment | RunOrigin::Unattended);
        let registration = if ephemeral.is_none()
            && !answering
            && goal_id.is_none()
            && prompt.is_none()
            && permissions == AgentPermissions::FULL
            && !research_workspace
        {
            match origin {
                RunOrigin::Interactive(Some(start)) if root_session && child.is_none() => Some(
                    self.coordination
                        .register_work(run, None, Some(*start), &generation_stop),
                ),
                RunOrigin::Assignment if child.is_some() => Some(self.coordination.register_work(
                    run,
                    child.as_ref(),
                    None,
                    &generation_stop,
                )),
                _ => None,
            }
        } else {
            None
        };
        // Agent selection must see the same providers and settings as /model.
        let coordinated = ephemeral.is_none().then(|| {
            let mut tools = self.agent_tools_for(
                run.session_id,
                &tool_context,
                inference.clone(),
                root_session && !answering && goal_id.is_none(),
                registration.as_ref(),
            );
            tools.first_prompt = first_prompt;
            tools
        });
        let turn_models = inference.bind_turn_models();
        let (context_updates, context_changes) = tokio::sync::watch::channel(());
        let mut executor = Executor {
            journal: journal.shared(),
            provider,
            tools: self.tools.clone(),
            blobs: blobs.clone(),
            admission: self.admission.clone(),
            inference_gate: None,
            inference_router: Some(Arc::new(inference)),
            private: ephemeral.is_some(),
            tool_context,
            policy: turn.policy,
            request_options: self.config.request_options.clone(),
            base_system_prompt: self.config.base_system_prompt.clone(),
            custom_system_prompt: turn.custom_system_prompt,
            system_override: None,
            // `[security]` adds the sentence for a delegated agent, with its
            // `untrusted_data` section, before each request.
            delegated: child.is_some(),
            project_instructions: Default::default(),
            observer: Some(previews.begin_for(run.session_id, lease, Some(self.notice_receipt()))),
            skill_catalog: None,
            permissions: Some(permissions),
            research_workspace,
            permission_ceiling: Some({
                let last = last_ceiling.clone();
                Arc::new(move || {
                    let ceiling = coordination.ceiling();
                    if let Some(last) = &last {
                        last.record(&ceiling);
                    }
                    ceiling
                })
            }),
            tool_settings: Some({
                let coordination = self.coordination.clone();
                Arc::new(move || coordination.tools())
            }),
            quip_paths: Some(self.protected_paths.clone()),
            coordinated: None,
            browser: self
                .browsers
                .as_mut()
                .map(|browsers| browsers.session(tool_session)),
            mcp,
            extensions,
            image_policy: self.image_policy(),
            reasoning_policy: self.live_settings.clone().map(|live| {
                Arc::new(move || live.current().reasoning) as Arc<dyn Fn() -> _ + Send + Sync>
            }),
            retry_policy: Some(self.retry_sampler()),
            retry_clock: None,
            queue_modes: self.queue_sampler(),
            system_tokens: self.config.system_tokens.clone(),
            section_texts: Default::default(),
            secrets: Some(secrets.clone()),
            security: Some(self.security_sampler()),
            marker_key: self.marker_key.clone(),
        };
        let launch = turn.launch;
        let settings = turn.skill_settings;
        let limits = self.config.skill_limits.clone();
        let preparation_admission = self.preparation_admission.clone();
        let stop_after_tool = goal_id.map(|_| Cancellation::new());
        let boundary = stop_after_tool.clone();
        let steering = if answering {
            None
        } else {
            previews.steering(lease)
        };
        let task = self.tasks.spawn(async move {
            let mut watch = None;
            let mut session_file = None;
            let _registration = registration;
            let result = async {
                if let Some(mut tools) = coordinated {
                    tools.writers = writers;
                    if !answering && permissions.files != AgentFileAccess::None {
                        tools.writable = permissions.files == AgentFileAccess::ReadWrite;
                        tools.start_memory(lease, child.as_ref(), secrets).await?;
                        watch = tools.watch_memory();
                        session_file = tools.session_file();
                    }
                    executor.coordinated = Some(Arc::new(tools));
                }
                // A user-approved reviewer works from its exact assignment.
                // Never mix project commands, skills or external tools into it.
                if executor
                    .coordinated
                    .as_ref()
                    .is_some_and(|tools| tools.memory_migration())
                {
                    executor.mcp = None;
                    executor.browser = None;
                    executor.custom_system_prompt = "".into();
                } else {
                    let selected = launch.clone();
                    let discovery = crate::preparation::readonly(
                        preparation_admission,
                        &token,
                        move |cancelled| {
                            let resources = resource_roots.prompt_resources(
                                &resource_cwd,
                                &resource_config,
                                &selected,
                            )?;
                            let catalog = skill_paths
                                .map(|paths| {
                                    paths.discover(&settings, &limits, cancelled, &selected.skills)
                                })
                                .transpose()
                                .map_err(|error| error.to_string())?;
                            Ok((resources, catalog))
                        },
                    )
                    .await;
                    match discovery {
                        Ok(Some((resources, catalog))) => {
                            executor.system_override = launch
                                .system_prompt
                                .as_deref()
                                .or_else(|| resources.system_prompt())
                                .map(str::to_owned);
                            // Keep the custom prompt, the global addendum and the project
                            // instructions in a single replaceable system section. This
                            // preserves precedence even if the global prompt was initially empty
                            // or the active branch was restored from a compaction checkpoint.
                            // The executor adds the instructions in the form `[security]`
                            // picks before each request.
                            for append in [
                                resources.append_prompt().unwrap_or_default(),
                                &launch.append_system_prompt,
                            ] {
                                if !append.is_empty() {
                                    executor.custom_system_prompt =
                                        match &*executor.custom_system_prompt {
                                            "" => append.into(),
                                            prompt => format!("{prompt}\n\n{append}").into(),
                                        };
                                }
                            }
                            executor.project_instructions = quip_agent::untrusted::SecuredText::new(
                                resources.instruction_prompt(),
                                resources.escaped_instruction_prompt(),
                            );
                            executor.skill_catalog = catalog.map(Arc::new);
                        }
                        Ok(None) => {}
                        Err(reason) => {
                            executor.settle_memory().await;
                            executor
                                .journal
                                .execute_with_disposition(CommandRequest::new(
                                    Command::SetRunState {
                                        lease,
                                        state: RunState::Blocked,
                                        reason: Some(reason),
                                    },
                                ))
                                .await
                                .map_err(|error| error.to_string())?;
                            return Ok(());
                        }
                    }
                }
                executor
                    .execute_with(
                        lease,
                        token,
                        RunOptions {
                            goal_prompt: prompt.as_deref(),
                            goal_attempt: goal_id.is_some(),
                            automated_goal,
                            retry_output,
                            generation_stop: Some(stop),
                            context_changes: Some(context_changes),
                            stop_after_tool: boundary,
                            steering,
                            answer,
                        },
                    )
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            }
            .await;
            if let Some(watch) = watch {
                watch.abort();
                // Normal boundaries already sealed the file before publishing
                // their outcome. On failure, seal before the supervisor fences
                // the lease. Never hold up other chats on filesystem work.
                if result.is_err() {
                    executor.settle_memory().await;
                }
                if let Some(tools) = executor.coordinated.take() {
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Some(file) = session_file {
                            file.park();
                        }
                        drop(tools);
                    })
                    .await;
                }
            }
            (lease, result)
        });
        self.active.insert(
            run.id,
            ActiveRun {
                turn_models,
                context_updates,
                ephemeral,
                lease,
                session_id: run.session_id,
                directory,
                shared_writer,
                answering,
                coordinated_turn,
                cancellation,
                generation_stop,
                stop_after_tool,
                task: task.id(),
                goal: goal_id,
                last_ceiling,
            },
        );
    }

    async fn cancel_retry(
        &mut self,
        session_id: SessionId,
        ephemeral: Option<Arc<EphemeralChat>>,
    ) -> std::result::Result<ServerResult, ProtocolError> {
        let journal = ephemeral
            .as_ref()
            .map_or(&self.journal, |chat| &chat.journal);
        let pausing = journal
            .call(move |store| store.pause_scheduled_retry(session_id, crate::now_ms()))
            .await
            .map_err(store_error)?;
        if let Some(run) = &pausing {
            self.signal_pause(run.lease());
        }
        Ok(ServerResult::ActiveRun(pausing))
    }

    async fn cancel(
        &mut self,
        request: CommandRequest,
        ephemeral: Option<Arc<EphemeralChat>>,
    ) -> std::result::Result<ServerResult, ProtocolError> {
        let Command::RequestRunPause { lease } = request.command else {
            return Err(protocol(
                ErrorCode::InvalidRequest,
                "cancel_turn requires a request_run_pause command",
            ));
        };
        let journal = ephemeral
            .as_ref()
            .map_or(&self.journal, |chat| &chat.journal);
        let execution = journal
            .execute_with_disposition(request)
            .await
            .map_err(store_error)?;
        self.signal_pause(lease);
        Ok(ServerResult::Command(Box::new(execution.outcome)))
    }

    fn signal_pause(&self, lease: RunLease) {
        if let Some(active) = self
            .active
            .get(&lease.run_id)
            .filter(|active| active.lease == lease)
        {
            active.cancellation.cancel();
        }
        self.notify_agent_scheduler();
    }

    pub async fn shutdown(&mut self, controls: &mut mpsc::Receiver<Control>) -> Result<()> {
        self.stopping = true;
        controls.close();
        while let Some(control) = controls.recv().await {
            let _ = control
                .reply
                .send(Err(protocol(ErrorCode::Busy, "daemon is shutting down")));
        }
        self.cancel_all();
        let mut failure = None;
        while let Some(result) = self.next_completion().await {
            if let Err(error) = self.finished(result).await {
                failure.get_or_insert(error);
            }
        }
        // Background jobs keep running; the next daemon re-attaches them.
        self.jobs.shutdown().await;
        if let Some(browsers) = &mut self.browsers
            && let Err(error) = browsers.shutdown().await
        {
            failure.get_or_insert(error);
        }
        if let Err(error) = self.mcp.shutdown().await {
            failure.get_or_insert(error);
        }
        if let Err(error) = self.extensions.shutdown().await {
            failure.get_or_insert(error);
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        for active in self.active.values() {
            active.cancellation.cancel();
        }
        self.jobs.release_all();
        // JoinSet aborts remaining async actors. Their durable started effects
        // remain recoverable as unknown; ordinary shutdown awaits cleanup above.
    }
}

struct UnboundProcess;
impl ProcessObserver for UnboundProcess {
    fn spawned(&self, _: ProcessIdentity) -> ObserverFuture<'_> {
        Box::pin(async {
            Err(ToolError::Uncertain(
                "executor did not bind its tool journal observer".into(),
            ))
        })
    }
}

pub(crate) fn protocol(code: ErrorCode, message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(code, message)
}

pub(crate) fn store_error(error: quip_store::StoreError) -> ProtocolError {
    if error.is_storage_full() {
        return ProtocolError::storage_full(quip_types::StorageArea::Journal);
    }
    let response = protocol(error.code(), error.to_string());
    match error {
        quip_store::StoreError::GoalOnHold {
            target,
            status,
            context_revision,
            stopped_goal,
        } => response.with_detail(ErrorDetail::GoalOnHold {
            target,
            status,
            context_revision,
            stopped_goal,
        }),
        _ => response,
    }
}

#[cfg(test)]
#[path = "execution_tests.rs"]
mod tests;
