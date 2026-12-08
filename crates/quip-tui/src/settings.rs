//! Host interface for the interactive settings editor.
//!
//! The terminal edits only the fields it displays. The host retains the
//! complete configuration and the revision used to detect concurrent edits.

use quip_runtime::RuntimePaths;
use quip_types::DisplayProfile;
use std::{future::Future, num::NonZeroU32, path::PathBuf, pin::Pin, sync::Arc};

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Draft {
    pub model_alias: Option<String>,
    pub lightpanda: Option<bool>,
    pub managed_omlx: Option<ManagedOmlxDraft>,
    pub system_prompt: String,
    pub skills_enabled: bool,
    pub codex_skills: bool,
    pub claude_skills: bool,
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
}

pub type SaveFuture = Pin<Box<dyn Future<Output = Result<Applied, String>> + Send>>;

pub struct Applied {
    pub message: String,
    pub profile: Option<DisplayProfile>,
}
