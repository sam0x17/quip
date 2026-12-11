//! Host interface for the interactive settings editor.
//!
//! The terminal edits only the fields it displays. The host retains the
//! complete configuration and the revision used to detect concurrent edits.

use quip_runtime::RuntimePaths;
use quip_types::{AgentSettings, DisplayProfile};
use std::{future::Future, num::NonZeroU32, path::PathBuf, pin::Pin, sync::Arc};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Draft {
    pub model_alias: Option<String>,
    pub lightpanda: Option<bool>,
    pub auto_update: bool,
    pub agents: AgentSettings,
    pub managed_omlx: Option<ManagedOmlxDraft>,
    pub system_prompt: String,
    pub appearance: quip_types::Appearance,
    pub skills_enabled: bool,
    pub codex_skills: bool,
    pub claude_skills: bool,
    pub additional_skill_dirs: Vec<PathBuf>,
    /// `[context]`: automatic compaction and the budgets it keeps.
    pub context: quip_types::ContextPreferences,
    /// `[thinking].default`, the level new chats start at. `None` uses the
    /// backend's default.
    pub thinking_default: Option<quip_types::PiThinkingLevel>,
    /// `[goals]`: whether goals resume after a daemon restart.
    pub goals: quip_types::GoalPreferences,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ManagedOmlxDraft {
    pub instances: NonZeroU32,
    pub idle_timeout_seconds: u32,
}

pub struct ModelSummary {
    pub id: &'static str,
    pub name: &'static str,
}

pub trait Source: Send + Sync {
    fn open(&self, paths: &RuntimePaths) -> Result<Snapshot, String>;

    fn external_editor(&self, _paths: &RuntimePaths) -> Result<Option<String>, String> {
        Ok(None)
    }

    /// The source revision of the running Quip build, when its installation
    /// records one (a Cargo Git install tracking the official repository).
    fn source_revision(&self, _paths: &RuntimePaths) -> Option<String> {
        None
    }

    /// Saves one setting at once, as Pi saves each change it makes outside
    /// a draft. `path` is a dotted TOML key, such as `thinking.default`;
    /// `value` is read as the settings read a TOML literal, else as text,
    /// and `None` removes the key. The write goes to the newest saved
    /// revision, so it never needs a reload first. Writes land in the order
    /// of the calls, as Pi queues its settings writes, even when a later
    /// future runs first. It never creates the settings file, and a source
    /// that cannot save settings refuses.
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

pub struct Snapshot {
    pub draft: Draft,
    pub models: Vec<ModelSummary>,
    pub max_instances: Option<u32>,
    pub session: Arc<dyn Session>,
    /// The saved preference tables, defaults included, as the snapshot read
    /// them.
    pub preferences: Preferences,
    /// What the settings say about the backend, MCP servers and extensions,
    /// which `/settings` shows without editing them.
    pub overview: Overview,
}

/// The parts of the settings that `/settings` shows read-only: switching
/// backends stays in `quip setup`, and MCP servers and extensions are
/// changed in the settings file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Overview {
    pub backend: Backend,
    /// `[mcp.servers]`, in name order.
    pub mcp_servers: Vec<Configured>,
    /// `[extensions]`, in name order.
    pub extensions: Vec<Configured>,
}

/// The configured inference backend.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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

/// One configured MCP server or extension.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Configured {
    pub name: String,
    /// An MCP server's transport: `stdio` or `http`.
    pub transport: Option<&'static str>,
    pub enabled: bool,
}

/// The saved preference tables a terminal reads. The terminal applies
/// `ui` when it starts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Preferences {
    pub ui: quip_types::UiPreferences,
    pub images: quip_types::ImagePreferences,
    pub context: quip_types::ContextPreferences,
    pub thinking: quip_types::ThinkingPreferences,
}

pub trait Session: Send + Sync {
    fn validate(&self, draft: &Draft) -> Result<(), String>;

    /// `None` applies the saved revision without revising it.
    fn save(self: Arc<Self>, draft: Option<Draft>) -> SaveFuture;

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
}

pub type SaveFuture = Pin<Box<dyn Future<Output = Result<Applied, String>> + Send>>;

pub struct Applied {
    pub message: String,
    pub profile: Option<DisplayProfile>,
}

/// Progress of one settings save. Only preparation and model transfer can be cancelled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveStatus {
    Preparing,
    Transfer {
        phase: &'static str,
        percent: u8,
        detail: String,
    },
    Cancelling,
    Applying,
}

#[derive(Clone)]
pub struct SaveControl {
    status: watch::Sender<SaveStatus>,
    cancellation: CancellationToken,
}

impl SaveControl {
    pub fn new() -> (Self, watch::Receiver<SaveStatus>) {
        let (status, receiver) = watch::channel(SaveStatus::Preparing);
        (
            Self {
                status,
                cancellation: CancellationToken::new(),
            },
            receiver,
        )
    }

    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }

    pub fn transfer(&self, phase: &'static str, percent: u8, detail: String) {
        self.status.send_if_modified(|state| {
            if matches!(state, SaveStatus::Preparing | SaveStatus::Transfer { .. }) {
                let next = SaveStatus::Transfer {
                    phase,
                    percent: percent.min(100),
                    detail,
                };
                if *state != next {
                    *state = next;
                    return true;
                }
            }
            false
        });
    }

    pub(crate) fn cancel(&self) {
        self.status.send_if_modified(|state| {
            if matches!(state, SaveStatus::Preparing | SaveStatus::Transfer { .. }) {
                self.cancellation.cancel();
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
