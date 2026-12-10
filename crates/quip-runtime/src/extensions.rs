//! Daemon-owned native extension processes.
//!
//! Each root chat gets at most one process per enabled extension. The process
//! starts the first time the chat needs it: when a turn collects tool
//! definitions, or when a client lists or runs the chat's extension commands.
//! It stops after it has been idle for [`IDLE_TIMEOUT`] with no active turn,
//! when its definition changes or is disabled, when `/reload` restarts it, or
//! when the daemon stops. Each process answers one request at a time behind
//! its own lock, so a slow command delays only later requests to the same
//! extension; model requests reuse its last handshake instead of waiting.
//! Tool calls use the executor's prepared/started/settled journal; a call whose
//! response is lost after dispatch becomes `outcome_unknown`.
//!
//! A process starts in a directory with an environment, its placement. A turn
//! starts processes with the placement it prepared, and while a turn of the
//! chat runs, every other request (a command or a listing) uses that turn's
//! placement too, so it never replaces the process the turn is using. A
//! refresh or directory override therefore reaches the chat's processes at the
//! first request after the turn ends.

use crate::{
    Result, RuntimeError, RuntimePaths, Settings, SettingsError, SettingsStore,
    settings::ExtensionSettings,
};
use quip_agent::executor::{ExternalToolFuture, ExternalTools};
use quip_tools::{
    ToolError, ToolResult,
    extension::split_tool_name,
    native::{
        Cancellation, ToolContext,
        extension::{Description, ExtensionHostError, ExtensionLaunch, ExtensionSession},
    },
};
use quip_types::{
    ExtensionCommandInfo, ExtensionCommandList, ExtensionCommandOutcome, ExtensionPanel,
    ExtensionStatus, RunLease, SessionId, ToolDefinition,
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as SyncMutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, MutexGuard, OwnedSemaphorePermit, Semaphore},
    task::{JoinHandle, JoinSet},
};

pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_OPEN_PROCESSES: usize = 64;
const MAX_TRACKED_CHATS: usize = 128;
const MAX_COMMAND_TASKS: usize = 32;
const STARTUP_BACKOFF: Duration = Duration::from_secs(30);

/// Where an extension definition came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExtensionSource {
    /// `[extensions.NAME]` in the user's global settings file.
    GlobalSettings,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct DiscoveredExtension {
    pub name: String,
    pub source: ExtensionSource,
    pub settings: ExtensionSettings,
}

/// Every extension definition visible to chats, in name order. Only global
/// settings are read; project-scoped definitions are not discovered yet.
pub(crate) fn discover(settings: &Settings) -> Vec<DiscoveredExtension> {
    settings
        .extensions
        .iter()
        .map(|(name, settings)| DiscoveredExtension {
            name: name.clone(),
            source: ExtensionSource::GlobalSettings,
            settings: settings.clone(),
        })
        .collect()
}

/// The single decision whether a discovered extension may start a process.
/// A global definition is explicit user configuration, so its `enabled` flag
/// decides. A project-scoped source must add its trust check here.
pub(crate) fn may_launch(extension: &DiscoveredExtension) -> bool {
    match extension.source {
        ExtensionSource::GlobalSettings => extension.settings.enabled,
    }
}

