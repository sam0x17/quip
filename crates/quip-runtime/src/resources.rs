//! Session-scoped textual resources. Filesystem discovery runs outside the
//! journal worker and does not inherit the daemon's process environment.
mod budget;

use crate::{
    EnvironmentStore, ExecutionConfig, RuntimePaths, Settings, SettingsError, SettingsStore,
    ephemeral::EphemeralChat,
    execution::{protocol, store_error},
    extensions::{self, ExtensionSource},
    journal::JournalHandle,
    preparation,
    settings::LiveSettings,
    trust::{GrantCell, ProjectTrust, launch_extension_label, launch_extension_path},
};
use budget::Omitted;
use quip_tools::{
    ResourceLabels,
    native::Cancellation,
    resources::ProjectResources,
    skills::{
        self, DiscoveryLimits, Invocation, SkillCatalog, SkillDiagnostic, SkillError, SkillPaths,
        SkillSettings, SkillSource,
    },
};
use quip_types::*;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, atomic::AtomicBool},
};
use tokio::sync::Semaphore;

/// The skills shipped with Quip. The daemon writes them under its state
/// directory at most once: at start when the settings offer them, or else
/// for the first turn or inventory whose settings do. Turns and inventories
/// share one, so both find the same root.
#[derive(Clone)]
pub(crate) struct BuiltinSkills {
    state: PathBuf,
    /// `None` once they could not be written.
    root: Arc<OnceLock<Option<PathBuf>>>,
}

impl BuiltinSkills {
    pub(crate) fn new(state: &Path) -> Self {
        Self {
            state: state.to_owned(),
            root: Arc::default(),
        }
    }

    /// Their root when `settings` offer them, written first if need be.
    pub(crate) fn root(&self, settings: &SkillSettings) -> Option<&PathBuf> {
        if !(settings.enabled && settings.builtin) {
            return None;
        }
        self.root
            .get_or_init(|| match skills::materialize_builtin(&self.state) {
                Ok(materialized) => Some(materialized.root),
                Err(error) => {
                    // Chats still run, without the built-in skills.
                    eprintln!("quip: the built-in skills could not be written: {error}");
                    None
                }
            })
            .as_ref()
    }

    /// `paths` with their root when `settings` offer them and `paths`, as
    /// explicit paths may, name none.
    pub(crate) fn add(&self, paths: SkillPaths, settings: &SkillSettings) -> SkillPaths {
        match (&paths.builtin, self.root(settings)) {
            (None, Some(root)) => paths.with_builtin(root),
            _ => paths,
        }
    }
}

/// What a daemon with inference gives its chats' turns, so a chat's
/// inventory lists what its next turn is offered.
pub(crate) struct TurnResources {
    skills: TurnSkills,
    /// The saved settings turns read when they start. Without them turns
    /// keep the skill settings the daemon started with.
    live: Option<Arc<LiveSettings>>,
    /// Whether the agent permissions in settings decide if extensions run,
    /// as they do for every daemon started from settings.
    agents_from_settings: bool,
    /// The project trust the turns evaluate.
    trust: Arc<ProjectTrust>,
}

impl TurnResources {
    pub fn new(
        config: &ExecutionConfig,
        live: Option<Arc<LiveSettings>>,
        builtin: BuiltinSkills,
        trust: Arc<ProjectTrust>,
    ) -> Self {
        Self {
            skills: TurnSkills::new(config, builtin),
            live,
            agents_from_settings: config.agents_from_settings,
            trust,
        }
    }

    /// The discovery a turn starting now runs, with the skill settings it
    /// reads. Reading the live settings can wait on the file system, so
    /// this runs on a resource worker.
    fn skills(&self) -> TurnSkills {
        let mut skills = self.skills.clone();
        if let Some(live) = &self.live {
            skills.settings = live.current().skills.skill_settings();
        }
        skills
    }

    /// Which saved revisions the daemon applies, which settings wait for a
    /// restart and why the file cannot be read, as a lifecycle inspection
    /// reports them. `None` without live settings.
    fn settings_status(&self) -> Option<LiveSettingsStatus> {
        self.live.as_ref().map(|live| live.status())
    }
}

/// The skill discovery a chat's turns run, so the inventory lists the
/// skills the chat's next turn offers the model.
#[derive(Clone)]
struct TurnSkills {
    settings: SkillSettings,
    /// Explicit paths, which override the chat's captured `HOME`,
    /// `CODEX_HOME` and `CLAUDE_CONFIG_DIR`.
    paths: Option<SkillPaths>,
    limits: DiscoveryLimits,
    /// The skills shipped with Quip, which only a daemon with inference
    /// writes.
    builtin: Option<BuiltinSkills>,
}

impl TurnSkills {
    fn new(config: &ExecutionConfig, builtin: BuiltinSkills) -> Self {
        Self {
            settings: config.skill_settings.clone(),
            paths: config.skill_paths.clone(),
            limits: config.skill_limits.clone(),
            builtin: Some(builtin),
        }
    }

