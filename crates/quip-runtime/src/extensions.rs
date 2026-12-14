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
//!
//! A chat's folder can hold extensions too, executables in
//! `.quip/extensions/`. One starts only while a trust decision admits that
//! exact file, and then takes the place of a global extension of the same
//! name in that chat. Each model request, listing and command scans the
//! folder again, and each start, call and check before dispatch evaluates
//! that scan against the saved decisions as they are then, so a revocation
//! or an edited executable reaches the chat's next request. A start also
//! checks the executable against the decision once more.

use crate::{
    Result, RuntimeError, Settings, SettingsError, SettingsStore,
    ephemeral::EphemeralChat,
    settings::{AgentsRead, ExtensionSettings, ExtensionsSettings},
    trust::{
        Evaluation, GrantCell, ProjectLaunch, ProjectScan, ProjectTrust, ResourceKind,
        TrustContext, TurnScan, extension_file_error, launch_extension_path,
    },
};
use quip_agent::executor::{
    Cause, ExternalToolFuture, ExternalTools, permission_refusal, settings_unreadable,
};
use quip_tools::{
    ToolError, ToolResult,
    extension::split_tool_name,
    native::{
        Cancellation, ToolContext,
        extension::{Description, ExtensionHostError, ExtensionLaunch, ExtensionSession},
        launch_check::LaunchFile,
    },
};
use quip_types::{
    AgentCapability, ExtensionCommandInfo, ExtensionCommandList, ExtensionCommandOutcome,
    ExtensionPanel, ExtensionStatus, LaunchExtensions, ProjectResourceKind, ResourceSource,
    ResourceTrustState, RunLease, SessionId, ToolDefinition,
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, hash_map::Entry},
    ffi::OsString,
    hash::{DefaultHasher, Hash, Hasher},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as SyncMutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, MutexGuard, Notify, OwnedSemaphorePermit, Semaphore},
    task::{JoinHandle, JoinSet},
};

pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_OPEN_PROCESSES: usize = 64;
const MAX_TRACKED_CHATS: usize = 128;
const MAX_COMMAND_TASKS: usize = 32;
const STARTUP_BACKOFF: Duration = Duration::from_secs(30);
const TOO_MANY_CHATS: &str = "too many chats are using extensions; retry shortly";
/// Why a command of a project extension that no decision admits fails.
const NOT_TRUSTED: &str = "project extension is ignored until trusted (/trust)";

/// Where an extension definition came from.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ExtensionSource {
    /// `[extensions.NAME]` in the user's global settings file.
    GlobalSettings,
    /// An executable in a chat folder's `.quip/extensions/` that a trust
    /// decision admits.
    Project(Box<ProjectSource>),
}

/// A project extension as a decision admitted it. Two are the same while
/// their folder, entry digest and executable path are: the digest binds the
/// executable's size and content, which a touch, a new link or a rewrite
/// with the same bytes leave as they were, so such a change keeps the
/// running process and its tools.
#[derive(Clone, Debug)]
pub(crate) struct ProjectSource {
    /// The canonical folder that defines it.
    pub root: String,
    pub entry_digest: String,
    /// The executable at its canonical path, as the chat's scan found it,
    /// which each start checks the file against. A file whose status
    /// changed since is read again, and starts while it holds the same bytes.
    pub executable: LaunchFile,
}

impl ProjectSource {
    fn key(&self) -> (&str, &str, &Path) {
        (&self.root, &self.entry_digest, &self.executable.path)
    }
}