fn load(settings: &SettingsStore) -> std::result::Result<Vec<DiscoveredExtension>, SettingsError> {
    match settings.load_cached() {
        Ok(snapshot) => Ok(discover(&snapshot.settings)),
        Err(SettingsError::Missing) => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

pub(crate) struct Extensions {
    settings: SettingsStore,
    agents_from_settings: bool,
    chats: HashMap<SessionId, Arc<Chat>>,
    pins: Pins,
    admission: Arc<Semaphore>,
    cleanup: Option<JoinHandle<()>>,
    commands: JoinSet<()>,
    /// Each running command task's cancellation, by task ID.
    cancellations: HashMap<tokio::task::Id, Cancellation>,
}

#[derive(Default)]
struct Chat {
    /// One slot per extension. A slot's lock covers each request to its
    /// process, so a slow command never delays another extension.
    slots: SyncMutex<BTreeMap<String, Arc<Slot>>>,
    health: SyncMutex<BTreeMap<String, Health>>,
    /// Turns holding this chat's tool adapter. Their processes stay open.
    turns: AtomicUsize,
}

/// The placements of each chat's running turns, oldest first. Requests from
/// outside a turn use the newest one's, so they never replace the process a
/// turn is using. A turn pins its placement whether or not its chat has an
/// entry in the chat table yet.
#[derive(Clone, Default)]
struct Pins(Arc<SyncMutex<HashMap<SessionId, Vec<Arc<Placement>>>>>);

impl Pins {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, Vec<Arc<Placement>>>> {
        self.0.lock().expect("extension pins lock")
    }

    fn pin(&self, session: SessionId, placement: Arc<Placement>) {
        self.lock().entry(session).or_default().push(placement);
    }

    fn unpin(&self, session: SessionId, placement: &Arc<Placement>) {
        let mut pins = self.lock();
        let Some(turns) = pins.get_mut(&session) else {
            return;
        };
        if let Some(index) = turns.iter().position(|pin| Arc::ptr_eq(pin, placement)) {
            turns.remove(index);
        }
        if turns.is_empty() {
            pins.remove(&session);
        }
    }

    /// The placement of the chat's newest running turn.
    fn newest(&self, session: SessionId) -> Option<Arc<Placement>> {
        self.lock().get(&session)?.last().cloned()
    }
}

/// The directory and environment a chat's extension processes start with.
struct Placement {
    cwd: PathBuf,
    environment: Vec<(OsString, OsString)>,
}

impl Placement {
    /// A process's launch with this placement; `PWD` names the directory.
    fn launch(&self, settings: &ExtensionSettings) -> ExtensionLaunch {
        let mut environment: Vec<_> = without_pwd(&self.environment).cloned().collect();
        environment.push((OsString::from("PWD"), self.cwd.clone().into_os_string()));
        ExtensionLaunch {
            executable: settings.command.clone(),
            args: settings.args.iter().map(OsString::from).collect(),
            cwd: self.cwd.clone(),
            environment,
            call_timeout: settings.timeout(),
        }
    }

    /// Whether both placements give a process the same launch. Neither
    /// environment is copied, so this is cheap enough for every request.
    fn launches_like(self: &Arc<Self>, other: &Arc<Self>) -> bool {
        Arc::ptr_eq(self, other)
            || (self.cwd == other.cwd
                && without_pwd(&self.environment).eq(without_pwd(&other.environment)))
    }
}

fn without_pwd(
    environment: &[(OsString, OsString)],
) -> impl Iterator<Item = &(OsString, OsString)> {
    environment.iter().filter(|(key, _)| key != "PWD")
}

#[derive(Default)]
struct Slot {
    open: Mutex<Option<Open>>,
    /// Read without the process lock, so a model request never waits behind a
    /// running command.
    shared: SyncMutex<Advertisement>,
}

/// What the current process negotiated, and which run saw its tools.
#[derive(Default)]
struct Advertisement {
    extension: Option<DiscoveredExtension>,
    description: Option<Description>,
    lease: Option<RunLease>,
}

impl Slot {
    fn shared(&self) -> std::sync::MutexGuard<'_, Advertisement> {
        self.shared.lock().expect("extension advertisement lock")
    }

    /// Forgets the negotiated description and advertisement.
    fn clear(&self) {
        *self.shared() = Advertisement::default();
    }

    /// Records a successful start. A restarted process keeps the run's
    /// advertisement while its definition is unchanged.
    fn describe(&self, extension: &DiscoveredExtension, description: &Description) {
        let mut shared = self.shared();
        if shared.extension.as_ref() != Some(extension) {
            shared.lease = None;
        }
        shared.extension = Some(extension.clone());
        shared.description = Some(description.clone());
    }

    fn cached(&self, extension: &DiscoveredExtension) -> Option<Description> {
        let shared = self.shared();
        shared
            .description
            .clone()
            .filter(|_| shared.extension.as_ref() == Some(extension))
    }

    /// Advertises the negotiated tools to a run.
    fn advertise(&self, extension: &DiscoveredExtension, lease: RunLease) -> Vec<ToolDefinition> {
        let mut shared = self.shared();
        if shared.extension.as_ref() != Some(extension) {
            return Vec::new();
        }
        let Some(definitions) = shared
            .description
            .as_ref()
            .map(|description| description.definitions.clone())
        else {
            return Vec::new();
        };
        shared.lease = Some(lease);
        definitions
    }

    fn advertised_to(&self, lease: RunLease, extension: &DiscoveredExtension) -> bool {
        let shared = self.shared();
        shared.lease == Some(lease) && shared.extension.as_ref() == Some(extension)
    }
}

struct Open {
    extension: DiscoveredExtension,
    /// The placement the session's launch was built from.
    placement: Arc<Placement>,
    session: ExtensionSession,
    last_used: Instant,
    _admission: OwnedSemaphorePermit,
}

#[derive(Clone)]
struct Health {
    settings: ExtensionSettings,
    running: bool,
    error: Option<String>,
    description: Option<Summary>,
    observed: Instant,
}

#[derive(Clone)]
struct Summary {
    identity: String,
    tools: Vec<String>,
    commands: Vec<String>,
    panels: Vec<String>,
}

impl Summary {
    fn new(description: &Description) -> Self {
        Self {
            identity: format!(
                "{} {}",
                description.identity.name, description.identity.version
            ),
            tools: description
                .definitions
                .iter()
                .map(|tool| tool.name.clone())
                .collect(),
            commands: description
                .manifest
                .commands
                .iter()
                .map(|command| command.name.clone())
                .collect(),
            panels: description
                .manifest
                .panels
                .iter()
                .map(|panel| panel.name.clone())
                .collect(),
        }
    }
}

/// One chat's view of extensions with its captured environment.
#[derive(Clone)]
pub(crate) struct ChatScope {
    ephemeral: bool,
    settings: SettingsStore,
    agents_from_settings: bool,
    session: SessionId,
    chat: Arc<Chat>,
    pins: Pins,
    placement: Arc<Placement>,
    /// A turn's own scope starts processes with its own placement. Any other
    /// scope uses the placement of the chat's running turn while one runs.
    turn: bool,
    admission: Arc<Semaphore>,
}

/// Whether a chat may use a configured extension right now.
enum Access {
    Allowed(DiscoveredExtension),
    /// Enabled, but the agent permissions in settings are not full.
    Restricted,
    Unavailable,
}

const RESTRICTED: &str = "extensions require full agent permissions in settings";
const NOT_ADVERTISED: &str = "Extension tool was not advertised for this run.";
const ACCESS_CHANGED: &str = "Extension configuration changed or access was disabled.";

struct TurnExtensions {
    scope: ChatScope,
    lease: RunLease,
}

impl TurnExtensions {
    /// Pins the chat's processes to this turn's placement until it drops.
    fn new(mut scope: ChatScope, lease: RunLease) -> Self {
        scope.turn = true;
        scope.chat.turns.fetch_add(1, Ordering::AcqRel);
        scope.pins.pin(scope.session, scope.placement.clone());
        Self { scope, lease }
    }
}

impl Drop for TurnExtensions {
    fn drop(&mut self) {
        self.scope.chat.turns.fetch_sub(1, Ordering::AcqRel);
        self.scope
            .pins
            .unpin(self.scope.session, &self.scope.placement);
    }
}

impl Extensions {
    pub(crate) fn new(paths: &RuntimePaths, agents_from_settings: bool) -> Result<Self> {
        Ok(Self {
            settings: SettingsStore::open(&paths.config)
                .map_err(|error| RuntimeError::State(error.to_string()))?,
            agents_from_settings,
            chats: HashMap::new(),
            pins: Pins::default(),
            admission: Arc::new(Semaphore::new(MAX_OPEN_PROCESSES)),
            cleanup: None,
            commands: JoinSet::new(),
            cancellations: HashMap::new(),
        })
    }

    /// Whether any configured extension may start a process.
    pub(crate) fn any_launchable(&self) -> bool {
        load(&self.settings).is_ok_and(|extensions| extensions.iter().any(may_launch))
    }

    /// Returns `None` when no extension may launch or the chat table is full.
    /// Processes start in `cwd` with `environment`, the chat's snapshot,
    /// unless a turn of the chat is running when they start: then they start
    /// with that turn's.
    pub(crate) fn scope(
        &mut self,
        session: SessionId,
        cwd: &Path,
        environment: &[(OsString, OsString)],
        ephemeral: bool,
    ) -> Option<ChatScope> {
        let placement = Placement {
            cwd: cwd.to_path_buf(),
            environment: environment.to_vec(),
        };
        self.scope_at(session, Arc::new(placement), ephemeral)
    }

    /// A scope with the placement of the chat's newest running turn, which
    /// needs no read of the chat's current binding. `None` when no turn of
    /// the chat is running, no extension may launch or the chat table is full.
    pub(crate) fn running_turn_scope(
        &mut self,
        session: SessionId,
        ephemeral: bool,
    ) -> Option<ChatScope> {
        let placement = self.pins.newest(session)?;
        self.scope_at(session, placement, ephemeral)
    }

    fn scope_at(
        &mut self,
        session: SessionId,
        placement: Arc<Placement>,
        ephemeral: bool,
    ) -> Option<ChatScope> {
        if !self.any_launchable() {
            return None;
        }
        if self.chats.len() >= MAX_TRACKED_CHATS && !self.chats.contains_key(&session) {
            self.reap();
            if self.chats.len() >= MAX_TRACKED_CHATS {
                return None;
            }
        }
        Some(ChatScope {
            ephemeral,
            settings: self.settings.clone(),
            agents_from_settings: self.agents_from_settings,
            session,
            chat: self.chats.entry(session).or_default().clone(),
            pins: self.pins.clone(),
            placement,
            turn: false,
            admission: self.admission.clone(),
        })
    }

    pub(crate) fn for_turn(
        &mut self,
        session: SessionId,
        lease: RunLease,
        context: &ToolContext,
        ephemeral: bool,
    ) -> Option<Arc<dyn ExternalTools>> {
        let scope = self.scope(session, &context.cwd, &context.environment, ephemeral)?;
        Some(Arc::new(TurnExtensions::new(scope, lease)))
    }

    pub(crate) fn command_capacity(&self) -> bool {
        self.commands.len() < MAX_COMMAND_TASKS
    }

    /// Runs a command task off the daemon's control loop. A forced stop cancels
    /// it through `cancellation`.
    pub(crate) fn spawn_command(
        &mut self,
        cancellation: Cancellation,
        task: impl Future<Output = ()> + Send + 'static,
    ) {
        let id = self.commands.spawn(task).id();
        self.cancellations.insert(id, cancellation);
    }

    /// Running commands count as daemon work, so an ordinary stop waits for them.
    pub(crate) fn has_commands(&self) -> bool {
        !self.commands.is_empty()
    }

    /// Waits for the next command task to end.
    pub(crate) async fn next_command(&mut self) -> Option<()> {
        let result = self.commands.join_next_with_id().await?;
        let id = match result {
            Ok((id, ())) => id,
            Err(error) => error.id(),
        };
        self.cancellations.remove(&id);
        Some(())
    }

    pub(crate) fn cancel_commands(&self) {
        for cancellation in self.cancellations.values() {
            cancellation.cancel();
        }
    }

    pub(crate) fn has_chats(&self) -> bool {
        !self.chats.is_empty()
    }

    pub(crate) fn status(&self) -> Result<Vec<ExtensionStatus>> {
        let extensions =
            load(&self.settings).map_err(|error| RuntimeError::State(error.to_string()))?;
        let mut statuses = Vec::with_capacity(extensions.len());
        for extension in extensions {
            let mut status = ExtensionStatus {
                enabled: may_launch(&extension),
                name: extension.name.clone(),
                running_sessions: 0,
                identity: None,
                tools: Vec::new(),
                commands: Vec::new(),
                panels: Vec::new(),
                last_error: None,
            };
            let mut latest: Option<(Instant, Health)> = None;
            for chat in self.chats.values() {
                let health = chat.health.lock().expect("extension health lock");
                let Some(health) = health
                    .get(&extension.name)
                    .filter(|health| health.settings == extension.settings)
                else {
                    continue;
                };
                status.running_sessions += u32::from(health.running && status.enabled);
                if latest.as_ref().is_none_or(|(at, _)| *at < health.observed) {
                    latest = Some((health.observed, health.clone()));
                }
            }
            if let Some((_, health)) = latest {
                status.last_error = health.error;
                if let Some(summary) = health.description {
                    status.identity = Some(summary.identity);
                    status.tools = summary.tools;
                    status.commands = summary.commands;
                    status.panels = summary.panels;
                }
            }
            statuses.push(status);
        }
        Ok(statuses)
    }

    /// Stops idle, changed, disabled, or exited processes. Processes in a chat
    /// with a running turn stay open until the turn ends, and a process that is
    /// answering a request is checked again later.
    pub(crate) fn reap(&mut self) {
        if self
            .cleanup
            .as_ref()
            .is_some_and(|task| !task.is_finished())
        {
            return;
        }
        let current: BTreeMap<_, _> = load(&self.settings)
            .unwrap_or_default()
            .into_iter()
            .map(|extension| (extension.name.clone(), extension))
            .collect();
        let mut closed = Vec::new();
        self.chats.retain(|_, chat| {
            let turn_running = chat.turns.load(Ordering::Acquire) > 0;
            let mut slots = chat.slots.lock().expect("extension slots lock");
            let mut health = chat.health.lock().expect("extension health lock");
            slots.retain(|name, slot| {
                let Ok(mut open) = slot.open.try_lock() else {
                    return true;
                };
                if let Some(entry) = open.as_mut() {
                    let changed = current
                        .get(name)
                        .is_none_or(|live| *live != entry.extension || !may_launch(live));
                    let idle = !turn_running && entry.last_used.elapsed() >= IDLE_TIMEOUT;
                    if changed || idle || !entry.session.is_running() {
                        closed.extend(open.take());
                        slot.clear();
                        if let Some(status) = health.get_mut(name) {
                            status.running = false;
                        }
                    }
                }
                open.is_some() || Arc::strong_count(slot) > 1
            });
            // Status stays visible while a process is open, however long
            // since its last request.
            health.retain(|name, status| {
                current
                    .get(name)
                    .is_some_and(|live| live.settings == status.settings)
                    && (slots.contains_key(name) || status.observed.elapsed() < IDLE_TIMEOUT)
            });
            !health.is_empty() || !slots.is_empty() || Arc::strong_count(chat) > 1
        });
        if !closed.is_empty() {
            self.cleanup = Some(tokio::spawn(shutdown_all(closed)));
        }
    }

    pub(crate) async fn shutdown(&mut self) -> Result<()> {
        self.cancel_commands();
        self.commands.abort_all();
        while self.next_command().await.is_some() {}
        if let Some(task) = self.cleanup.take() {
            task.await.map_err(|_| RuntimeError::WorkerStopped)?;
        }
        let mut closed = Vec::new();
        for (_, chat) in self.chats.drain() {
            let slots = std::mem::take(&mut *chat.slots.lock().expect("extension slots lock"));
            for slot in slots.into_values() {
                closed.extend(slot.open.lock().await.take());
            }
        }
        shutdown_all(closed).await;
        Ok(())
    }
}

async fn shutdown_all(closed: Vec<Open>) {
    let mut tasks = JoinSet::new();
    for mut entry in closed {
        tasks.spawn(async move { entry.session.shutdown().await });
    }
    while tasks.join_next().await.is_some() {}
}

type Guard<'a> = MutexGuard<'a, Option<Open>>;

impl ChatScope {
    fn access(&self, name: &str) -> Access {
        let Ok(snapshot) = self.settings.load_cached() else {
            return Access::Unavailable;
        };
        let Some(extension) = discover(&snapshot.settings)
            .into_iter()
            .find(|extension| extension.name == name)
            .filter(may_launch)
        else {
            return Access::Unavailable;
        };
        if self.agents_from_settings
            && snapshot.settings.agents.permissions != quip_types::AgentPermissions::FULL
        {
            return Access::Restricted;
        }
        Access::Allowed(extension)
    }

    fn current(&self, name: &str) -> Option<DiscoveredExtension> {
        match self.access(name) {
            Access::Allowed(extension) => Some(extension),
            Access::Restricted | Access::Unavailable => None,
        }
    }

    fn permitted(&self, extension: &DiscoveredExtension) -> bool {
        self.current(&extension.name).as_ref() == Some(extension)
    }

    fn slot(&self, name: &str) -> Arc<Slot> {
        self.chat
            .slots
            .lock()
            .expect("extension slots lock")
            .entry(name.to_owned())
            .or_default()
            .clone()
    }

    fn existing_slot(&self, name: &str) -> Option<Arc<Slot>> {
        self.chat
            .slots
            .lock()
            .expect("extension slots lock")
            .get(name)
            .cloned()
    }

    /// The placement a process started now gets: a turn's own, or else the
    /// running turn's, so no request outside a turn replaces its process.
    fn placement(&self) -> Arc<Placement> {
        if self.turn {
            return self.placement.clone();
        }
        self.pins
            .newest(self.session)
            .unwrap_or_else(|| self.placement.clone())
    }

    fn record(
        &self,
        extension: &DiscoveredExtension,
        running: bool,
        error: Option<String>,
        description: Option<&Description>,
    ) {
        let mut health = self.chat.health.lock().expect("extension health lock");
        let previous = health
            .get(&extension.name)
            .filter(|health| health.settings == extension.settings)
            .and_then(|health| health.description.clone());
        health.insert(
            extension.name.clone(),
            Health {
                settings: extension.settings.clone(),
                running,
                error: error.map(|error| {
                    if self.ephemeral {
                        "ephemeral extension request failed".into()
                    } else {
                        error
                    }
                }),
                description: description.map(Summary::new).or(previous),
                observed: Instant::now(),
            },
        );
    }

    /// Model requests skip an extension that recently failed to start, so a
    /// broken executable cannot add its startup timeout to every request.
    /// User commands still retry immediately.
    fn backing_off(&self, extension: &DiscoveredExtension) -> bool {
        self.chat
            .health
            .lock()
            .expect("extension health lock")
            .get(&extension.name)
            .is_some_and(|health| {
                health.settings == extension.settings
                    && !health.running
                    && health.error.is_some()
                    && health.observed.elapsed() < STARTUP_BACKOFF
            })
    }

    /// Waits for the slot, then opens or replaces its session and starts it.
    async fn open<'a>(
        &self,
        slot: &'a Slot,
        extension: &DiscoveredExtension,
        cancellation: &Cancellation,
    ) -> std::result::Result<Guard<'a>, String> {
        let open = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err("extension startup was cancelled".into()),
            open = slot.open.lock() => open,
        };
        self.start(slot, open, extension, cancellation).await
    }

    /// Opens or replaces the session in a locked slot and starts its process.
    async fn start<'a>(
        &self,
        slot: &'a Slot,
        mut open: Guard<'a>,
        extension: &DiscoveredExtension,
        cancellation: &Cancellation,
    ) -> std::result::Result<Guard<'a>, String> {
        let placement = self.placement();
        let replace = open.as_ref().is_some_and(|entry| {
            entry.extension != *extension || !entry.placement.launches_like(&placement)
        });
        if replace && let Some(mut previous) = open.take() {
            slot.clear();
            previous.session.shutdown().await;
        }
        if open.is_none() {
            let admission = self
                .admission
                .clone()
                .try_acquire_owned()
                .map_err(|_| "extension process limit reached".to_owned())?;
            let launch = placement.launch(&extension.settings);
            let session = ExtensionSession::new(extension.name.clone(), launch)
                .map_err(|error| error.to_string())?;
            slot.clear();
            *open = Some(Open {
                extension: extension.clone(),
                placement,
                session,
                last_used: Instant::now(),
                _admission: admission,
            });
        }
        let entry = open.as_mut().expect("extension session");
        entry.last_used = Instant::now();
        match entry.session.start(cancellation).await {
            Ok(description) => {
                let description = description.clone();
                slot.describe(extension, &description);
                self.record(extension, true, None, Some(&description));
                Ok(open)
            }
            Err(error) => {
                let message = error.to_string();
                slot.clear();
                self.record(extension, false, Some(message.clone()), None);
                Err(message)
            }
        }
    }

    /// Advertises each launchable extension's tools. A process that is busy
    /// with a command keeps the tools its last start negotiated; the request
    /// does not wait for it.
    async fn definitions(
        &self,
        lease: RunLease,
        cancellation: &Cancellation,
    ) -> Vec<ToolDefinition> {
        let mut definitions = Vec::new();
        for extension in load(&self.settings).unwrap_or_default() {
            if cancellation.is_cancelled() {
                break;
            }
            if !may_launch(&extension)
                || !self.permitted(&extension)
                || self.backing_off(&extension)
            {
                continue;
            }
            let slot = self.slot(&extension.name);
            if let Ok(open) = slot.open.try_lock()
                && self
                    .start(&slot, open, &extension, cancellation)
                    .await
                    .is_err()
            {
                continue;
            }
            definitions.extend(slot.advertise(&extension, lease));
        }
        definitions
    }

    async fn call(
        &self,
        lease: RunLease,
        name: &str,
        arguments: &Value,
        cancellation: &Cancellation,
    ) -> std::result::Result<ToolResult, ToolError> {
        let Some((extension_name, _)) = split_tool_name(name) else {
            return refusal("Unknown extension tool.");
        };
        let Some(extension) = self.current(extension_name) else {
            return refusal("Extension is disabled in global settings.");
        };
        let Some(slot) = self.existing_slot(extension_name) else {
            return refusal(NOT_ADVERTISED);
        };
        let mut open = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return refusal("Extension request was cancelled before dispatch."),
            open = slot.open.lock() => open,
        };
        let Some(entry) = open
            .as_ref()
            .filter(|entry| entry.extension == extension && slot.advertised_to(lease, &extension))
        else {
            return refusal(NOT_ADVERTISED);
        };
        // A process started with another placement, such as one a command
        // held while this turn listed its tools, starts again with this
        // turn's before the call reaches it. The settings may have changed
        // while the call waited for the slot, so access is checked again
        // before anything starts.
        if !entry.placement.launches_like(&self.placement()) {
            if !self.permitted(&extension) {
                return refusal(ACCESS_CHANGED);
            }
            open = match self.start(&slot, open, &extension, cancellation).await {
                Ok(open) => open,
                Err(error) => return refusal(error),
            };
            if !slot
                .advertise(&extension, lease)
                .iter()
                .any(|tool| tool.name == name)
            {
                return refusal(NOT_ADVERTISED);
            }
        }
        let entry = open.as_mut().expect("advertised extension session");
        entry.last_used = Instant::now();
        let result = entry
            .session
            .call_tool(name, arguments, cancellation, || self.permitted(&extension))
            .await;
        entry.last_used = Instant::now();
        let running = entry.session.is_running();
        let description = entry.session.description().cloned();
        drop(open);
        let message = result.as_ref().err().map(ToString::to_string);
        self.record(&extension, running, message, description.as_ref());
        match result {
            Ok(result) => Ok(result),
            Err(error) if error.effect_uncertain() => Err(ToolError::Uncertain(error.to_string())),
            Err(ExtensionHostError::Disabled) => refusal(ACCESS_CHANGED),
            Err(error) => refusal(error.to_string()),
        }
    }

    /// Lists each launchable extension's commands, starting processes as
    /// needed. A process that is busy answers from its last start. `reload`
    /// first restarts idle processes, unless a turn is running in this chat.
    /// Names that collide with an earlier extension (in name order) are
    /// skipped.
    pub(crate) async fn list_commands(
        &self,
        reload: bool,
        cancellation: &Cancellation,
    ) -> ExtensionCommandList {
        let mut list = ExtensionCommandList::default();
        let mut taken = BTreeSet::new();
        let extensions = match load(&self.settings) {
            Ok(extensions) => extensions,
            Err(error) => {
                list.diagnostics.push(error.to_string());
                return list;
            }
        };
        let turn_running = self.chat.turns.load(Ordering::Acquire) > 0;
        let mut restart = reload;
        if reload && turn_running && extensions.iter().any(may_launch) {
            restart = false;
            list.diagnostics.push(
                "Extensions were not restarted because a turn is running. Run /reload again after it finishes."
                    .into(),
            );
        }
        for extension in extensions {
            if !may_launch(&extension) {
                continue;
            }
            let extension = match self.access(&extension.name) {
                Access::Allowed(current) if current == extension => current,
                Access::Allowed(_) | Access::Unavailable => continue,
                Access::Restricted => {
                    list.diagnostics
                        .push(format!("Extension {}: {RESTRICTED}", extension.name));
                    continue;
                }
            };
            let slot = self.slot(&extension.name);
            let started = match slot.open.try_lock() {
                Ok(mut open) => {
                    if restart && let Some(mut previous) = open.take() {
                        slot.clear();
                        previous.session.shutdown().await;
                    }
                    self.start(&slot, open, &extension, cancellation)
                        .await
                        .map(drop)
                }
                Err(_) => {
                    if restart {
                        list.diagnostics.push(format!(
                            "Extension {} is busy and was not restarted.",
                            extension.name
                        ));
                    }
                    match slot.cached(&extension) {
                        Some(_) => Ok(()),
                        None => self.open(&slot, &extension, cancellation).await.map(drop),
                    }
                }
            };
            if let Err(error) = started {
                list.diagnostics
                    .push(format!("Extension {}: {error}", extension.name));
                continue;
            }
            let Some(description) = slot.cached(&extension) else {
                continue;
            };
            for command in &description.manifest.commands {
                if !taken.insert(command.name.clone()) {
                    list.diagnostics.push(format!(
                        "Extension command '/{}' from {} conflicts with another command. Skipping it.",
                        command.name, extension.name
                    ));
                    continue;
                }
                list.commands.push(ExtensionCommandInfo {
                    extension: extension.name.clone(),
                    name: command.name.clone(),
                    description: command.description.clone(),
                    argument_hint: command.argument_hint.clone(),
                });
            }
        }
        list
    }

    pub(crate) async fn run_command(
        &self,
        extension_name: &str,
        command: &str,
        arguments: &str,
        cancellation: &Cancellation,
    ) -> ExtensionCommandOutcome {
        let mut outcome = ExtensionCommandOutcome {
            extension: extension_name.to_owned(),
            command: command.to_owned(),
            output: String::new(),
            is_error: false,
            panel: None,
            failure: None,
        };
        let extension = match self.access(extension_name) {
            Access::Allowed(extension) => extension,
            Access::Restricted => {
                outcome.failure = Some(RESTRICTED.into());
                return outcome;
            }
            Access::Unavailable => {
                outcome.failure = Some("extension is disabled or not configured".into());
                return outcome;
            }
        };
        let slot = self.slot(extension_name);
        let mut open = match self.open(&slot, &extension, cancellation).await {
            Ok(open) => open,
            Err(error) => {
                outcome.failure = Some(error);
                return outcome;
            }
        };
        let entry = open.as_mut().expect("started extension");
        entry.last_used = Instant::now();
        let result = entry
            .session
            .run_command(command, arguments, cancellation)
            .await;
        entry.last_used = Instant::now();
        let running = entry.session.is_running();
        let description = entry.session.description().cloned();
        drop(open);
        match result {
            Ok(reply) => {
                self.record(&extension, running, None, description.as_ref());
                outcome.output = reply.output;
                outcome.is_error = reply.is_error;
                outcome.panel = reply.panel.map(|panel| ExtensionPanel {
                    extension: extension_name.to_owned(),
                    title: description
                        .as_ref()
                        .and_then(|description| description.manifest.panel(&panel.panel))
                        .map(|spec| spec.title.clone())
                        .unwrap_or_default(),
                    name: panel.panel,
                    lines: panel.lines,
                });
            }
            Err(error) => {
                let message = error.to_string();
                self.record(
                    &extension,
                    running,
                    Some(message.clone()),
                    description.as_ref(),
                );
                outcome.failure = Some(message);
            }
        }
        outcome
    }
}

impl ExternalTools for TurnExtensions {
    fn definitions<'a>(
        &'a self,
        cancellation: &'a Cancellation,
    ) -> ExternalToolFuture<'a, Vec<ToolDefinition>> {
        Box::pin(self.scope.definitions(self.lease, cancellation))
    }

    fn call<'a>(
        &'a self,
        name: &'a str,
        arguments: &'a Value,
        _context: &'a ToolContext,
        cancellation: &'a Cancellation,
    ) -> ExternalToolFuture<'a, std::result::Result<ToolResult, ToolError>> {
        Box::pin(self.scope.call(self.lease, name, arguments, cancellation))
    }
}

fn refusal(message: impl Into<String>) -> std::result::Result<ToolResult, ToolError> {
    let mut result = ToolResult::text(message);
    result.is_error = true;
    Ok(result)
}

#[cfg(test)]
mod tests;
