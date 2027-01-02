//! Host interface for the interactive settings editor.
//!
//! The terminal edits only the fields it displays. The host retains the
//! complete configuration and the revision used to detect concurrent edits.

pub use crate::app::is_immediate_preference;
use quip_runtime::RuntimePaths;
use quip_types::{
    AgentPermissions, AgentSettings, DisplayProfile, McpServerRef, MemoryMode, Revision,
};
use serde::{Deserialize, Serialize};
use std::{
    future::Future,
    num::NonZeroU32,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    pub model_alias: Option<String>,
    pub lightpanda: Option<bool>,
    /// The explicit Gent server’s enabled flag or the automatic discovery setting.
    pub gent_enabled: bool,
    /// Only the enabled flags from global `[extensions.NAME]` tables.
    pub extensions: std::collections::BTreeMap<String, bool>,
    pub auto_update: bool,
    pub agents: AgentSettings,
    /// Configured slots on the external backend, for the automatic child limits.
    pub external_inference_slots: Option<NonZeroU32>,
    pub managed_omlx: Option<ManagedOmlxDraft>,
    /// The engine host supplies an effective DFlash-2 preference for each
    /// supported model. Older hosts and other backends omit this map.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub dflash: std::collections::BTreeMap<String, bool>,
    /// Only a saved Mac plan can be removed. No plan is the ordinary default.
    pub fixed_rows: Option<FixedRows>,
    /// Only managed llama.cpp on an NVIDIA host offers a GPU choice.
    pub gpus: Option<GpuDraft>,
    pub system_prompt: String,
    /// `[appearance]`. Its `hide_thinking` saves at once, outside the
    /// draft, so a host saves the draft without it.
    pub appearance: quip_types::Appearance,
    pub skills_enabled: bool,
    pub codex_skills: bool,
    pub claude_skills: bool,
    /// Claude plugin discovery also requires Claude skills to be enabled.
    pub claude_plugin_skills: bool,
    /// The user roots: `~/.quip/skills`, the compatible agent directory's
    /// `skills` and `~/.agents/skills`.
    pub user_skills: bool,
    /// The chat's project roots: `.quip/skills`, the legacy project
    /// directory's `skills` and each `.agents/skills` up to the Git root.
    pub project_skills: bool,
    pub builtin_skills: bool,
    pub additional_skill_dirs: Vec<PathBuf>,
    /// Exact names excluded from all sources at discovery.
    pub disabled_skills: Vec<String>,
    /// `[context]`: automatic compaction and the budgets it keeps.
    /// `auto_compaction` saves at once, outside the draft, so a host saves
    /// the draft without it.
    pub context: quip_types::ContextPreferences,
    /// `[thinking].default`, the level new chats start at. `None` uses the
    /// backend's default.
    pub thinking_default: Option<quip_types::ThinkingLevel>,
    /// Local Qwen safeguards, applied together when the draft is saved.
    pub reasoning: quip_types::ReasoningSettings,
    /// `[goals]`: whether goals resume after a daemon restart.
    pub goals: quip_types::GoalPreferences,
    /// `[retry] enabled`: whether a run retries a model request that failed
    /// transiently. The retry counts and delays stay in the settings file.
    pub auto_retry: bool,
}

/// The saved choice, independent of the inventory or a running engine.
/// Listed values are full UUIDs, never device indexes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GpuDraft {
    All,
    Listed(Vec<String>),
    /// Positive percentages by full UUID. Omitted devices are disabled.
    Budgets(std::collections::BTreeMap<String, u8>),
}

pub enum GpuAvailability {
    Eligible,
    Ineligible(String),
    Missing,
}

pub struct GpuRow {
    pub uuid: String,
    /// The driver's current index or a short UUID if it has no index.
    pub label: String,
    pub description: String,
    /// Physical VRAM before applying any saved percentage.
    pub memory_total_mib: Option<u64>,
    pub availability: GpuAvailability,
}