impl PartialEq for ProjectSource {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for ProjectSource {}

impl Hash for ProjectSource {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key().hash(state);
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct DiscoveredExtension {
    pub name: String,
    pub source: ExtensionSource,
    /// A project extension's are its executable with no arguments and the
    /// default timeout.
    pub settings: ExtensionSettings,
}

/// Every extension definition in the global settings, in name order.
pub(crate) fn discover(extensions: &ExtensionsSettings) -> Vec<DiscoveredExtension> {
    extensions
        .iter()
        .map(|(name, settings)| DiscoveredExtension {
            name: name.clone(),
            source: ExtensionSource::GlobalSettings,
            settings: settings.clone(),
        })
        .collect()
}

/// The project extensions that `evaluation` of `scan` admits, in name order.
pub(crate) fn admitted(scan: &ProjectScan, evaluation: &Evaluation) -> Vec<DiscoveredExtension> {
    evaluation
        .entries
        .iter()
        .filter(|entry| entry.info.admitted)
        .filter_map(|entry| {
            let found = scan.entry(&entry.info.id)?;
            let resolved = found.resolved()?;
            let ProjectLaunch::Extension(named) = &resolved.launch else {
                return None;
            };
            // The process starts from the file's canonical path, so a
            // symlink in `.quip/extensions/` cannot be pointed at another
            // file between the check and the start.
            let executable = LaunchFile {
                path: named.identity.path.clone(),
                identity: named.identity.clone(),
            };
            Some(DiscoveredExtension {
                name: found.name.clone(),
                settings: ExtensionSettings::new(executable.path.clone()),
                source: ExtensionSource::Project(Box::new(ProjectSource {
                    root: evaluation.root.clone(),
                    entry_digest: resolved.entry_digest.clone(),
                    executable,
                })),
            })
        })
        .collect()
}

/// The extensions a chat sees, at most one of each name, in name order: the
/// global ones, and the admitted project ones, each in place of a global
/// extension of the same name.
pub(crate) fn visible(
    global: Vec<DiscoveredExtension>,
    project: Vec<DiscoveredExtension>,
) -> Vec<DiscoveredExtension> {
    let mut by_name: BTreeMap<_, _> = global
        .into_iter()
        .map(|extension| (extension.name.clone(), extension))
        .collect();
    by_name.extend(
        project
            .into_iter()
            .map(|extension| (extension.name.clone(), extension)),
    );
    by_name.into_values().collect()
}

/// Project approval cannot override a disabled global definition via a
/// different spelling, symlink or hard link. Check the files again whenever
/// we read the policy, including before dispatch to a running process.
fn filter_disabled(
    launch: &LaunchExtensions,
    global: Option<&[DiscoveredExtension]>,
    project: &mut Vec<DiscoveredExtension>,
) {
    if project.is_empty() {
        return;
    }
    // A missing file is a valid empty table. A failed first read gives us
    // no policy against which to check explicit files.
    let Some(global) = global else {
        if !launch.paths.is_empty() {
            project.clear();
        }
        return;
    };
    let disabled: Vec<_> = global
        .iter()
        .filter(|configured| !configured.settings.enabled)
        .collect();
    if disabled.is_empty() {
        return;
    }
    let disabled_files: BTreeSet<_> = disabled
        .iter()
        .filter_map(|configured| std::fs::metadata(&configured.settings.command).ok())
        .map(|file| (file.dev(), file.ino()))
        .collect();
    project.retain(|extension| {
        let path = launch_extension_path(launch, &extension.name);
        let ExtensionSource::Project(source) = &extension.source else {
            return false;
        };
        let file = &source.executable.identity;
        // An editor can replace the executable with identical bytes and a
        // different inode while the process is running.
        !disabled_files.contains(&(file.dev, file.ino))
            && !std::fs::metadata(&file.path)
                .is_ok_and(|live| disabled_files.contains(&(live.dev(), live.ino())))
            && !disabled.iter().any(|configured| {
                path.is_some_and(|path| {
                    configured.name == extension.name || configured.settings.command == path
                }) || configured.settings.command == file.path
            })
    });
}

/// An unapproved or disabled explicit file also hides its global namesake.
pub(crate) fn selected(
    launch: &LaunchExtensions,
    global: Option<Vec<DiscoveredExtension>>,
    mut project: Vec<DiscoveredExtension>,
) -> Vec<DiscoveredExtension> {
    filter_disabled(launch, global.as_deref(), &mut project);
    let mut global = global.unwrap_or_default();
    global.retain(|extension| {
        !launch.no_extensions && launch_extension_path(launch, &extension.name).is_none()
    });
    visible(global, project)
}

/// The single decision whether a discovered extension may start a process.
/// A global definition is explicit user configuration, so its `enabled` flag
/// decides. A project extension is discovered only while a trust decision
/// admits it, and every start, call and listing discovers it again.
pub(crate) fn may_launch(extension: &DiscoveredExtension) -> bool {
    match extension.source {
        ExtensionSource::GlobalSettings => extension.settings.enabled,
        ExtensionSource::Project(_) => true,
    }
}

/// Whether the agent permissions in `settings` keep every extension from
/// running. They decide only for a daemon that reads its agent settings from
/// the file, and are read at each check, so a change applies at the next one.
pub(crate) fn restricted(settings: &Settings, agents_from_settings: bool) -> bool {
    agents_from_settings && settings.agents.permissions != quip_types::AgentPermissions::FULL
}

/// Reads only `[extensions]`, so a problem elsewhere in the file leaves
/// them as they are. While `[extensions]` cannot be read, those last read
/// stay in force.
fn load(settings: &SettingsStore) -> std::result::Result<Vec<DiscoveredExtension>, SettingsError> {
    settings
        .load_extensions()
        .map(|extensions| discover(&extensions))
}

/// Whether the agent permissions allow extension tools and commands, which
/// need full access. `Err` names the keys of agent tables that cannot be
/// read.
fn allowed(settings: &SettingsStore) -> std::result::Result<bool, String> {
    match settings.load_agents() {
        AgentsRead::Ready { tables, .. } => {
            Ok(tables.agents.permissions == quip_types::AgentPermissions::FULL)
        }
        AgentsRead::Missing => Ok(true),
        AgentsRead::Held(keys) => Err(keys),
    }
}

/// Whether the agent permissions in force allow extension tools, for
/// offering them. Settings that cannot be read leave those last in force,
/// so they neither offer nor withdraw a tool; a call refuses on its own.
fn allowed_in_force(settings: &SettingsStore) -> bool {
    settings
        .agents_in_force()
        .is_ok_and(|tables| tables.agents.permissions == quip_types::AgentPermissions::FULL)
}

/// Chats that have started or listed an extension, shared with their turns'
/// adapters. A chat with no extension that may start has no entry, so the
/// daemon's reap tick stays off.
type Chats = Arc<SyncMutex<HashMap<ChatKey, Arc<Chat>>>>;

/// Independent selections in two terminals may advertise different
/// definitions under one name. Only equal selections share processes,
/// health and the scan used for reaping. Keep the same global limit.
type ChatKey = (SessionId, LaunchExtensions);

pub(crate) struct Extensions {
    settings: SettingsStore,
    agents_from_settings: bool,
    /// Decides which project extensions chats may start.
    trust: Arc<ProjectTrust>,
    chats: Chats,
    /// Notified when a turn adds a chat, so the daemon starts its reap tick.
    added: Arc<Notify>,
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
    /// The latest scan of the chat's folder, which status and reaping
    /// evaluate against the saved decisions.
    scanned: SyncMutex<Option<Arc<Scanned>>>,
    /// Turns holding this chat's tool adapter. Their processes stay open.
    turns: AtomicUsize,
}

impl Chat {
    fn scanned(&self) -> Option<Arc<Scanned>> {
        self.scanned.lock().expect("extension scan lock").clone()
    }