    /// A daemon without inference runs no turns. Its inventory follows the
    /// settings file's `[skills]` with the limits turns use by default.
    fn from_settings(settings: Option<&Settings>) -> Self {
        let settings = settings.map_or_else(SkillSettings::default, |settings| {
            settings.skills.skill_settings()
        });
        Self {
            settings,
            paths: None,
            limits: DiscoveryLimits {
                max_index_bytes: 64 * 1024,
                ..DiscoveryLimits::default()
            },
            builtin: None,
        }
    }

    /// The discovery a chat's next turn runs: the daemon's own with
    /// inference, even while the settings file is invalid, and otherwise
    /// the settings file's. `None` when neither can be had.
    fn for_chat(
        turns: Option<&TurnResources>,
        settings: &Result<Option<Settings>, String>,
    ) -> Option<Self> {
        match (turns, settings) {
            (Some(turns), _) => Some(turns.skills()),
            (None, Ok(settings)) => Some(Self::from_settings(settings.as_ref())),
            (None, Err(_)) => None,
        }
    }

    /// The skills a turn of the chat in `cwd` with `environment` would find.
    /// Without a captured `HOME`, only explicit paths can participate.
    fn catalog(
        &self,
        chat: &ChatPaths,
        cancelled: &AtomicBool,
    ) -> Result<Option<SkillCatalog>, SkillError> {
        if !self.settings.enabled {
            return Ok(None);
        }
        let mut settings = self.settings.clone();
        let Some((mut paths, labels)) = skill_paths(
            self.paths.as_ref(),
            chat.environment,
            chat.cwd,
            chat.config,
            &mut settings,
            chat.launch,
        )?
        else {
            return Ok(None);
        };
        if let Some(builtin) = &self.builtin {
            paths = builtin.add(paths, &settings);
        }
        #[cfg(test)]
        slow_discovery(chat.environment, cancelled);
        ChatSkillPaths::new(paths, chat.order.clone(), labels)
            .discover(&settings, &self.limits, cancelled, &chat.launch.skills)
            .map(Some)
    }
}

/// Where a chat's skill discovery runs from.
struct ChatPaths<'a> {
    launch: &'a LaunchResources,
    environment: &'a [(OsString, OsString)],
    cwd: &'a Path,
    /// Quip's config directory.
    config: &'a Path,
    order: &'a SkillOrder,
}

/// What decides the order of a chat's skill roots: the project trust of the
/// chat's folder, or for a child agent's chat its root chat's, as it is when
/// discovery runs. A folder that a trust decision trusts has its project
/// skills searched first, so they replace the user's skills of the same
/// name; any other folder's come after the user's own.
#[derive(Clone)]
pub(crate) struct SkillOrder {
    trust: Arc<ProjectTrust>,
    /// The journal that holds the chat and a child's root chat.
    journal: JournalHandle,
    session: Session,
    /// An ephemeral chat's grant.
    grant: Option<GrantCell>,
}

impl SkillOrder {
    /// The order for `session`, held in `journal`, with an ephemeral
    /// chat's `grant`.
    pub(crate) fn new(
        trust: &Arc<ProjectTrust>,
        journal: &JournalHandle,
        session: &Session,
        grant: Option<GrantCell>,
    ) -> Self {
        Self {
            trust: trust.clone(),
            journal: journal.clone(),
            session: session.clone(),
            grant,
        }
    }

    /// `paths` with the project roots first when a trust decision trusts
    /// the chat's folder now. It blocks.
    fn apply(&self, paths: SkillPaths) -> SkillPaths {
        let trusted = self
            .trust
            .folder_decision(&self.journal, &self.session, self.grant.as_ref())
            .is_some_and(|decision| decision.trusted);
        paths.with_project_first(trusted)
    }
}

/// A chat's skill paths, whose roots are ordered when discovery runs.
pub(crate) struct ChatSkillPaths {
    paths: SkillPaths,
    order: SkillOrder,
    labels: ResourceLabels,
}

impl ChatSkillPaths {
    pub(crate) fn new(paths: SkillPaths, order: SkillOrder, labels: ResourceLabels) -> Self {
        Self {
            paths,
            order,
            labels,
        }
    }

    /// Discovers the chat's skills with `settings`, reading the folder's
    /// trust first when its project roots are searched. It blocks.
    pub(crate) fn discover(
        self,
        settings: &SkillSettings,
        limits: &DiscoveryLimits,
        cancelled: &AtomicBool,
        explicit: &[PathBuf],
    ) -> Result<SkillCatalog, SkillError> {
        let paths = if settings.project {
            self.order.apply(self.paths)
        } else {
            self.paths
        };
        skills::discover_selected(&paths, settings, limits, cancelled, self.labels, explicit)
    }
}