pub struct GpuCapacity {
    pub note: String,
}

/// Read once on opening the settings editor. The driver query happens
/// off the UI thread. Looking up a choice reads only local records.
pub struct GpuInventoryView {
    pub rows: Vec<GpuRow>,
    /// Short device labels. None means unknown, an empty list means stopped.
    pub active: Option<Vec<String>>,
    pub pending: Option<String>,
    pub error: Option<String>,
    pub hardware_probe: String,
    pub capacity: Box<GpuLookup>,
}

pub type GpuLookup = dyn Fn(&GpuDraft, &str) -> GpuCapacity + Send + Sync;
pub type GpuFuture = Pin<Box<dyn Future<Output = Result<GpuInventoryView, String>> + Send>>;

/// The saved request limits, independent of the running engine or any
/// ordinary measurement for separate model copies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixedRows {
    pub requests: u8,
    pub window_tokens: u64,
    /// Only a replacement proposal carries this flag. Saving it needs confirmation.
    pub remove: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedOmlxDraft {
    /// The saved count, or the count automatic uses now.
    pub instances: NonZeroU32,
    /// No count is saved: the matching measurement's count applies, and a
    /// full probe measures the count it recommends.
    pub automatic: bool,
    /// Memory kept for the OS and other apps, as a whole percentage.
    pub os_reserve_percent: u8,
    pub idle_timeout_seconds: u32,
    /// The saved preference for Qwen4's per-layer embeddings. Other
    /// models run resident without changing that preference.
    pub memory: MemoryMode,
}

/// Counts and measurements after editing the macOS RAM reserve or model.
pub struct MacCapacity {
    pub maximum: u32,
    pub automatic: NonZeroU32,
    pub report: Option<InstanceReport>,
    pub memory: Option<MemoryChoices>,
    pub hardware_probe: Option<String>,
}

/// The Model memory row's choices for managed oMLX, annotated from the
/// capacity report that applies or, without one, from the benchmark. The
/// row and the instance editor are views over the same resolved
/// configuration: the draft's mode and count.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryChoices {
    /// Why the mode cannot change, which makes the row read-only, such as
    /// managed llama.cpp, which always maps the embeddings from the GGUF
    /// file.
    pub fixed: Option<String>,
    /// Resident first, then SSD-backed embeddings.
    pub options: Vec<MemoryOption>,
    /// The context a mode without a measurement runs at, such as 262,144.
    pub fallback_tokens: u64,
    /// Estimate and time limit for an ordinary measurement.
    pub probe_duration: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryOption {
    pub mode: MemoryMode,
    /// Such as `58.4 GiB, 589,824 tokens measured` or `36.9 GiB, ~10%
    /// slower (benchmark)`.
    pub detail: String,
    /// The instance counts a validated measurement in this mode covers.
    /// Switching to the mode at one of them applies its ceiling without a
    /// probe; at any other count the mode runs at the fallback until it is
    /// measured.
    pub measured_counts: Vec<u32>,
}

/// What the capacity measurement that applies says about each instance
/// count, for the instance editor. Without one the editor offers the counts
/// the RAM limit allows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceReport {
    /// The count the measurement recommends, which the next full probe
    /// measures when the count is automatic.
    pub recommended: u32,
    /// The count the measurement ran with, which automatic runs until a
    /// probe measures another. Any other saved count runs at the
    /// conservative fallback until it is measured.
    pub measured: u32,
    /// The memory mode the measurement ran with.
    pub memory: MemoryMode,
    /// Each count up to the RAM limit, in order, for each memory mode the
    /// report covers: the measured mode's first.
    pub rows: Vec<InstanceRow>,
    /// The context a count without a measurement runs at, such as 262,144.
    pub fallback_tokens: u64,
    /// Estimate and time limit for an ordinary context measurement.
    pub probe_duration: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceRow {
    pub memory: MemoryMode,
    pub count: u32,
    /// Such as `589,824 measured`, `403,456 predicted` or `unavailable, 2
    /// resident copies need 117.0 GiB of the 96.0 GiB budget`.
    pub detail: String,
    pub available: bool,
}

