//! Host interface for the interactive settings editor.
//!
//! The terminal edits only the fields it displays. The host retains the
//! complete configuration and the revision used to detect concurrent edits.

use quip_runtime::RuntimePaths;
use quip_types::{AgentSettings, DisplayProfile, MemoryMode};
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
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ManagedOmlxDraft {
    /// The saved count, or the count automatic uses now.
    pub instances: NonZeroU32,
    /// No count is saved: the matching measurement's count applies, and a
    /// full probe measures the count it recommends.
    pub automatic: bool,
    pub idle_timeout_seconds: u32,
    /// How every instance holds the model's per-layer embeddings. One
    /// mode for the engine today; the capacity status reports one per
    /// instance so a later plan can mix them.
    pub memory: MemoryMode,
}

/// The Model memory row's choices for managed oMLX, annotated from the
/// capacity report that applies or, without one, from the benchmark. The
/// row and the instance editor are views over the same resolved
/// configuration: the draft's mode and count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryChoices {
    /// Why the mode cannot change, which makes the row read-only, such as
    /// managed llama.cpp, which always maps the embeddings from the GGUF
    /// file.
    pub fixed: Option<String>,
    /// Resident first, then SSD-backed embeddings.
    pub options: Vec<MemoryOption>,
    /// The context a mode without a measurement runs at, such as 262,144.
    pub fallback_tokens: u64,
    /// How long measuring takes, such as `about 8 minutes, usually under 20,
    /// at most 45`.
    pub probe_duration: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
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
#[derive(Clone, Debug, PartialEq, Eq)]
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
    /// How long measuring the context takes, such as `about 8 minutes,
    /// usually under 20, at most 45`.
    pub probe_duration: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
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
}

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

pub trait Source: Send + Sync {
    fn open(&self, paths: &RuntimePaths) -> Result<Snapshot, String>;

    /// `quip probe --instances-only`'s decision for the saved settings, or
    /// `None` when this host cannot make it.
    fn instances_only(&self, _paths: &RuntimePaths) -> Option<Result<InstancesCheck, String>> {
        None
    }

    fn external_editor(&self, _paths: &RuntimePaths) -> Result<Option<String>, String> {
        Ok(None)
    }

    /// The source revision of the running Quip build, when its installation
    /// records one (a Cargo Git install tracking the official repository).
    fn source_revision(&self, _paths: &RuntimePaths) -> Option<String> {
        None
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