/// The skill paths of a chat's turns, which its inventory and `/skill:`
/// commands share: `configured`, which overrides the chat's captured
/// `HOME`, `CODEX_HOME` and `CLAUDE_CONFIG_DIR`, or those variables, with
/// the chat's working directory, Quip's `config` directory and the legacy
/// agent directory that the chat's captured variable for it or `HOME` gives.
/// With no implicit roots, only explicit launch paths participate.
pub(crate) fn skill_paths(
    configured: Option<&SkillPaths>,
    environment: &[(OsString, OsString)],
    cwd: &Path,
    config: &Path,
    settings: &mut SkillSettings,
    launch: &LaunchResources,
) -> Result<Option<(SkillPaths, ResourceLabels)>, SkillError> {
    if !settings.enabled || (launch.no_skills && launch.skills.is_empty()) {
        return Ok(None);
    }
    // Suppressed roots cannot fail discovery. Captured labels still apply
    // to explicit files even when HOME or a discovery override is unusable.
    let configured = match (launch.no_skills, configured) {
        (true, _) => None,
        (false, Some(paths)) => Some(paths.clone()),
        (false, None) => SkillPaths::from_environment_snapshot(environment)?,
    };
    let paths = if let Some(paths) = configured {
        paths
    } else {
        if launch.skills.is_empty() {
            return Ok(None);
        }
        settings.user = false;
        settings.project = false;
        settings.codex = false;
        settings.claude = false;
        settings.claude_plugins = false;
        settings.builtin = false;
        settings.additional_dirs.clear();
        SkillPaths::from_home(cwd)
    };
    let roots = ResourceRoots::new(environment, cwd);
    Ok(Some((
        paths.with_session(cwd, config, roots.labels.agent().map(Path::to_owned)),
        roots.labels,
    )))
}

#[derive(Clone)]
pub(crate) struct SessionResources {
    paths: RuntimePaths,
    /// `None` without inference.
    turns: Option<Arc<TurnResources>>,
    /// Kept so `prompt_paths` reads reuse the last parse. A store that could
    /// not be opened at startup is opened again on each query.
    settings: Option<SettingsStore>,
    admission: Arc<Semaphore>,
    /// The turns' project trust, or without inference the daemon's own, so
    /// that a choice applies to the next turn at once.
    trust: Arc<ProjectTrust>,
}

impl SessionResources {
    pub fn new(paths: &RuntimePaths, turns: Option<TurnResources>) -> Self {
        let trust = turns.as_ref().map_or_else(
            || Arc::new(ProjectTrust::new(paths)),
            |turns| turns.trust.clone(),
        );
        Self {
            paths: paths.clone(),
            turns: turns.map(Arc::new),
            settings: SettingsStore::open(&paths.config).ok(),
            admission: Arc::new(Semaphore::new(4)),
            trust,
        }
    }

    /// The server clones SessionResources for each connection. A launch
    /// cannot change another client's inventory or the shared daemon settings.
    pub fn set_launch(
        &mut self,
        launch: Box<quip_types::LaunchResources>,
    ) -> Result<ServerResult, ProtocolError> {
        launch
            .validate()
            .map_err(|reason| protocol(ErrorCode::InvalidRequest, reason))?;
        self.paths.launch = Arc::from(launch);
        Ok(ServerResult::LaunchResourcesSet)
    }

    pub fn paths(&self) -> &RuntimePaths {
        &self.paths
    }

    /// The daemon's project trust, which its connections serve.
    pub(crate) fn trust(&self) -> &Arc<ProjectTrust> {
        &self.trust
    }

    /// At a first send, the draft still owns the folder and launch
    /// environment. The supervisor verifies both against the destination.
    pub(crate) async fn check_first_launch(
        &self,
        chat: &Arc<EphemeralChat>,
    ) -> Result<(), ProtocolError> {
        self.run(&chat.journal, Some(chat), chat.id, Request::CheckLaunch)
            .await?;
        Ok(())
    }

    /// Resolve the effective root budget on the connection's resource
    /// worker before the supervisor accepts a prompt. Keep command replay
    /// independent of any later changes to the settings or filesystem.
    pub async fn check_launch(
        &self,
        journal: &JournalHandle,
        chat: Option<&Arc<EphemeralChat>>,
        command: &CommandRequest,
    ) -> Result<(), ProtocolError> {
        let selection = &self.paths.launch;
        if self.turns.is_none() || (selection.skills.is_empty() && selection.templates.is_empty()) {
            return Ok(());
        }
        let request = command.clone();
        let id = journal
            .call(move |store| {
                if store.replay_command(&request)?.is_some() {
                    return Ok(None);
                }
                Ok(match request.command {
                    Command::BeginTurn { session_id, .. } => Some(session_id),
                    Command::ResumeRun { run_id, .. } => Some(store.get_run(run_id)?.session_id),
                    _ => None,
                })
            })
            .await
            .map_err(store_error)?;
        if let Some(id) = id {
            self.run(journal, chat, id, Request::CheckLaunch).await?;
        }
        Ok(())
    }