pub struct ModelSummary {
    pub id: &'static str,
    pub name: &'static str,
    /// Its files are installed and verified, so the managed engine can
    /// serve it. The Model row offers a download for missing files.
    pub installed: bool,
}

pub use quip_types::models::{
    CatalogModel, CatalogModelState, CuratedModels, InstallFacts, ModelCatalog, ModelSwitch,
};

/// What `quip probe --instances-only` decides for the saved settings
/// before it asks the daemon for anything.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstancesCheck {
    /// What to tell the user, such as `Instances: 2 (automatic), as
    /// recommended; nothing to measure.`
    pub message: String,
    /// A full probe must measure a new automatic count. Otherwise nothing
    /// runs: the count is pinned, would not change, or is one on Linux.
    pub probe: bool,
}

/// An explicit terminal download after a service job requested one. The
/// host checks the job's destination under its local model lock, verifies
/// the result and leaves chat preferences and shared settings unchanged.
pub trait TerminalDownload: Send + Sync {
    fn download(
        &self,
        paths: &RuntimePaths,
        model: &str,
        destination: &Path,
        control: SaveControl,
    ) -> DownloadFuture;
}

#[derive(Debug)]
pub enum DownloadFailure {
    /// Review the new location and disk estimate before trying again.
    DestinationChanged,
    Failed(String),
}

impl From<String> for DownloadFailure {
    fn from(reason: String) -> Self {
        Self::Failed(reason)
    }
}

pub type DownloadFuture = Pin<Box<dyn Future<Output = Result<PathBuf, DownloadFailure>> + Send>>;

pub trait Source: Send + Sync {
    /// Prepare the managed engine for an explicitly chosen, verified model.
    /// Never changes the default or the chat's selection.
    fn prepare_model(&self, _paths: &RuntimePaths, _model: String) -> Option<PreferenceFuture> {
        None
    }

    /// Hosts without a terminal downloader can still copy the CLI command.
    fn terminal_download(&self) -> Option<&dyn TerminalDownload> {
        None
    }

    fn open(&self, paths: &RuntimePaths) -> Result<Snapshot, String>;

    /// `quip probe --instances-only`'s decision for the saved settings, or
    /// `None` when this host cannot make it.
    fn instances_only(&self, _paths: &RuntimePaths) -> Option<Result<InstancesCheck, String>> {
        None
    }

    fn external_editor(&self, _paths: &RuntimePaths) -> Result<Option<String>, String> {
        Ok(None)
    }

    /// `[security]` as settings.toml has it now; `None` when it cannot be
    /// read, which keeps the transcript's current choice.
    fn security(&self, _paths: &RuntimePaths) -> Option<quip_types::SecurityPreferences> {
        None
    }

    /// The source revision of the running Quip build, when its installation
    /// records one (a Cargo Git install tracking the official repository).
    fn source_revision(&self, _paths: &RuntimePaths) -> Option<String> {
        None
    }

    /// Saves one setting at once, outside a draft. `path` is a dotted TOML
    /// key, such as `appearance.hide_thinking`; `value` is read as the
    /// settings read a TOML literal, else as text, and `None` removes the
    /// key. The write goes to the newest saved revision, so it never needs
    /// a reload first. Writes land in the order of the calls, even when a
    /// later future runs first. It never creates the settings file, and a
    /// source that cannot save settings refuses.
    fn set_preference(
        &self,
        _paths: &RuntimePaths,
        _path: &str,
        _value: Option<&str>,
    ) -> PreferenceFuture {
        Box::pin(async { Err("this client cannot save settings".into()) })
    }

