//! Host interface for the interactive settings editor.
//!
//! The terminal edits only the fields it displays. The host retains the
//! complete configuration and the revision used to detect concurrent edits.

use quip_runtime::RuntimePaths;
use quip_types::{AgentSettings, DisplayProfile, McpServerRef, Revision};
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
    /// Pi's user roots: `~/.quip/skills`, the Pi agent directory's `skills`
    /// and `~/.agents/skills`.
    pub user_skills: bool,
    /// The chat's project roots: `.quip/skills`, `.pi/skills` and each
    /// `.agents/skills` up to the Git root.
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
}

pub struct Snapshot {
    pub draft: Draft,
    pub models: Vec<ModelSummary>,
    pub max_instances: Option<u32>,
    pub session: Arc<dyn Session>,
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
