//! Host interface for the interactive settings editor.
//!
//! The terminal edits only the fields it displays. The host retains the
//! complete configuration and the revision used to detect concurrent edits.

use quip_runtime::RuntimePaths;
use quip_types::{AgentPermissions, AgentSettings, DisplayProfile, McpServerRef, Revision};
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
    /// The user roots: `~/.quip/skills`, the legacy agent directory's
    /// `skills` and `~/.agents/skills`.
    pub user_skills: bool,
    /// The chat's project roots: `.quip/skills`, the legacy project
    /// directory's `skills` and each `.agents/skills` up to the Git root.
    pub project_skills: bool,
    pub additional_skill_dirs: Vec<PathBuf>,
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
    pub session: Arc<dyn Session>,
}

pub trait Session: Send + Sync {
    fn validate(&self, draft: &Draft) -> Result<(), String>;

    /// Whether a settings file exists. Without one the draft holds the
    /// defaults, and a save creates the file with all of them, which only
    /// an explicit `/settings` save should do.
    fn exists(&self) -> bool {
        true
    }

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
    /// Set when the save wrote only part of the draft, such as agent
    /// permissions that apply at once while a model change waits for a busy
    /// daemon: the draft of what the settings now hold. The editor stays open
    /// with the message and the draft, counts these values as saved, and
    /// saving again retries the rest.
    pub retry: Option<Draft>,
}

/// Progress of one settings save. Only preparation and model transfer can be cancelled.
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
        self.status.send_if_modified(|state| {
            if matches!(state, SaveStatus::Preparing) {
                *state = SaveStatus::Transfer {
                    phase: "Downloading",
                    percent: 0,
                    detail: String::new(),
                    notices: Vec::new(),
                };
            }
            let SaveStatus::Transfer { notices, .. } = state else {
                return false;
            };
            notices.push(text.to_owned());
            true
        });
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