    /// Saves one setting as [`Source::set_preference`] does, in the same
    /// order, but only while the saved setting still holds `expected`, the
    /// value this client last read or saved there: `None` for an absent key,
    /// and a key at its default holds `None` too. A setting changed
    /// elsewhere since is left alone and refused with
    /// [`PreferenceRefusal::Changed`]; a change to another setting is kept.
    fn replace_preference(
        &self,
        _paths: &RuntimePaths,
        _path: &str,
        _expected: Option<&str>,
        _value: Option<&str>,
    ) -> ReplaceFuture {
        Box::pin(async {
            Err(PreferenceRefusal::Failed(
                "this client cannot save settings".into(),
            ))
        })
    }

    /// The running daemon's display profile, with the context policy a
    /// turn starting now would use, which `/settings` shows beside its
    /// draft. `None` when no daemon answers in time.
    fn display_profile(&self, _paths: &RuntimePaths) -> ProfileFuture {
        Box::pin(async { None })
    }

    /// Saves whether one MCP server is enabled in the global settings, the
    /// top-level `lightpanda` flag for Lightpanda, and returns the saved
    /// settings revision. Blocking: call it off the UI thread. The daemon
    /// applies the flag to a chat when the client sends `Sync`.
    fn set_mcp_enabled(
        &self,
        _paths: &RuntimePaths,
        _server: &McpServerRef,
        _enabled: bool,
    ) -> Result<Revision, String> {
        Err("Global settings are unavailable.".into())
    }

    /// For a daemon-backed picker, fill in commands from local constants
    /// and the terminal's config path. Embedded hosts without a daemon
    /// provide their catalog directly via [`Source::model_catalog`].
    fn catalog_commands(&self) -> Option<fn(&RuntimePaths, &mut ModelCatalog)> {
        None
    }

    /// The curated models for `/model`'s Installed and Available sections,
    /// or `None` when this host offers none, such as on a platform without a
    /// managed engine. It reads receipts and file metadata only and never
    /// fails: what it cannot read is a model's state. Blocking: call it off
    /// the UI thread.
    fn model_catalog(&self, _paths: &RuntimePaths) -> Option<ModelCatalog> {
        None
    }

    /// The agent permissions the saved settings allow now, as the daemon
    /// reads them before each check, or `None` while they cannot be read
    /// whole.
    fn agent_permissions(&self, _paths: &RuntimePaths) -> Option<AgentPermissions> {
        None
    }

    /// Why [`Source::agent_permissions`] cannot read the saved permissions
    /// whole, when the reason is one the user can fix in the file.
    fn agent_permissions_problem(&self, _paths: &RuntimePaths) -> Option<PermissionsProblem> {
        None
    }

    /// Sets the agent permissions in the saved settings at once, writing
    /// only `[agents.permissions]`, so it works while other settings keep a
    /// whole save from working. It can wait for the settings lock, so the
    /// terminal calls it on a blocking thread. An error is a message for the
    /// user.
    fn set_agent_permissions(
        &self,
        _paths: &RuntimePaths,
        _permissions: AgentPermissions,
    ) -> Result<PermissionsSaved, String> {
        Err("Agent permissions cannot be changed from this terminal.".into())
    }
}

/// The outcome of [`Source::display_profile`].
pub type ProfileFuture = Pin<Box<dyn Future<Output = Option<DisplayProfile>> + Send>>;

/// The outcome of [`Source::set_preference`]: `Err` holds the reason, for
/// a status line.
pub type PreferenceFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

/// The outcome of [`Source::replace_preference`].
pub type ReplaceFuture = Pin<Box<dyn Future<Output = Result<(), PreferenceRefusal>> + Send>>;

/// Why [`Source::replace_preference`] saved nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreferenceRefusal {
    /// The setting no longer holds the expected value: another client or an
    /// edit of the file changed it.
    Changed,
    /// The write failed, with the reason for a status line.
    Failed(String),
}