    /// Reap disabled explicit aliases even while a turn is running.
    fn admitted(
        &self,
        trust: &ProjectTrust,
        global: &[DiscoveredExtension],
    ) -> Vec<DiscoveredExtension> {
        let Some(scanned) = self.scanned() else {
            return Vec::new();
        };
        let mut project = scanned.admitted(trust);
        filter_disabled(&scanned.context.extensions, Some(global), &mut project);
        project
    }
}

/// A scan of the folder a chat's processes start in, with what it was
/// scanned with.
struct Scanned {
    context: TrustContext,
    scan: Arc<ProjectScan>,
}

impl Scanned {
    /// The project extensions a decision admits from this scan now. It reads
    /// the saved decisions only when their file changed, and never hashes.
    fn admitted(&self, trust: &ProjectTrust) -> Vec<DiscoveredExtension> {
        admitted(&self.scan, &trust.evaluate_scan(&self.context, &self.scan))
    }

    /// Whether the scan found a project extension named `name`, admitted or
    /// not.
    fn defines(&self, name: &str) -> bool {
        self.scan
            .entries
            .iter()
            .any(|entry| entry.kind == ResourceKind::Extension && entry.name == name)
    }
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
    fn new(cwd: &Path, environment: &[(OsString, OsString)]) -> Arc<Self> {
        Arc::new(Self {
            cwd: cwd.to_path_buf(),
            environment: environment.to_vec(),
        })
    }