    /// The chat's inventory without `input`, or the expansion of `input` as
    /// a `/skill:` command or a prompt template.
    pub async fn query(
        &self,
        journal: &JournalHandle,
        chat: Option<&Arc<EphemeralChat>>,
        id: SessionId,
        input: Option<String>,
    ) -> Result<ServerResult, ProtocolError> {
        let request = input.map_or(Request::Inventory, |input| Request::Expand {
            input,
            templates_only: false,
        });
        self.run(journal, chat, id, request).await
    }

    /// The expansion of `input` as a prompt template only, which a client
    /// asks for after reporting that the skill a `/skill:` command names could
    /// not be loaded.
    pub async fn expand_template(
        &self,
        journal: &JournalHandle,
        chat: Option<&Arc<EphemeralChat>>,
        id: SessionId,
        input: String,
    ) -> Result<ServerResult, ProtocolError> {
        let request = Request::Expand {
            input,
            templates_only: true,
        };
        self.run(journal, chat, id, request).await
    }

    /// The chat's inventory after a reload, with what the reload did with
    /// the chat's MCP connections.
    pub async fn reload(
        &self,
        journal: &JournalHandle,
        chat: Option<&Arc<EphemeralChat>>,
        id: SessionId,
        mcp: McpReload,
    ) -> Result<ServerResult, ProtocolError> {
        self.run(journal, chat, id, Request::Reload(mcp)).await
    }

    async fn run(
        &self,
        journal: &JournalHandle,
        chat: Option<&Arc<EphemeralChat>>,
        id: SessionId,
        request: Request,
    ) -> Result<ServerResult, ProtocolError> {
        let session = journal
            .call(move |store| store.get_session(id))
            .await
            .map_err(store_error)?;
        let mut paths = self.paths.clone();
        if session.parent_id.is_some() {
            paths.launch = Arc::default();
        }
        let turns = self.turns.clone();
        let store = self.settings.clone();
        let root = session.parent_id.is_none();
        let environment = chat.map(|chat| chat.environment.clone());
        let grant = chat.map(|chat| chat.trust_grant.clone());
        let order = SkillOrder::new(&self.trust, journal, &session, grant.clone());
        // The listing names the project extensions the chat's next turn
        // starts, which a new chat's baseline can admit.
        if root && turns.is_some() && matches!(request, Request::Inventory | Request::Reload(_)) {
            self.trust.settle_baseline(id, &Cancellation::new()).await;
        }
        preparation::readonly(
            self.admission.clone(),
            &Cancellation::new(),
            move |cancelled| {
                let environment = match (environment, session.environment) {
                    (Some(environment), _) => environment,
                    (None, Some(id)) => EnvironmentStore::open(&paths.state)
                        .and_then(|store| store.load(id))
                        .map_err(|e| e.to_string())?,
                    (None, None) => Vec::new(),
                };
                let cwd = Path::new(session.effective_cwd());
                let store = store.map_or_else(|| SettingsStore::open(&paths.config), Ok);
                let settings = match store.and_then(|store| store.load_cached()) {
                    Ok(snapshot) => Ok(Some(snapshot.settings.clone())),
                    Err(SettingsError::Missing) => Ok(None),
                    Err(error) => Err(error.to_string()),
                };
                let inventory = |settings| {
                    Inventory {
                        session_id: id,
                        cwd,
                        paths: &paths,
                        environment: &environment,
                        grant: grant.clone(),
                        order: &order,
                        settings,
                        root,
                        turns: turns.as_deref(),
                        cancelled,
                    }
                    .build()
                };
                match request {
                    Request::CheckLaunch => {
                        let launch = &paths.launch;
                        if !launch.no_prompt_templates
                            && !launch.templates.is_empty()
                            && let Ok(Some(settings)) = &settings
                            && settings.prompt_paths.len() + launch.templates.len()
                                > quip_tools::resources::MAX_EXTRA_PATHS
                        {
                            return Err("explicit prompt paths exceed the resource limits".into());
                        }
                        if !launch.skills.is_empty()
                            && let Some(turns) = turns.as_deref()
                        {
                            let mut turn = turns.skills();
                            if let Some((mut roots, _)) = skill_paths(
                                turn.paths.as_ref(),
                                &environment,
                                cwd,
                                &paths.config,
                                &mut turn.settings,
                                launch,
                            )
                            .map_err(|error| error.to_string())?
                            {
                                if let Some(builtin) = &turn.builtin {
                                    roots = builtin.add(roots, &turn.settings);
                                }
                                skills::validate_launch_registry(
                                    &roots,
                                    &turn.settings,
                                    &turn.limits,
                                    &launch.skills,
                                    cancelled,
                                )
                                .map_err(|error| error.to_string())?;
                            }
                        }
                        Ok(ServerResult::LaunchResourcesSet)
                    }
                    Request::Expand {
                        input,
                        templates_only,
                    } => {
                        // `/skill:name` expands before templates, and a
                        // name no skill has reaches them unchanged, so a
                        // template named `skill:x` still expands. Skills are
                        // found as the inventory finds them, so with
                        // inference they expand while the settings file is
                        // invalid.
                        let chat = ChatPaths {
                            launch: &paths.launch,
                            environment: &environment,
                            cwd,
                            config: &paths.config,
                            order: &order,
                        };
                        if !templates_only
                            && let Some(command) = skill_block::split_skill_command(&input)
                            && let Some(turn) = TurnSkills::for_chat(turns.as_deref(), &settings)
                            && let Some(text) = expand_skill(&turn, &chat, cancelled, command)?
                        {
                            return Ok(ServerResult::ExpandedPrompt(Some(text)));
                        }
                        // Without its `prompt_paths` a template from them
                        // would go to the model as plain text, so template
                        // expansion still needs valid settings.
                        let settings = if paths.launch.no_prompt_templates {
                            None
                        } else {
                            settings?
                        };
                        let resources = load(cwd, &paths, &environment, settings.as_ref())?;
                        resources
                            .expand(&input)
                            .map(ServerResult::ExpandedPrompt)
                            .map_err(|e| e.to_string())
                    }
                    Request::Inventory => inventory(settings).map(ServerResult::SessionResources),
                    Request::Reload(mcp) => {
                        // Read first, so the inventory lists at least the
                        // saved settings the status names.
                        let live = turns.as_deref().and_then(TurnResources::settings_status);
                        inventory(settings).map(|inventory| {
                            ServerResult::ResourcesReloaded(Box::new(ResourceReload {
                                inventory,
                                mcp,
                                settings: live,
                            }))
                        })
                    }
                }
            },
        )
        .await
        .map_err(|reason| protocol(ErrorCode::InvalidRequest, reason))?
        .ok_or_else(|| protocol(ErrorCode::Busy, "resource lookup cancelled"))
    }
}