/// What a write of the agent permissions found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionsSaved {
    /// What the settings allowed before, or `None` when that could not be
    /// read.
    pub previous: Option<AgentPermissions>,
    /// Whether the settings file changed.
    pub changed: bool,
    /// What in the file, as written, keeps the permissions from applying as
    /// they are.
    pub problem: Option<PermissionsProblem>,
}

/// What keeps the saved agent permissions from applying as the file says,
/// named by key, never by value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionsProblem {
    /// This build cannot read the file whole, for this reason. The daemon
    /// lets the file allow no more than the last file it read whole, which
    /// a client cannot see, so even a narrowing may not be all of it.
    Unread(String),
    /// The daemon cannot read the agent settings, for this reason, so agent
    /// work waits until they read.
    Held(String),
}

impl PermissionsProblem {
    /// What is wrong in the file, by key, such as `misspelled is unknown`.
    pub fn reason(&self) -> &str {
        match self {
            Self::Unread(reason) | Self::Held(reason) => reason,
        }
    }

    /// What the user should know, as a sentence that says what to fix.
    pub fn note(&self) -> String {
        match self {
            Self::Unread(problem) => format!(
                "Until settings.toml is fixed ({problem}; quip doctor shows where), Quip allows no more than the last valid file did."
            ),
            Self::Held(problem) => format!(
                "Agent work waits until settings.toml is fixed ({problem}; quip doctor shows where)."
            ),
        }
    }
}

pub struct Snapshot {
    pub draft: Draft,
    pub models: Vec<ModelSummary>,
    pub max_instances: Option<u32>,
    /// The instance rows of the measurement that applies, if any.
    pub instance_report: Option<InstanceReport>,
    /// The Model memory row, for a managed engine.
    pub memory: Option<MemoryChoices>,
    /// What the hardware probe row says of the measurement, such as
    /// `measured 2026-12-09`, for a managed engine a probe can measure.
    pub hardware_probe: Option<String>,
    pub session: Arc<dyn Session>,
    /// The saved `theme_paths`, as written. A relative entry starts at the
    /// config directory and a leading `~` names the home directory; the
    /// terminal resolves them when it loads themes. Each entry is a plain
    /// path, without glob patterns or `!`, `+` and `-` entries. Entries, like
    /// `draft.appearance.theme`, may hold control characters, so the
    /// terminal draws them only through `safe_text`.
    pub theme_paths: Vec<PathBuf>,
    /// The saved preference tables, defaults included, as the snapshot read
    /// them.
    pub preferences: Preferences,
    /// The configured backend and MCP servers.
    pub overview: Overview,
}

/// Read-only information shown in `/settings`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Overview {
    pub backend: Backend,
    /// `[mcp.servers]`, in name order.
    pub mcp_servers: Vec<Configured>,
}

/// The configured inference backend.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Backend {
    pub mode: BackendMode,
    /// The model ID or alias the backend serves.
    pub model: Option<String>,
    /// Where an external backend is reached.
    pub endpoint: Option<String>,
    /// The configured context window, before any capacity measurement.
    pub context_tokens: Option<u64>,
    /// The configured output limit of one request.
    pub output_tokens: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackendMode {
    #[default]
    JournalOnly,
    ExternalQwen,
    ManagedOmlx,
    ManagedLlamaCpp,
}

impl BackendMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::JournalOnly => "Journal only",
            Self::ExternalQwen => "External Qwen",
            Self::ManagedOmlx => "Managed oMLX",
            Self::ManagedLlamaCpp => "Managed llama.cpp",
        }
    }
}

/// One configured MCP server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Configured {
    pub name: String,
    /// An MCP server's transport: `stdio` or `http`.
    pub transport: Option<&'static str>,
    pub enabled: bool,
}