    /// A process's launch with this placement; `PWD` names the directory.
    fn launch(&self, extension: &DiscoveredExtension) -> ExtensionLaunch {
        let settings = &extension.settings;
        let mut environment: Vec<_> = without_pwd(&self.environment).cloned().collect();
        environment.push((OsString::from("PWD"), self.cwd.clone().into_os_string()));
        ExtensionLaunch {
            executable: settings.command.clone(),
            args: settings.args.iter().map(OsString::from).collect(),
            cwd: self.cwd.clone(),
            environment,
            call_timeout: settings.timeout(),
            verify: match &extension.source {
                // Enabling a global definition approves it, whatever the
                // executable holds.
                ExtensionSource::GlobalSettings => Vec::new(),
                // A project executable starts only while it is the file the
                // decision covers.
                ExtensionSource::Project(project) => vec![project.executable.clone()],
            },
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

    /// Whether the run saw the tools of a project extension here.
    fn advertised_project_to(&self, lease: RunLease) -> bool {
        let shared = self.shared();
        shared.lease == Some(lease)
            && shared
                .extension
                .as_ref()
                .is_some_and(|extension| matches!(extension.source, ExtensionSource::Project(_)))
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
    /// The definition the status describes.
    extension: DiscoveredExtension,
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
    launch: LaunchExtensions,
    ephemeral: bool,
    settings: SettingsStore,
    agents_from_settings: bool,
    trust: Arc<ProjectTrust>,
    /// An ephemeral chat's trust grant, which lives with the chat.
    grant: Option<GrantCell>,
    /// This scope's latest scan of the folder its processes start in, which
    /// decides the project extensions it sees. `None` before its first scan
    /// and after one that failed: a folder that cannot be scanned admits
    /// nothing.
    scanned: Arc<SyncMutex<Option<Arc<Scanned>>>>,
    chats: Chats,
    /// Private processes and pinned placements belong to one lifetime.
    session: SessionId,
    /// Baselines are registered under the journal's public ID.
    trust_session: SessionId,
    /// This chat's entry, added the first time it needs a process.
    chat: Arc<OnceLock<Arc<Chat>>>,
    added: Arc<Notify>,
    pins: Pins,
    placement: Arc<Placement>,
    /// A turn's own scope starts processes with its own placement. Any other
    /// scope uses the placement of the chat's running turn while one runs.
    own_placement: bool,
    admission: Arc<Semaphore>,
}

/// Whether a chat may use a configured extension right now.
enum Access {
    Allowed(DiscoveredExtension),
    /// Enabled, but the agent permissions in settings are not full.
    Restricted,
    /// The agent permissions cannot be read for these keys.
    Held(String),
    Unavailable,
}

const RESTRICTED: &str = "extensions require full agent permissions in settings";
const NOT_ADVERTISED: &str = "Extension tool was not advertised for this run.";
const ACCESS_CHANGED: &str = "Extension configuration changed or access was disabled.";
/// Why a command fails whose extension changed while it waited for the
/// process, such as one a global extension of its name replaced.
const COMMAND_CHANGED: &str = "extension configuration changed while the command waited";

/// Why a request got no started process.
enum StartError {
    /// The chat may no longer use the extension the request was admitted
    /// for: a decision was revoked, its settings or executable changed, or
    /// the agent permissions narrowed while the request waited.
    Changed,
    /// The process could not start, for this reason.
    Failed(String),
}

struct TurnExtensions {
    scope: ChatScope,
    lease: RunLease,
    /// The chat this turn counts in, once the scope has one.
    turn: OnceLock<Arc<Chat>>,
}

impl TurnExtensions {
    /// Pins the chat's processes to this turn's placement until it drops,
    /// whether or not the chat has an entry in the chat table yet.
    fn new(mut scope: ChatScope, lease: RunLease) -> Self {
        scope.own_placement = true;
        scope.pins.pin(scope.session, scope.placement.clone());
        let turn = Self {
            scope,
            lease,
            turn: OnceLock::new(),
        };
        turn.count();
        turn
    }

    /// Counts this turn in its chat, so the chat's processes stay open while
    /// it runs.
    fn count(&self) {
        if let Some(chat) = self.scope.chat.get() {
            self.turn.get_or_init(|| {
                chat.turns.fetch_add(1, Ordering::AcqRel);
                chat.clone()
            });
        }
    }
}

impl Drop for TurnExtensions {
    fn drop(&mut self) {
        if let Some(chat) = self.turn.get() {
            chat.turns.fetch_sub(1, Ordering::AcqRel);
        }
        self.scope
            .pins
            .unpin(self.scope.session, &self.scope.placement);
    }
}

impl Extensions {
    /// `settings` are the daemon's settings readers. `added` is notified
    /// each time a turn adds a chat to the table. `trust` decides which
    /// project extensions chats may start.
    pub(crate) fn new(
        settings: SettingsStore,
        agents_from_settings: bool,
        added: Arc<Notify>,
        trust: Arc<ProjectTrust>,
    ) -> Self {
        Self {
            settings,
            agents_from_settings,
            trust,
            chats: Chats::default(),
            added,
            pins: Pins::default(),
            admission: Arc::new(Semaphore::new(MAX_OPEN_PROCESSES)),
            cleanup: None,
            commands: JoinSet::new(),
            cancellations: HashMap::new(),
        }
    }

    /// Whether an extension in the global settings may start a process.
    pub(crate) fn any_launchable(&self) -> bool {
        load(&self.settings).is_ok_and(|extensions| extensions.iter().any(may_launch))
    }

    /// A scope for the chat's commands. Processes start in `cwd` with
    /// `environment`, the chat's snapshot, unless a turn of the chat is
    /// running when they start. In that case they use the turn's placement.
    /// The scope adds the chat to the table once it needs a process, which
    /// fails while the table is full.
    pub(crate) fn scope(
        &mut self,
        session: SessionId,
        cwd: &Path,
        environment: &[(OsString, OsString)],
        private: Option<&EphemeralChat>,
    ) -> ChatScope {
        self.scope_at(session, Placement::new(cwd, environment), private)
    }

    /// A scope with the placement of the chat's newest running turn, which
    /// needs no read of the chat's current binding. `None` when no turn of
    /// the chat is running.
    pub(crate) fn running_turn_scope(
        &mut self,
        session: SessionId,
        private: Option<&EphemeralChat>,
    ) -> Option<ChatScope> {
        let key = private.map_or(session, |chat| chat.lifetime);
        let placement = self.pins.newest(key)?;
        Some(self.scope_at(session, placement, private))
    }

    fn scope_at(
        &mut self,
        session: SessionId,
        placement: Arc<Placement>,
        private: Option<&EphemeralChat>,
    ) -> ChatScope {
        // A full table first frees the entries of idle chats, so the scope
        // can add its chat if it needs a process.
        let full = self.chats().len() >= MAX_TRACKED_CHATS;
        if full {
            self.reap();
        }
        self.chat_scope(session, placement, private)
    }

    /// A root chat's adapter for one turn. It has no tools while no extension
    /// may launch, and adds the chat to the table only when one may.
    pub(crate) fn for_turn(
        &self,
        launch: LaunchExtensions,
        session: SessionId,
        lease: RunLease,
        cwd: &Path,
        environment: &[(OsString, OsString)],
        private: Option<&EphemeralChat>,
    ) -> Arc<dyn ExternalTools> {
        let scope = self
            .chat_scope(session, Placement::new(cwd, environment), private)
            .with_launch(launch);
        Arc::new(TurnExtensions::new(scope, lease))
    }

    fn chat_scope(
        &self,
        session: SessionId,
        placement: Arc<Placement>,
        private: Option<&EphemeralChat>,
    ) -> ChatScope {
        ChatScope {
            launch: Default::default(),
            ephemeral: private.is_some(),
            settings: self.settings.clone(),
            agents_from_settings: self.agents_from_settings,
            trust: self.trust.clone(),
            grant: private.map(|chat| chat.trust_grant.clone()),
            scanned: Arc::default(),
            chats: self.chats.clone(),
            session: private.map_or(session, |chat| chat.lifetime),
            trust_session: session,
            chat: Arc::default(),
            added: self.added.clone(),
            pins: self.pins.clone(),
            placement,
            own_placement: false,
            admission: self.admission.clone(),
        }
    }

    fn chats(&self) -> std::sync::MutexGuard<'_, HashMap<ChatKey, Arc<Chat>>> {
        self.chats.lock().expect("extension chats lock")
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
        !self.chats().is_empty()
    }

    /// Each extension as the file has it now: one that cannot be read is an
    /// error that names its key, though turns keep the extensions last read.
    /// A row for each project extension that the latest scan of a chat in
    /// the table found follows the global ones.
    pub(crate) fn status(&self) -> Result<Vec<ExtensionStatus>> {
        let extensions = self
            .settings
            .read_extensions()
            .map(|extensions| discover(&extensions))
            .map_err(|error| RuntimeError::State(error.to_string()))?;
        let mut statuses = Vec::with_capacity(extensions.len());
        for extension in &extensions {
            let mut status = ExtensionStatus {
                enabled: may_launch(extension),
                name: extension.name.clone(),
                running_sessions: 0,
                identity: None,
                tools: Vec::new(),
                commands: Vec::new(),
                panels: Vec::new(),
                last_error: None,
                source: ResourceSource::Global,
                project_root: None,
            };
            let mut latest: Option<(Instant, Health)> = None;
            for chat in self.chats().values() {
                let health = chat.health.lock().expect("extension health lock");
                let Some(health) = health
                    .get(&extension.name)
                    .filter(|health| &health.extension == extension)
                else {
                    continue;
                };
                status.running_sessions += u32::from(health.running && status.enabled);
                if latest.as_ref().is_none_or(|(at, _)| *at < health.observed) {
                    latest = Some((health.observed, health.clone()));
                }
            }
            if let Some((_, health)) = latest {
                apply_health(&mut status, health);
            }
            statuses.push(status);
        }
        statuses.extend(self.project_status(&extensions));
        Ok(statuses)
    }

    /// A row for each project extension that the latest scan of a chat in
    /// the table found, by folder and name: enabled while a decision admits
    /// it for one of those chats, and with the reason an invalid one never
    /// starts as its error until a process reports one.
    fn project_status(&self, global: &[DiscoveredExtension]) -> Vec<ExtensionStatus> {
        let chats: Vec<_> = self.chats().values().cloned().collect();
        let mut rows = BTreeMap::<(String, String), (ExtensionStatus, Option<Instant>)>::new();
        for chat in chats {
            let Some(scanned) = chat.scanned() else {
                continue;
            };
            let evaluation = self.trust.evaluate_scan(&scanned.context, &scanned.scan);
            let mut project = admitted(&scanned.scan, &evaluation);
            filter_disabled(&scanned.context.extensions, Some(global), &mut project);
            let health = chat.health.lock().expect("extension health lock");
            for entry in &evaluation.entries {
                let info = &entry.info;
                if info.kind != ProjectResourceKind::Extension {
                    continue;
                }
                let (row, latest) = rows
                    .entry((evaluation.root.clone(), info.name.clone()))
                    .or_insert_with(|| {
                        (
                            ExtensionStatus {
                                name: info.name.clone(),
                                enabled: false,
                                running_sessions: 0,
                                identity: None,
                                tools: Vec::new(),
                                commands: Vec::new(),
                                panels: Vec::new(),
                                last_error: None,
                                source: ResourceSource::Project,
                                project_root: Some(evaluation.root.clone()),
                            },
                            None,
                        )
                    });
                let enabled = project.iter().any(|extension| extension.name == info.name);
                row.enabled |= enabled;
                if let ResourceTrustState::Invalid { reason } = &info.state
                    && latest.is_none()
                {
                    row.last_error = Some(reason.clone());
                }
                let Some(status) = health.get(&info.name).filter(|status| {
                    matches!(&status.extension.source,
                        ExtensionSource::Project(project) if project.root == evaluation.root)
                }) else {
                    continue;
                };
                row.running_sessions += u32::from(status.running && enabled);
                if latest.is_none_or(|at| at < status.observed) {
                    *latest = Some(status.observed);
                    apply_health(row, status.clone());
                }
            }
        }
        rows.into_values().map(|(row, _)| row).collect()
    }

    /// Stops idle, changed, disabled, or exited processes, and project
    /// processes that the chat's latest scan and the saved decisions no
    /// longer admit. Processes in a chat with a running turn stay open until
    /// the turn ends unless their extension changed, and a process that is
    /// answering a request is checked again later.
    pub(crate) fn reap(&mut self) {
        if self
            .cleanup
            .as_ref()
            .is_some_and(|task| !task.is_finished())
        {
            return;
        }
        // Processes stay as they are while `[extensions]` cannot be read.
        let Ok(global) = load(&self.settings) else {
            return;
        };
        // Each chat's extensions now, evaluated before the table is locked.
        let tracked: Vec<_> = self
            .chats()
            .iter()
            .map(|(session, chat)| (session.clone(), chat.clone()))
            .collect();
        let visible: HashMap<ChatKey, BTreeMap<String, DiscoveredExtension>> = tracked
            .into_iter()
            .map(|(session, chat)| {
                let visible = visible(global.clone(), chat.admitted(&self.trust, &global));
                let by_name = visible
                    .into_iter()
                    .map(|extension| (extension.name.clone(), extension))
                    .collect();
                (session, by_name)
            })
            .collect();
        let mut closed = Vec::new();
        self.chats().retain(|session, chat| {
            // A chat added since is checked at the next tick.
            let Some(current) = visible.get(session) else {
                return true;
            };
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
                current.get(name) == Some(&status.extension)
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
        let chats = std::mem::take(&mut *self.chats());
        for chat in chats.into_values() {
            let slots = std::mem::take(&mut *chat.slots.lock().expect("extension slots lock"));
            for slot in slots.into_values() {
                closed.extend(slot.open.lock().await.take());
            }
        }
        shutdown_all(closed).await;
        Ok(())
    }
}

/// Gives a status row a chat's latest status for its extension: the last
/// error and what the last handshake reported.
fn apply_health(status: &mut ExtensionStatus, health: Health) {
    status.last_error = health.error;
    let summary = health.description;
    status.identity = summary.as_ref().map(|summary| summary.identity.clone());
    (status.tools, status.commands, status.panels) = summary
        .map(|summary| (summary.tools, summary.commands, summary.panels))
        .unwrap_or_default();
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
    /// This chat's entry, added to the shared table on first use. `None` while
    /// the table is full; the daemon's reap tick frees entries of idle chats.
    fn chat(&self) -> Option<&Arc<Chat>> {
        if let Some(chat) = self.chat.get() {
            return Some(chat);
        }
        let chat = {
            let mut chats = self.chats.lock().expect("extension chats lock");
            let full = chats.len() >= MAX_TRACKED_CHATS;
            match chats.entry((self.session, self.launch.clone())) {
                Entry::Occupied(entry) => entry.get().clone(),
                Entry::Vacant(_) if full => return None,
                Entry::Vacant(entry) => {
                    // A turn adds its chat from its own task, so this wakes
                    // the daemon's loop to start the reap tick.
                    self.added.notify_one();
                    entry.insert(Arc::default()).clone()
                }
            }
        };
        Some(self.chat.get_or_init(|| chat))
    }

    /// This chat's entry if it has one, without adding it. A turn's scope
    /// finds an entry an earlier turn added before its own first slot.
    fn existing_chat(&self) -> Option<Arc<Chat>> {
        match self.chat.get() {
            Some(chat) => Some(chat.clone()),
            None => self
                .chats
                .lock()
                .expect("extension chats lock")
                .get(&(self.session, self.launch.clone()))
                .cloned(),
        }
    }

    /// Scans the folder this scope's processes start in, after the chat's
    /// baseline, and keeps the scan as this scope's. It also becomes the
    /// chat's, for status and reaping, while the chat has an entry or once
    /// the scan admits a project extension, which adds the chat. False when
    /// the request was cancelled first, which keeps the last scan.
    async fn rescan(&self, cancellation: &Cancellation) -> bool {
        let placement = self.placement();
        let context = TrustContext {
            extensions: self.launch.clone(),
            session_id: self.trust_session,
            cwd: placement.cwd.clone(),
            environment: placement.environment.clone(),
            ephemeral: self.grant.clone(),
        };
        let scanned = match self.trust.scan_for_turn(&context, cancellation).await {
            TurnScan::Scanned(scan) => Some(Arc::new(Scanned { context, scan })),
            // A folder that cannot be scanned admits nothing.
            TurnScan::Failed => None,
            TurnScan::Cancelled => return false,
        };
        let admits = scanned
            .as_ref()
            .is_some_and(|scanned| !scanned.admitted(&self.trust).is_empty());
        let chat = if admits {
            self.chat().cloned()
        } else {
            self.existing_chat()
        };
        if let Some(chat) = chat {
            *chat.scanned.lock().expect("extension scan lock") = scanned.clone();
        }
        *self.scanned.lock().expect("extension scan lock") = scanned;
        true
    }

    fn scanned(&self) -> Option<Arc<Scanned>> {
        self.scanned.lock().expect("extension scan lock").clone()
    }

    /// The extensions this chat sees now: the global ones, and the project
    /// ones a decision admits from this scope's latest scan, each in place of
    /// a global extension of the same name. The decisions are read again
    /// each time, so a revocation saved elsewhere applies at the next check.
    fn extensions(&self) -> Vec<DiscoveredExtension> {
        let global = load(&self.settings).ok();
        let project = self
            .scanned()
            .map(|scanned| scanned.admitted(&self.trust))
            .unwrap_or_default();
        selected(&self.launch, global, project)
    }

    pub(crate) fn with_launch(mut self, launch: LaunchExtensions) -> Self {
        if self.launch != launch {
            self.chat = Arc::default();
            self.scanned = Arc::default();
            self.launch = launch;
        }
        self
    }

    /// Whether this scope's latest scan found a project extension named
    /// `name`, admitted or not.
    fn project_defines(&self, name: &str) -> bool {
        self.scanned().is_some_and(|scanned| scanned.defines(name))
    }

    /// The tools' revision for [`ExternalTools::revision`]: the extensions
    /// that may launch, while this chat may use them.
    fn revision(&self) -> Option<u64> {
        if self.agents_from_settings && !allowed_in_force(&self.settings) {
            return None;
        }
        let launchable: Vec<_> = self.extensions().into_iter().filter(may_launch).collect();
        if launchable.is_empty() {
            return None;
        }
        let mut hasher = DefaultHasher::new();
        launchable.hash(&mut hasher);
        Some(hasher.finish())
    }

    /// The extension `name` while it may launch.
    fn launchable(&self, name: &str) -> Option<DiscoveredExtension> {
        self.extensions()
            .into_iter()
            .find(|extension| extension.name == name)
            .filter(may_launch)
    }

    fn access(&self, name: &str) -> Access {
        let Some(extension) = self.launchable(name) else {
            return Access::Unavailable;
        };
        if self.agents_from_settings {
            match allowed(&self.settings) {
                Ok(true) => {}
                Ok(false) => return Access::Restricted,
                Err(keys) => return Access::Held(keys),
            }
        }
        Access::Allowed(extension)
    }

    /// The extension a command of `name` reaches now, or why the command
    /// fails.
    fn command_access(&self, name: &str) -> std::result::Result<DiscoveredExtension, String> {
        match self.access(name) {
            Access::Allowed(extension) => Ok(extension),
            Access::Restricted => Err(RESTRICTED.into()),
            Access::Held(keys) => Err(settings_unreadable(&keys)),
            Access::Unavailable => Err(if self.project_defines(name) {
                NOT_TRUSTED.into()
            } else {
                "extension is disabled or not configured".into()
            }),
        }
    }

    /// Whether a command admitted for `extension` may still be sent to it,
    /// or why a command sent now would fail.
    fn still_admits(&self, extension: &DiscoveredExtension) -> std::result::Result<(), String> {
        match self.command_access(&extension.name) {
            Ok(current) if current == *extension => Ok(()),
            Ok(_) => Err(COMMAND_CHANGED.into()),
            Err(failure) => Err(failure),
        }
    }

    /// The extension `name` as its tools are offered and checked during a
    /// call: settings that cannot be read leave the permissions last in
    /// force, so they neither offer nor withdraw it.
    fn current(&self, name: &str) -> Option<DiscoveredExtension> {
        self.launchable(name)
            .filter(|_| !self.agents_from_settings || allowed_in_force(&self.settings))
    }

    fn permitted(&self, extension: &DiscoveredExtension) -> bool {
        self.current(&extension.name).as_ref() == Some(extension)
    }

    /// The extension's slot, adding the chat to the table first. `None` while
    /// the table is full.
    fn slot(&self, name: &str) -> Option<Arc<Slot>> {
        Some(
            self.chat()?
                .slots
                .lock()
                .expect("extension slots lock")
                .entry(name.to_owned())
                .or_default()
                .clone(),
        )
    }

    fn existing_slot(&self, name: &str) -> Option<Arc<Slot>> {
        self.existing_chat()?
            .slots
            .lock()
            .expect("extension slots lock")
            .get(name)
            .cloned()
    }

    /// The placement a process started now gets: a turn's own, or else the
    /// running turn's, so no request outside a turn replaces its process.
    fn placement(&self) -> Arc<Placement> {
        if self.own_placement {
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
        // Only an extension with a slot is recorded, and its slot added the chat.
        let Some(chat) = self.chat.get() else {
            return;
        };
        let mut health = chat.health.lock().expect("extension health lock");
        let previous = health
            .get(&extension.name)
            .filter(|health| health.extension == *extension)
            .and_then(|health| health.description.clone());
        health.insert(
            extension.name.clone(),
            Health {
                extension: extension.clone(),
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
    /// User commands still retry immediately. The failure may have been
    /// recorded by an earlier turn.
    fn backing_off(&self, extension: &DiscoveredExtension) -> bool {
        let Some(chat) = self.existing_chat() else {
            return false;
        };
        chat.health
            .lock()
            .expect("extension health lock")
            .get(&extension.name)
            .is_some_and(|health| {
                health.extension == *extension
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
    ) -> std::result::Result<Guard<'a>, StartError> {
        let open = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                return Err(StartError::Failed("extension startup was cancelled".into()));
            }
            open = slot.open.lock() => open,
        };
        self.start(slot, open, extension, cancellation).await
    }

    /// Opens or replaces the session in a locked slot and starts its process.
    /// The chat's access to `extension` is checked first, and again once a
    /// replaced process has stopped, so a request that waited for the slot
    /// neither starts nor reaches a process the chat may no longer use.
    async fn start<'a>(
        &self,
        slot: &'a Slot,
        mut open: Guard<'a>,
        extension: &DiscoveredExtension,
        cancellation: &Cancellation,
    ) -> std::result::Result<Guard<'a>, StartError> {
        if !self.permitted(extension) {
            return Err(StartError::Changed);
        }
        let placement = self.placement();
        let replace = open.as_ref().is_some_and(|entry| {
            entry.extension != *extension || !entry.placement.launches_like(&placement)
        });
        if replace && let Some(mut previous) = open.take() {
            slot.clear();
            previous.session.shutdown().await;
            if !self.permitted(extension) {
                return Err(StartError::Changed);
            }
        }
        if open.is_none() {
            let admission = self
                .admission
                .clone()
                .try_acquire_owned()
                .map_err(|_| StartError::Failed("extension process limit reached".into()))?;
            let launch = placement.launch(extension);
            let session = ExtensionSession::new(extension.name.clone(), launch)
                .map_err(|error| StartError::Failed(error.to_string()))?;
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
                let message = match &error {
                    ExtensionHostError::LaunchCheck(reason) => {
                        format!(
                            "extension was not started: {}",
                            extension_file_error(reason)
                        )
                    }
                    _ => error.to_string(),
                };
                slot.clear();
                self.record(extension, false, Some(message.clone()), None);
                Err(StartError::Failed(message))
            }
        }
    }

    /// Advertises each launchable extension's tools, after scanning the
    /// chat's folder again. A process that is busy with a command keeps the
    /// tools its last start negotiated; the request does not wait for it.
    async fn definitions(
        &self,
        lease: RunLease,
        cancellation: &Cancellation,
    ) -> Vec<ToolDefinition> {
        let mut definitions = Vec::new();
        if !self.rescan(cancellation).await {
            return definitions;
        }
        for extension in self.extensions() {
            if cancellation.is_cancelled() {
                break;
            }
            if !may_launch(&extension)
                || !self.permitted(&extension)
                || self.backing_off(&extension)
            {
                continue;
            }
            let Some(slot) = self.slot(&extension.name) else {
                break;
            };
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
        let extension = match self.access(extension_name) {
            Access::Allowed(extension) => extension,
            Access::Held(keys) => {
                return Ok(permission_refusal(
                    name,
                    AgentCapability::FullAccess,
                    &Cause::SettingsUnreadable(keys),
                ));
            }
            Access::Restricted => {
                return Ok(permission_refusal(
                    name,
                    AgentCapability::FullAccess,
                    &Cause::Settings,
                ));
            }
            Access::Unavailable => {
                return refusal(if self.project_defines(extension_name) {
                    ACCESS_CHANGED
                } else {
                    "Extension is disabled in global settings."
                });
            }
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
            // The run was offered a project extension that no longer serves,
            // such as one a global extension of its name replaced once its
            // decision was revoked.
            return refusal(if slot.advertised_project_to(lease) {
                ACCESS_CHANGED
            } else {
                NOT_ADVERTISED
            });
        };
        // A process started with another placement, such as one a command
        // held while this turn listed its tools, starts again with this
        // turn's before the call reaches it. The start checks access again,
        // since the settings or decisions may have changed while the call
        // waited for the slot.
        if !entry.placement.launches_like(&self.placement()) {
            open = match self.start(&slot, open, &extension, cancellation).await {
                Ok(open) => open,
                Err(StartError::Changed) => return refusal(ACCESS_CHANGED),
                Err(StartError::Failed(error)) => return refusal(error),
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

    /// Lists each launchable extension's commands, after scanning the chat's
    /// folder again, and starts processes as needed. A process that is busy
    /// answers from its last start. `reload` first restarts idle processes,
    /// unless a turn is running in this chat. Names that collide with an
    /// earlier extension (in name order) are skipped. A project extension no
    /// decision admits starts nothing and lists no command.
    pub(crate) async fn list_commands(
        &self,
        reload: bool,
        cancellation: &Cancellation,
    ) -> ExtensionCommandList {
        let mut list = ExtensionCommandList::default();
        let mut taken = BTreeSet::new();
        match load(&self.settings) {
            Err(error) => list.diagnostics.push(error.to_string()),
            Ok(_) => {
                if let Err(error) = self.settings.read_extensions() {
                    list.diagnostics.push(format!(
                        "{error}. Until it is fixed, the extensions last read stay in force."
                    ));
                }
            }
        }
        if !self.rescan(cancellation).await {
            return list;
        }
        let extensions = self.extensions();
        let turn_running = self
            .existing_chat()
            .is_some_and(|chat| chat.turns.load(Ordering::Acquire) > 0);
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
                Access::Held(keys) => {
                    list.diagnostics.push(format!(
                        "Extension {}: {}",
                        extension.name,
                        settings_unreadable(&keys)
                    ));
                    continue;
                }
            };
            let Some(slot) = self.slot(&extension.name) else {
                list.diagnostics.push(TOO_MANY_CHATS.into());
                break;
            };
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
            match started {
                Ok(()) => {}
                // Access changed while the listing waited for the process,
                // so it lists what a listing started now would.
                Err(StartError::Changed) => continue,
                Err(StartError::Failed(error)) => {
                    list.diagnostics
                        .push(format!("Extension {}: {error}", extension.name));
                    continue;
                }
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
        if !self.rescan(cancellation).await {
            outcome.failure = Some("extension command was cancelled".into());
            return outcome;
        }
        let extension = match self.command_access(extension_name) {
            Ok(extension) => extension,
            Err(failure) => {
                outcome.failure = Some(failure);
                return outcome;
            }
        };
        let Some(slot) = self.slot(extension_name) else {
            outcome.failure = Some(TOO_MANY_CHATS.into());
            return outcome;
        };
        // The command may have waited for a busy process or for a start, so
        // access is checked again right before it is sent: a revocation, a
        // disabled or redefined extension or narrower permissions saved
        // meanwhile refuse it as they would a command sent now.
        let started = self.open(&slot, &extension, cancellation).await;
        let mut open = match (started, self.still_admits(&extension)) {
            (Ok(open), Ok(())) => open,
            (Err(StartError::Failed(error)), _) | (_, Err(error)) => {
                outcome.failure = Some(error);
                return outcome;
            }
            (Err(StartError::Changed), Ok(())) => {
                outcome.failure = Some(COMMAND_CHANGED.into());
                return outcome;
            }
        };
        let entry = open.as_mut().expect("started extension");
        entry.last_used = Instant::now();
        // A process that exited since it started is started again inside
        // the session, which checks access once more before the command is
        // written, so a decision revoked during that start refuses it.
        let result = entry
            .session
            .run_command(command, arguments, cancellation, || {
                self.still_admits(&extension).is_ok()
            })
            .await;
        entry.last_used = Instant::now();
        let running = entry.session.is_running();
        let description = entry.session.description().cloned();
        drop(open);
        match result {
            Err(ExtensionHostError::Disabled) => {
                let message = self
                    .still_admits(&extension)
                    .err()
                    .unwrap_or_else(|| COMMAND_CHANGED.into());
                self.record(
                    &extension,
                    running,
                    Some(message.clone()),
                    description.as_ref(),
                );
                outcome.failure = Some(message);
            }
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
        Box::pin(async move {
            let definitions = self.scope.definitions(self.lease, cancellation).await;
            self.count();
            definitions
        })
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

    fn revision(&self) -> Option<u64> {
        self.scope.revision()
    }
}

fn refusal(message: impl Into<String>) -> std::result::Result<ToolResult, ToolError> {
    let mut result = ToolResult::text(message);
    result.is_error = true;
    Ok(result)
}

#[cfg(test)]
mod tests;