/// What a resource worker answers.
enum Request {
    Inventory,
    CheckLaunch,
    /// The expansion of `input` as a `/skill:` command or a prompt template,
    /// or as a template only.
    Expand {
        input: String,
        templates_only: bool,
    },
    /// The inventory, sent with what a reload did with MCP connections.
    Reload(McpReload),
}

/// Context files and prompt templates, with the global `prompt_paths` from
/// `settings`.
fn load(
    cwd: &Path,
    paths: &RuntimePaths,
    environment: &[(OsString, OsString)],
    settings: Option<&Settings>,
) -> Result<ProjectResources, String> {
    let roots = ResourceRoots::new(environment, cwd);
    let extra: Vec<_> = settings
        .filter(|_| !paths.launch.no_prompt_templates)
        .map(|settings| {
            settings
                .prompt_paths
                .iter()
                .map(|path| roots.labels.expand(path))
                .collect()
        })
        .unwrap_or_default();
    ProjectResources::load_selected(
        cwd,
        &paths.config,
        roots.labels.agent(),
        &extra,
        roots.labels.clone(),
        &paths.launch,
    )
    .map_err(|e| e.to_string())
}

/// The text `/skill:name args` sends in place of the command: the
/// skill's block, as [`skills::invocation_text`] writes it, for a skill the
/// chat's next turn would find. `None` when no such skill has the name,
/// which includes every skill while skills are off or disabled by name, so
/// the command reaches templates and then the model as typed. A skill that is
/// found but cannot be read, for example because its file changed since
/// discovery, is [`skill_block::skill_load_error`]. Clients report it and
/// then ask for the command's expansion as a template only,
/// sending it as typed when no template has its name.
fn expand_skill(
    turn: &TurnSkills,
    chat: &ChatPaths,
    cancelled: &AtomicBool,
    (name, args): (&str, &str),
) -> Result<Option<String>, String> {
    let catalog = match turn.catalog(chat, cancelled) {
        Ok(Some(catalog)) => catalog,
        Err(SkillError::Cancelled) => return Err("skill discovery was cancelled".into()),
        // Discovery that fails offers the chat's turns no skills either; the
        // listing names why under `[Skill warnings]`.
        Ok(None) | Err(_) => return Ok(None),
    };
    if !catalog.skills.iter().any(|skill| skill.name == name) {
        return Ok(None);
    }
    // A skill the model may not load is still the user's to send.
    let text = catalog
        .load(name, Invocation::User)
        .and_then(|loaded| {
            let location = catalog.origin_label(&loaded.skill);
            skills::invocation_text(
                &loaded.skill.name,
                &location,
                location.parent().unwrap_or(&location),
                &skills::body(&loaded.markdown),
                args,
            )
        })
        .map_err(|error| skill_block::skill_load_error(name, &error.to_string()))?;
    if text.len() > MAX_STORED_TEXT_BYTES {
        return Err("expanded skill command exceeds its byte limit".into());
    }
    Ok(Some(text))
}