/// The saved preference tables a terminal reads. The terminal applies
/// `ui` when it starts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preferences {
    pub ui: quip_types::UiPreferences,
    /// How the daemon takes queued steering messages and follow-ups.
    pub queue: quip_types::QueueModes,
    pub images: quip_types::ImagePreferences,
    pub context: quip_types::ContextPreferences,
    pub thinking: quip_types::ThinkingPreferences,
    /// The fallback for a folder no trust decision covers, which `/settings`
    /// shows and saves; the daemon reads it at each trust check.
    pub default_project_trust: quip_types::DefaultProjectTrust,
}

/// SSH opens the settings editor only on request. The display name is
/// distinct from the socket and profile retained by the host.
pub struct RemoteSettings {
    pub host: String,
    /// Bind a preview to the current SSH master, including after reconnect.
    pub connection_id: Arc<dyn Fn() -> Option<[u8; 32]> + Send + Sync>,
    pub open: Arc<GpuOpen>,
    pub prepare_model: Arc<dyn Fn(String) -> RemotePreparation + Send + Sync>,
}

/// A daemon restart can delay the chat edit beyond the SSH request.
/// Keep the original connection identity until the switch is sent.
pub struct RemotePreparation {
    pub task: PreferenceFuture,
    pub same_connection: Box<dyn Fn() -> bool + Send + Sync>,
}

/// A connected terminal can edit GPU limits through this channel.
/// The host retains its own settings and offers a fresh snapshot on open.
pub type GpuOpen = dyn Fn() -> GpuSnapshotFuture + Send + Sync;
pub type GpuSnapshotFuture = Pin<Box<dyn Future<Output = Result<Snapshot, String>> + Send>>;
pub type GpuEstimate = Pin<Box<dyn Future<Output = GpuCapacity> + Send>>;

/// A local editor opens this view only on request. The host retains the
/// reviewed settings stamp in the one-shot callback, outside the draft.
pub type ReadPlans = dyn Fn() -> PlansFuture + Send + Sync;
pub type PlansFuture = Pin<Box<dyn Future<Output = Result<MeasuredPlans, String>> + Send>>;
pub type SwitchPlan = dyn FnOnce(Option<(u8, u64)>, SaveControl) -> SaveFuture + Send + Sync;

pub struct MeasuredPlans {
    pub model: String,
    pub saved: Option<(u8, u64)>,
    pub automatic: u64,
    pub fixed: Option<(u8, u64)>,
    pub switch: Box<SwitchPlan>,
}

pub trait Session: Send + Sync {
    /// Save one immediate setting in the same remote revision as the draft.
    /// The local editor uses its regular settings source instead.
    fn replace_preference(
        &self,
        _path: &str,
        _expected: Option<&str>,
        _value: Option<&str>,
    ) -> Option<ReplaceFuture> {
        None
    }

    /// Only a local editor with a managed Mac engine can change plans.
    fn measured_plans(self: Arc<Self>) -> Option<Arc<ReadPlans>> {
        None
    }

    /// A local command for the selected catalog model and this settings profile.
    fn model_setup_command(&self, _model: &str) -> Option<String> {
        None
    }

    /// A remote edit needs the other machine to price the new choice.
    fn estimate_gpus(&self, _choice: &GpuDraft) -> Option<GpuEstimate> {
        None
    }

    /// Begin the editor's inventory read against this exact saved
    /// revision. Opening the startup snapshot alone makes no request.
    fn gpus(&self) -> Option<GpuFuture> {
        None
    }

    /// Replace GPU estimates when the editor changes the memory reserve.
    fn gpus_for_draft(&self, _draft: &Draft) -> Option<GpuFuture> {
        None
    }

    /// Recompute the count and measurements under a new reserve or model.
    fn mac_capacity(&self, _draft: &Draft) -> Option<MacCapacity> {
        None
    }

    /// Refresh the model memory row when no Mac capacity report is available.
    fn model_memory(&self, _draft: &Draft) -> Option<MemoryChoices> {
        None
    }

    fn validate(&self, draft: &Draft) -> Result<(), String>;

    /// Whether a settings file exists. Without one the draft holds the
    /// defaults, and a save creates the file with all of them, which only
    /// an explicit `/settings` save should do.
    fn exists(&self) -> bool {
        true
    }

    /// `None` applies the saved revision without revising it.
    fn save(self: Arc<Self>, draft: Option<Draft>) -> SaveFuture;

    /// The terminal saved `path`, a dotted TOML key, at once, outside the
    /// draft, with [`Source::replace_preference`] or
    /// [`Source::set_preference`]. A host that checks a save against the
    /// revision it read moves past that write when nothing else changed
    /// since, so the draft's next save neither conflicts with it nor writes
    /// over it.
    fn note_preference(&self, _path: &str) {}

    fn save_with_progress(
        self: Arc<Self>,
        draft: Option<Draft>,
        control: SaveControl,
    ) -> SaveFuture {
        match control.begin_apply() {
            Ok(()) => self.save(draft),
            Err(error) => Box::pin(async move { Err(error) }),
        }
    }

    /// Save as [`Session::save_with_progress`] does, then measure the daemon
    /// that applied the settings: the context at a saved count, as `quip
    /// probe --context-only` does, or a full probe, which chooses an
    /// automatic count. A host that cannot probe only saves.
    fn save_and_probe(self: Arc<Self>, draft: Option<Draft>, control: SaveControl) -> SaveFuture {
        self.save_with_progress(draft, control)
    }
}

pub type SaveFuture = Pin<Box<dyn Future<Output = Result<Applied, String>> + Send>>;

pub struct Applied {
    pub message: String,
    pub profile: Option<DisplayProfile>,
    /// Set when the save wrote only part of the draft, such as agent
    /// permissions that apply at once while a model change waits for a busy
    /// daemon: the draft of what the settings now hold. The editor stays open
    /// with the message and the draft, counts these values as saved, and
    /// saving again retries the rest.
    pub retry: Option<Draft>,
}

/// Progress of a save or a daemon-managed change of capacity plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveStatus {
    Preparing,
    Transfer {
        phase: &'static str,
        percent: u8,
        detail: String,
        /// Messages for the rest of the transfer, oldest first, shown above
        /// the bar: why a model download continues from Pirate Face, and the
        /// privacy notice before it joins the swarm. One message may span
        /// several lines. When the panel is short the newest is kept first.
        notices: Vec<String>,
    },
    Cancelling,
    Applying,
    ChangingPlan(&'static str),
}

#[derive(Clone)]
pub struct SaveControl {
    status: watch::Sender<SaveStatus>,
    cancellation: CancellationToken,
    /// A terminal download must show its privacy notice before starting
    /// the countdown, even if the UI was busy or hidden.
    notice_shown: Arc<std::sync::Mutex<Option<NoticeVisibility>>>,
}

#[derive(Clone)]
pub(crate) struct NoticeVisibility(watch::Sender<bool>);

impl NoticeVisibility {
    pub(crate) fn set(&self, visible: bool) {
        self.0.send_if_modified(|shown| {
            let changed = *shown != visible;
            *shown = visible;
            changed
        });
    }
}