/// One inventory query, on a resource worker.
struct Inventory<'a> {
    session_id: SessionId,
    cwd: &'a Path,
    paths: &'a RuntimePaths,
    environment: &'a [(OsString, OsString)],
    /// An ephemeral chat's trust grant.
    grant: Option<GrantCell>,
    /// What orders the chat's skill roots.
    order: &'a SkillOrder,
    /// The global settings, `None` without a file, or why they could not be
    /// read.
    settings: Result<Option<Settings>, String>,
    /// Whether the chat is a root chat, the only kind that runs extensions.
    root: bool,
    /// `None` without inference.
    turns: Option<&'a TurnResources>,
    cancelled: &'a AtomicBool,
}

impl Inventory<'_> {
    /// Invalid settings do not fail the inventory. The `prompt_paths`
    /// templates and the extensions are left out, a daemon with inference
    /// still lists the skills its turns use, and `[Resource diagnostics]`
    /// names the error.
    fn build(self) -> Result<ResourceInventory, String> {
        let valid = self.settings.as_ref().ok().and_then(Option::as_ref);
        let resources = load(self.cwd, self.paths, self.environment, valid)?;
        let mut inventory = resources.manifest();
        let discovered = resources.omitted_diagnostics();
        let mut omitted = Omitted {
            prompt: discovered.prompt,
            context: discovered.context,
            ..Omitted::default()
        };
        if let Err(error) = &self.settings {
            let message = format!("settings.toml error: {error}");
            inventory.diagnostics.insert(0, message.clone());
            inventory.context_diagnostics.insert(
                0,
                ResourceDiagnostic {
                    severity: DiagnosticSeverity::Error,
                    path: None,
                    message,
                    collision: None,
                },
            );
        }
        if let Some(turn) = TurnSkills::for_chat(self.turns, &self.settings) {
            omitted.skill_diagnostics = self.list_skills(&turn, &mut inventory)?;
        }
        // Extensions start only in a root chat's turns, and only while the
        // agent permissions in settings allow them, so a daemon without
        // inference, a child chat and a restricted root list none. The
        // extension command list names the restriction under
        // `[Extension issues]`. A project extension is listed while a trust
        // decision admits it, in place of a global one of the same name.
        // Without a settings file nothing restricts them and none is global.
        let global = match &self.settings {
            Ok(Some(settings)) => self
                .turns
                .filter(|turns| !extensions::restricted(settings, turns.agents_from_settings))
                .map(|_| extensions::discover(&settings.extensions)),
            Ok(None) => Some(Vec::new()),
            Err(_) => None,
        };
        if let (Some(global), Some(turns)) = (global, self.turns)
            && self.root
        {
            let project = self.project_extensions(turns);
            let launch = &self.paths.launch.extensions;
            inventory.extensions = extensions::selected(launch, Some(global), project)
                .into_iter()
                .filter(extensions::may_launch)
                .map(|extension| {
                    let scope = match extension.source {
                        ExtensionSource::Project(_)
                            if launch_extension_path(launch, &extension.name).is_some() =>
                        {
                            ResourceScope::Path
                        }
                        ExtensionSource::GlobalSettings => ResourceScope::User,
                        ExtensionSource::Project(_) => ResourceScope::Project,
                    };
                    let path = if scope == ResourceScope::Path {
                        launch_extension_label(&extension.name)
                    } else {
                        extension.settings.command.to_string_lossy().into_owned()
                    };
                    ExtensionInfo {
                        name: extension.name,
                        path,
                        scope,
                    }
                })
                .collect();
        }
        budget::fit(&mut inventory, omitted);
        Ok(inventory)
    }

    /// The project extensions a trust decision admits now in the chat's
    /// folder, scanned as the chat's next turn scans it. A folder that cannot
    /// be scanned admits none.
    fn project_extensions(&self, turns: &TurnResources) -> Vec<extensions::DiscoveredExtension> {
        let mut context = turns.trust.context(
            self.session_id,
            self.cwd,
            self.environment.to_vec(),
            self.grant.clone(),
        );
        context.extensions = self.paths.launch.extensions.clone();
        turns
            .trust
            .evaluate_now(&context)
            .map(|(scan, evaluation)| extensions::admitted(&scan, &evaluation))
            .unwrap_or_default()
    }

    /// Lists the skills a turn would offer and returns how many of their
    /// warnings discovery left out. A problem that stops discovery, which
    /// blocks the chat's turns, is a skill error.
    fn list_skills(
        &self,
        turn: &TurnSkills,
        inventory: &mut ResourceInventory,
    ) -> Result<usize, String> {
        let error = |message: String| ResourceDiagnostic {
            severity: DiagnosticSeverity::Error,
            path: None,
            message,
            collision: None,
        };
        // The same selection and labels govern discovery in a turn.
        let chat = ChatPaths {
            launch: &self.paths.launch,
            environment: self.environment,
            cwd: self.cwd,
            config: &self.paths.config,
            order: self.order,
        };
        let catalog = match turn.catalog(&chat, self.cancelled) {
            Ok(Some(catalog)) => catalog,
            Ok(None) => return Ok(0),
            Err(SkillError::Cancelled) => {
                return Err("skill discovery was cancelled".into());
            }
            Err(problem) => {
                inventory.skill_diagnostics.push(error(problem.to_string()));
                return Ok(0);
            }
        };
        inventory.skills = catalog
            .skills
            .iter()
            .map(|skill| SkillInfo {
                name: skill.name.clone(),
                description: one_line(&skill.description),
                // Where discovery found it.
                path: catalog.origin_label(skill).to_string_lossy().into_owned(),
                // CLI roots have their own group. Saved extra paths are user skills.
                scope: match &skill.source {
                    SkillSource::Project { .. } => ResourceScope::Project,
                    SkillSource::Additional
                        if self
                            .paths
                            .launch
                            .skills
                            .iter()
                            .any(|path| skill.origin().starts_with(path)) =>
                    {
                        ResourceScope::Path
                    }
                    SkillSource::User { .. }
                    | SkillSource::Additional
                    | SkillSource::Codex
                    | SkillSource::Claude
                    | SkillSource::ClaudePlugin { .. }
                    | SkillSource::Builtin => ResourceScope::User,
                },
                package: match &skill.source {
                    SkillSource::ClaudePlugin { plugin } => Some(format!("plugin:{plugin}")),
                    SkillSource::Additional
                    | SkillSource::Codex
                    | SkillSource::Claude
                    | SkillSource::User { .. }
                    | SkillSource::Project { .. }
                    | SkillSource::Builtin => None,
                },
                model_invocable: !skill.disable_model_invocation,
            })
            .collect();
        inventory
            .skill_diagnostics
            .extend(catalog.diagnostics.iter().map(skill_diagnostic));
        Ok(catalog.omitted_diagnostics)
    }
}