impl SaveControl {
    pub fn new() -> (Self, watch::Receiver<SaveStatus>) {
        let (status, receiver) = watch::channel(SaveStatus::Preparing);
        (
            Self {
                status,
                cancellation: CancellationToken::new(),
                notice_shown: Arc::default(),
            },
            receiver,
        )
    }

    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }

    /// Show a transfer's progress. Its notices stay.
    pub fn transfer(&self, phase: &'static str, percent: u8, detail: String) {
        let percent = percent.min(100);
        self.status.send_if_modified(|state| match state {
            SaveStatus::Preparing => {
                *state = SaveStatus::Transfer {
                    phase,
                    percent,
                    detail,
                    notices: Vec::new(),
                };
                true
            }
            SaveStatus::Transfer {
                phase: shown_phase,
                percent: shown_percent,
                detail: shown_detail,
                ..
            } => {
                if (*shown_phase, *shown_percent, shown_detail.as_str())
                    == (phase, percent, detail.as_str())
                {
                    return false;
                }
                *shown_phase = phase;
                *shown_percent = percent;
                *shown_detail = detail;
                true
            }
            _ => false,
        });
    }

    /// Add the message `text` below the transfer's earlier ones.
    pub fn notice(&self, text: &str) {
        self.push_notice(text, None);
    }

    /// Publish the first countdown line with the notice so the terminal
    /// can check that both fit before the host starts the clock.
    pub fn privacy_notice(&self, text: &str, countdown: String, shown: watch::Sender<bool>) {
        self.push_notice(text, Some((countdown, NoticeVisibility(shown))));
    }

    fn push_notice(&self, text: &str, privacy: Option<(String, NoticeVisibility)>) {
        self.status.send_if_modified(|state| {
            if matches!(state, SaveStatus::Preparing) {
                *state = SaveStatus::Transfer {
                    phase: "Downloading",
                    percent: 0,
                    detail: String::new(),
                    notices: Vec::new(),
                };
            }
            let SaveStatus::Transfer {
                notices, detail, ..
            } = state
            else {
                return false;
            };
            notices.push(text.to_owned());
            // Only the newest notice is guaranteed room. Superseding an
            // unanswered privacy notice closes its channel and cancels it.
            *self
                .notice_shown
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                privacy.map(|(countdown, shown)| {
                    *detail = countdown;
                    shown
                });
            true
        });
    }

    pub(crate) fn notice_visibility(&self) -> Option<NoticeVisibility> {
        self.notice_shown
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .filter(|shown| !shown.0.is_closed())
            .cloned()
    }

    /// Replace the transfer's detail line until its next progress, such as
    /// with a countdown.
    pub fn detail(&self, text: String) {
        self.status.send_if_modified(|state| match state {
            SaveStatus::Transfer { detail, .. } if *detail != text => {
                *detail = text;
                true
            }
            _ => false,
        });
    }

    /// Once the daemon acknowledges a plan change, cancellation targets
    /// just that run. A pending cancellation wins over later updates.
    pub fn plan_progress(&self, step: &'static str) {
        self.status.send_if_modified(|state| {
            if matches!(state, SaveStatus::Applying | SaveStatus::ChangingPlan(_))
                && *state != SaveStatus::ChangingPlan(step)
            {
                *state = SaveStatus::ChangingPlan(step);
                return true;
            }
            false
        });
    }

    pub(crate) fn cancel(&self) {
        self.status.send_if_modified(|state| {
            if matches!(
                state,
                SaveStatus::Preparing | SaveStatus::Transfer { .. } | SaveStatus::ChangingPlan(_)
            ) {
                self.cancellation.cancel();
                self.notice_shown
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                *state = SaveStatus::Cancelling;
                return true;
            }
            false
        });
    }

    /// Linearize cancellation against the first settings or service mutation.
    pub fn begin_apply(&self) -> Result<(), String> {
        self.status.send_if_modified(|state| {
            if matches!(state, SaveStatus::Preparing | SaveStatus::Transfer { .. }) {
                *state = SaveStatus::Applying;
                return true;
            }
            false
        });
        if self.cancellation.is_cancelled() {
            return Err("Settings save cancelled.".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ReadOnly;

    impl Source for ReadOnly {
        fn open(&self, _paths: &RuntimePaths) -> Result<Snapshot, String> {
            Err("not opened in this test".into())
        }
    }

    #[test]
    fn a_source_without_global_settings_refuses_mcp_switches() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        for server in [
            McpServerRef::Configured("notes".into()),
            McpServerRef::Lightpanda,
        ] {
            assert_eq!(
                ReadOnly.set_mcp_enabled(&paths, &server, true),
                Err("Global settings are unavailable.".into())
            );
        }
        assert!(!root.path().join("config").exists());
    }
}