/// A chat variable that slows skill discovery down in test builds, by the
/// milliseconds it names, standing in for a slow or very large skill tree.
/// It is read from the chat's captured environment, so it affects only that
/// chat.
#[cfg(test)]
pub(crate) const SLOW_DISCOVERY: &str = "QUIP_TEST_SLOW_SKILL_DISCOVERY_MS";

/// Waits as [`SLOW_DISCOVERY`] asks, until the request is cancelled.
#[cfg(test)]
fn slow_discovery(environment: &[(OsString, OsString)], cancelled: &AtomicBool) {
    use std::{
        sync::atomic::Ordering,
        time::{Duration, Instant},
    };
    let Some(delay) = environment
        .iter()
        .find(|(name, _)| name == SLOW_DISCOVERY)
        .and_then(|(_, value)| value.to_str()?.parse().ok())
    else {
        return;
    };
    let until = Instant::now() + Duration::from_millis(delay);
    while Instant::now() < until && !cancelled.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A discovery warning as the listing draws it. A duplicate name becomes a
/// collision, `name "<name>" collision`, so the copies group.
fn skill_diagnostic(diagnostic: &SkillDiagnostic) -> ResourceDiagnostic {
    let path = diagnostic.path.to_string_lossy().into_owned();
    match &diagnostic.collision {
        Some(collision) => ResourceDiagnostic {
            severity: DiagnosticSeverity::Warning,
            message: format!("name \"{}\" collision", collision.name),
            collision: Some(ResourceCollision {
                name: collision.name.clone(),
                winner_path: collision.winner.to_string_lossy().into_owned(),
                loser_path: path.clone(),
            }),
            path: Some(path),
        },
        None => ResourceDiagnostic {
            severity: DiagnosticSeverity::Warning,
            path: Some(path),
            message: diagnostic.message.clone(),
            collision: None,
        },
    }
}

/// A skill description's first line, at most [`MAX_SKILL_DESCRIPTION_BYTES`].
fn one_line(description: &str) -> String {
    let line = description.trim().lines().next().unwrap_or_default().trim();
    budget::cut(line, MAX_SKILL_DESCRIPTION_BYTES)
}

pub(crate) struct ResourceRoots {
    labels: ResourceLabels,
}

impl ResourceRoots {
    pub fn new(environment: &[(OsString, OsString)], cwd: &Path) -> Self {
        Self {
            labels: ResourceLabels::from_snapshot(environment, cwd),
        }
    }

    /// The system prompt files and project instructions for one execution.
    pub fn prompt_resources(
        &self,
        cwd: &Path,
        config: &Path,
        launch: &LaunchResources,
    ) -> Result<ProjectResources, String> {
        ProjectResources::selected_instructions(
            cwd,
            config,
            self.labels.agent(),
            self.labels.clone(),
            launch,
        )
        .map_err(|e| e.to_string())
    }
}

// A `SYSTEM.md` or `APPEND_SYSTEM.md` may be as long as the custom prompt in settings.
const _: () = assert!(
    quip_tools::resources::MAX_SYSTEM_FILE_BYTES == crate::settings::MAX_SYSTEM_PROMPT_BYTES
);
// The custom prompt's section holds the custom prompt, the global
// `APPEND_SYSTEM.md`, any CLI addendum and the project instructions (at most 128 KiB, escaped
// for JSON), so a section with each at its limit is still stored.
const _: () = assert!(
    3 * crate::settings::MAX_SYSTEM_PROMPT_BYTES + 512 * 1024 <= quip_types::MAX_SECTION_BLOB_BYTES
);

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn suppressed_skill_roots_cannot_reject_an_explicit_launch_or_erase_its_labels() {
        let cwd = Path::new("/project");
        let config = Path::new("/config");
        let invalid = [
            ("HOME".into(), "/home/user".into()),
            ("HOME".into(), "/different".into()),
            ("CODEX_HOME".into(), "/private".into()),
            ("CLAUDE_CONFIG_DIR".into(), "relative".into()),
        ];
        let mut settings = SkillSettings {
            additional_dirs: vec!["/extra".into()],
            disabled_skills: vec!["disabled".into()],
            ..Default::default()
        };
        let mut launch = LaunchResources {
            no_skills: true,
            ..Default::default()
        };
        assert!(
            skill_paths(None, &invalid, cwd, config, &mut settings, &launch)
                .unwrap()
                .is_none()
        );
        launch.skills.push("/private/single.md".into());
        let (_, labels) = skill_paths(None, &invalid, cwd, config, &mut settings, &launch)
            .unwrap()
            .unwrap();
        assert_eq!(
            labels.path(&launch.skills[0]),
            Path::new("quip-resource://codex/single.md")
        );
        assert!(settings.additional_dirs.is_empty());
        assert!(
            !settings.user
                && !settings.project
                && !settings.builtin
                && !settings.codex
                && !settings.claude
                && !settings.claude_plugins
        );
        assert_eq!(settings.disabled_skills, ["disabled"]);
        launch.no_skills = false;
        let mut fresh = SkillSettings::default();
        assert!(
            skill_paths(None, &[], cwd, config, &mut fresh, &launch)
                .unwrap()
                .is_some()
        );
        assert!(!fresh.user && !fresh.builtin && !fresh.project);
        fresh.enabled = false;
        assert!(
            skill_paths(None, &invalid, cwd, config, &mut fresh, &launch)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_description_lists_as_its_first_line_within_the_limit() {
        assert_eq!(one_line("\n  Edit prose.\nMore detail.\n"), "Edit prose.");
        let long = "é".repeat(MAX_SKILL_DESCRIPTION_BYTES);
        let cut = one_line(&long);
        assert_eq!(cut.len(), MAX_SKILL_DESCRIPTION_BYTES);
        assert!(long.starts_with(&cut));
    }

    #[test]
    fn a_duplicate_skill_is_drawn_as_a_collision_and_other_warnings_keep_their_text() {
        let collided = SkillDiagnostic {
            path: PathBuf::from("/home/u/.claude/skills/edit/SKILL.md"),
            message: "duplicate skill name; the earlier source takes precedence".into(),
            collision: Some(skills::SkillCollision {
                name: "edit".into(),
                winner: PathBuf::from("/home/u/.codex/skills/edit/SKILL.md"),
            }),
        };
        assert_eq!(
            skill_diagnostic(&collided),
            ResourceDiagnostic {
                severity: DiagnosticSeverity::Warning,
                path: Some("/home/u/.claude/skills/edit/SKILL.md".into()),
                message: "name \"edit\" collision".into(),
                collision: Some(ResourceCollision {
                    name: "edit".into(),
                    winner_path: "/home/u/.codex/skills/edit/SKILL.md".into(),
                    loser_path: "/home/u/.claude/skills/edit/SKILL.md".into(),
                }),
            }
        );
        let plain = SkillDiagnostic {
            path: PathBuf::from("/opt/skills/x/SKILL.md"),
            message: "skill description is missing".into(),
            collision: None,
        };
        assert_eq!(
            skill_diagnostic(&plain),
            ResourceDiagnostic {
                severity: DiagnosticSeverity::Warning,
                path: Some("/opt/skills/x/SKILL.md".into()),
                message: "skill description is missing".into(),
                collision: None,
            }
        );
    }
}
