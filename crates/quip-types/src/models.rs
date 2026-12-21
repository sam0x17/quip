//! Model install jobs between clients and the daemon (model-install MIA2).
//!
//! The daemon downloads and verifies a curated model as a durable job.
//! Clients start, watch and cancel jobs through [`crate::ClientAction::Models`]
//! and poll for progress: [`ModelCommand::Jobs`] with the revision of the
//! last answer is answered [`ModelReply::Unchanged`] while nothing changed.
//!
//! The family is additive, so it did not change
//! [`crate::PROTOCOL_VERSION`]: a daemon from before it answers with a
//! decodable `invalid_request` that a client shows as the state
//! [`older_service_state`], and older clients never send it. Every field a
//! later daemon may add has a default, and a phase or failure this client
//! does not know decodes as `Unknown`.

use crate::{CommandId, ModelJobId, TimestampMs};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Managed text-only model without a per-layer embedding offload mode.
pub const CASCADE_ID: &str = "nemotron-cascade-3";

/// A model request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ModelCommand {
    /// Read the service host's curated models and verified install states.
    Inventory,
    /// Every job the daemon keeps, newest first. With `since_revision` equal
    /// to the daemon's current revision the answer is
    /// [`ModelReply::Unchanged`], so a client can poll cheaply.
    Jobs {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        since_revision: Option<u64>,
    },
    /// One job, answered [`ModelReply::Job`], or `not_found`.
    Job { job: ModelJobId },
    /// Look up the job this exact request created without starting an
    /// install. Returns [`ModelReply::Job`] only for the original request.
    /// Joined requests and missing or uncertain records return `not_found`.
    /// An older daemon can refuse the lookup unread.
    InstallOrigin(ModelInstallRequest),
    /// Download and verify a curated model into its saved location. A model
    /// with an unfinished job gets that job back, whichever client started
    /// it, and so does a repeated `command_id`. One model downloads at a
    /// time; the others wait as `queued`. The service never writes the
    /// settings: a client that wants another directory saves it as the
    /// model's location first, as `quip model download --destination` does,
    /// and a job takes the location saved when it runs.
    Install(ModelInstallRequest),
    /// Retry the latest failed or cancelled job only at its original
    /// location. An older daemon must refuse this request unread.
    RetryInstall {
        request: ModelInstallRequest,
        job: ModelJobId,
        /// The absolute location the user reviewed. A resumed job can
        /// retain its ID while its location changes.
        destination: PathBuf,
    },
    /// Stop a job that has not finished. Its partial files are kept, and a
    /// later install continues from them. Answered with the job once it has
    /// stopped, or as it is after a few seconds.
    Cancel { job: ModelJobId },
    /// Pause a job that has not finished (model-install MIA2b). It stops
    /// downloading or verifying and keeps its verified and partial files,
    /// and the next job in the queue starts. A paused job stays paused when
    /// the service restarts and continues only on [`ModelCommand::Resume`];
    /// an install of its model gets it back as it is, and a cancel ends it.
    /// Answered as `Cancel` is. A daemon from before pausing cannot read it
    /// and answers `invalid_request`, which a client shows as the state
    /// [`older_pause_state`].
    Pause { job: ModelJobId },
    /// Put a paused job back in the queue, to continue from its files. A job
    /// in another phase is answered as it is.
    Resume { job: ModelJobId },
    /// Read the current removal plan without withdrawing the model.
    PreviewRemoval { model: String },
    /// Remove only if the installation still matches the displayed plan.
    /// Keep this distinct from Remove so an older service refuses it.
    ConfirmRemoval { model: String, revision: String },
    /// Deregister a curated model. The service removes only files it owns
    /// and no other model references, unless asked to leave all files.
    Remove {
        model: String,
        #[serde(default)]
        keep_files: bool,
    },
}

/// What a removal would do to this installation's pinned model files.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovalPreview {
    pub model: String,
    /// Verified, canonical directory. A client must decline a plan from a
    /// service that did not name the installation.
    #[serde(default)]
    pub location: PathBuf,
    /// Estimated file bytes, independent of filesystem block sharing.
    pub removable_bytes: u64,
    /// Relative names from the manifest, including shared files.
    pub kept_files: Vec<String>,
    pub owned: bool,
    /// Opaque identity of the installation and its removal plan.
    pub revision: String,
}

/// One install request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInstallRequest {
    /// Sending the same ID again returns the job the first request started.
    pub command_id: CommandId,
    /// A catalog ID, such as `qwen4-standard`.
    pub model: String,
}

/// The answer to a [`ModelCommand`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ModelReply {
    /// No inventory on platforms without a managed engine.
    Inventory(Option<Box<ModelCatalog>>),
    Jobs(ModelJobList),
    /// Nothing changed since the revision the client named.
    Unchanged {
        revision: u64,
    },
    Job(Box<ModelJob>),
    /// Only returned in response to a removal preview.
    RemovalPreview(Box<RemovalPreview>),
    /// Only returned in response to a removal request.
    Removed {
        model: String,
        removed_bytes: u64,
        kept_files: bool,
        message: String,
    },
}

/// The curated models `/model` lists beside the daemon's own, from
/// [`ModelCommand::Inventory`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelCatalog {
    /// Quip manages the inference engine, or none is set up yet: every
    /// curated model offered on this platform.
    Managed(CuratedModels),
    /// The saved settings name an inference server Quip does not manage,
    /// which serves its own models.
    ExternalEndpoint,
}

/// The curated models for this platform, in catalog order, and how one
/// becomes the model every chat uses.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CuratedModels {
    pub models: Vec<CatalogModel>,
    pub switch: ModelSwitch,
}

/// How a curated model becomes the model every chat uses, which depends on
/// the engine the saved settings choose.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelSwitch {
    /// Choosing a downloaded model in `/settings` on the Model row switches
    /// to it, as llama.cpp on Linux does; `/settings` refuses files that are
    /// not verified.
    Settings,
    /// Choosing an installed model in `/settings` on the Model row makes it
    /// every chat's default from its next turn, without a restart, as
    /// managed oMLX on Apple Silicon does. `/settings` offers only installed
    /// models; `/model` installs the others.
    SettingsNextTurn,
    /// No managed engine is set up, or an inference server Quip does not
    /// manage is: each model's [`CatalogModel::setup`] command sets up the
    /// managed engine with it.
    Setup,
    /// The settings could not be read, so no model's state is known.
    UnreadableSettings {
        /// Short and terminal-safe, such as `settings.toml is invalid`.
        reason: String,
        /// The command that says what to fix, such as `quip doctor`.
        #[serde(skip)]
        doctor: String,
    },
}

/// Commands are filled in by the local terminal. They never travel over
/// the socket and are absent when attached to another machine.
/// One curated model for this platform and whether its files are on this
/// host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogModel {
    /// The catalog ID `quip model download` takes, such as `qwen4-standard`.
    pub id: String,
    /// Such as `Qwen4 35B A3B Standard (8-bit)`.
    pub name: String,
    /// The platform download's size, such as `62.1 GB`.
    pub size: String,
    pub state: CatalogModelState,
    /// The command that downloads and verifies it, such as
    /// `quip model download qwen4-standard`, with `--config-dir` when the
    /// chat's config directory is not the default one.
    #[serde(skip)]
    pub download: String,
    /// The command that sets up the managed engine with it, such as
    /// `quip setup --model qwen4-standard`.
    #[serde(skip)]
    pub setup: String,
    /// What `/model`'s install confirmation shows of it.
    pub install: InstallFacts,
}

/// What `/model`'s install confirmation shows of a curated model, read with
/// its state from the catalog, the settings and the file system.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallFacts {
    /// The Hugging Face repository its files come from.
    pub repository: String,
    /// The pinned commit of that repository.
    pub revision: String,
    /// Total size of the verified installation or the planned download.
    pub total_bytes: u64,
    /// The bytes already at the destination, which an install keeps:
    /// verified files and partial ones. `None` when they could not be
    /// counted.
    pub present_bytes: Option<u64>,
    /// Where the files go, with existing components resolved as for a
    /// service job. `None` when the location cannot be determined.
    pub destination: Option<PathBuf>,
    /// The bytes free on the file system that holds the destination, or
    /// its nearest existing parent. `None` when they could not be read.
    pub free_bytes: Option<u64>,
    /// The bytes the Quip service keeps free there beyond what a download
    /// writes.
    pub margin_bytes: u64,
    /// The model's license, when the catalog names one.
    pub license: Option<String>,
    /// The verified GGUF tier, or the default download tier when absent.
    /// Platforms without GGUF weights leave this unset.
    pub quantization: Option<String>,
    /// The saved settings run this model, so it is every chat's default.
    pub configured: bool,
}

/// Where a curated model's files stand, as `quip model download` and the
/// daemon judge them: from the verification receipt and the files' metadata,
/// never by hashing them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogModelState {
    /// The files match their verification receipt.
    Installed,
    /// No file of the model is in its directory yet.
    NotDownloaded,
    /// A download stopped part way: the bytes present, such as `12.3 GB`.
    Partial(String),
    /// Every file is present at its pinned size, but no receipt matches
    /// them, as after a restore from a backup: verifying them needs no
    /// download.
    Unverified,
    /// Its directory has nothing yet, but the earlier install has its files,
    /// which `/settings` and `quip setup` verify and reuse.
    EarlierInstall,
    /// Its directory or the settings could not be read: a short reason,
    /// such as `permission denied`.
    Unknown(String),
}

/// The daemon's jobs at one revision.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelJobList {
    /// Changes whenever any job changes, progress included, and differs
    /// across daemon starts. Only compare it for equality.
    pub revision: u64,
    /// Newest first.
    #[serde(default)]
    pub jobs: Vec<ModelJob>,
}

/// A model install job.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelJob {
    pub id: ModelJobId,
    /// The catalog ID.
    pub model: String,
    /// The model's name on this platform.
    pub name: String,
    pub phase: ModelJobPhase,
    /// One line that says what the job is doing or why it stopped, with the
    /// numbers a person needs. Clients show it as is.
    pub message: String,
    /// What the user can do next, when the job needs them, as one line that
    /// may name a command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
    /// Why a `failed` or `needs_terminal` job stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<ModelJobFailure>,
    #[serde(default)]
    pub progress: ModelJobProgress,
    /// Where the files go, once the job has resolved it: the model's saved
    /// location, and after verification the canonical directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<PathBuf>,
    pub created_at: TimestampMs,
    pub updated_at: TimestampMs,
}

impl ModelJob {
    /// The progress as one line: `12.3 GB of 62.1 GB · 85.2 MB/s · ETA
    /// 9m 50s`, or `… verified` while verifying, without the rate or ETA
    /// while they are unknown.
    pub fn progress_line(&self) -> String {
        let progress = &self.progress;
        let verifying = self.phase == ModelJobPhase::Verifying;
        let done = if verifying {
            progress.verified_bytes
        } else {
            progress.present_bytes
        };
        let mut line = format!(
            "{} of {}",
            human_bytes(done.min(progress.total_bytes)),
            human_bytes(progress.total_bytes)
        );
        if verifying {
            line.push_str(" verified");
        }
        if matches!(
            self.phase,
            ModelJobPhase::Downloading | ModelJobPhase::Verifying
        ) {
            if progress.bytes_per_second > 0 {
                line.push_str(&format!(" · {}/s", human_bytes(progress.bytes_per_second)));
            }
            if let Some(eta) = progress.eta_seconds {
                line.push_str(&format!(" · ETA {}", human_duration(eta)));
            }
        }
        line
    }

    /// How far the job is, in percent: the bytes verified while verifying,
    /// else the bytes present.
    pub fn percent(&self) -> u64 {
        let progress = &self.progress;
        let done = if self.phase == ModelJobPhase::Verifying {
            progress.verified_bytes
        } else {
            progress.present_bytes
        };
        match progress.total_bytes {
            0 => 0,
            total => (u128::from(done.min(total)) * 100 / u128::from(total)) as u64,
        }
    }

    /// The job's phase in a few words, as lists show it: `downloading 23%`,
    /// `verifying 50%`, `paused 19%`, `checking` or `queued`, and the
    /// phase's name otherwise.
    pub fn short_state(&self) -> String {
        match self.phase {
            ModelJobPhase::Downloading | ModelJobPhase::Verifying | ModelJobPhase::Paused => {
                format!("{} {}%", self.phase.as_str(), self.percent())
            }
            phase => phase.as_str().to_owned(),
        }
    }
}

/// Byte counts of a job, from its last progress sample.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelJobProgress {
    /// Every file of the model on this platform.
    pub total_bytes: u64,
    /// Bytes at the destination, verified files and partial ones counted
    /// once.
    pub present_bytes: u64,
    /// Bytes whose SHA-256 matched their pin: files the download verified,
    /// and while verifying, the bytes hashed so far.
    pub verified_bytes: u64,
    pub total_files: u32,
    pub verified_files: u32,
    /// Bytes per second so far, transferred while downloading and hashed
    /// while verifying; 0 when unknown.
    pub bytes_per_second: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eta_seconds: Option<u64>,
}

/// Where a job is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelJobPhase {
    /// Waiting to start: behind another model's download, for the lock
    /// another Quip process holds, or for the service to resume it. The
    /// message says which.
    Queued,
    /// Taking the model's lock, choosing the directory and checking the
    /// files already there and the free disk space.
    Checking,
    /// Downloading from Hugging Face.
    Downloading,
    /// Hashing every file against its pin and writing the receipt.
    Verifying,
    /// Every file matches its pin and the receipt is written.
    Installed,
    /// Stopped by a failure; [`ModelJob::failure`] says which.
    Failed,
    /// Stopped by a user. Partial files are kept.
    Cancelled,
    /// Hugging Face could not serve the files in a way the in-terminal
    /// download (`quip model download`) may get around, by continuing from
    /// the Pirate Face mirror after its privacy notice. The service never
    /// uses the mirror itself.
    NeedsTerminal,
    /// Paused by a user ([`ModelCommand::Pause`]). Its verified and partial
    /// files are kept, it holds no download slot, and it continues only
    /// when resumed, also after the service restarts. It has not finished:
    /// an install of its model gets it back.
    Paused,
    /// A phase from a later daemon.
    #[serde(other)]
    Unknown,
}

impl ModelJobPhase {
    /// Whether the job has ended: it will not continue, even when resumed.
    /// A paused job has not ended.
    pub fn is_finished(self) -> bool {
        matches!(
            self,
            Self::Installed | Self::Failed | Self::Cancelled | Self::NeedsTerminal
        )
    }

    /// The phase as `quip model jobs` and its JSON name it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Checking => "checking",
            Self::Downloading => "downloading",
            Self::Verifying => "verifying",
            Self::Installed => "installed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::NeedsTerminal => "needs_terminal",
            Self::Paused => "paused",
            Self::Unknown => "unknown",
        }
    }
}

/// Why a job stopped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelJobFailure {
    pub kind: ModelFailureKind,
    /// Installing again continues from the files already verified and the
    /// partial ones.
    #[serde(default)]
    pub resumable: bool,
    /// For `disk_space`: the bytes the download still needs, the safety
    /// margin included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needed_bytes: Option<u64>,
    /// For `disk_space`: the bytes free where the files go.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_bytes: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelFailureKind {
    /// Not enough free space where the files go.
    DiskSpace,
    /// Hugging Face was unreachable or refused the files (a
    /// `needs_terminal` job).
    Source,
    /// Hugging Face answered in a way no other source would change, such
    /// as HTTP 404.
    Download,
    /// A file did not match its pinned size or SHA-256.
    Integrity,
    /// The downloaded files did not verify.
    Verification,
    /// The model's directory or the config directory cannot be used.
    Storage,
    /// This host or build cannot install the model.
    Unsupported,
    #[serde(other)]
    Unknown,
}

/// What a client shows instead of an error when the daemon cannot read a
/// model request because it is older than model installs.
pub fn older_service_state(model: Option<&str>) -> String {
    format!(
        "This Quip service is older than model installs; it updates at its next restart. Run \
         quip restart, or {} to download in this terminal.",
        download_command(model)
    )
}

/// What a client shows instead of an error when the daemon refuses every
/// request of this client's protocol because its build is older. It may have
/// model installs, so this names only the older build.
pub fn older_build_state(model: Option<&str>) -> String {
    format!(
        "This Quip service is older than this quip; it updates at its next restart. Run quip \
         restart, or {} to download in this terminal.",
        download_command(model)
    )
}

/// What a client shows instead of an error when a daemon that runs model
/// jobs cannot read a pause or resume because it is older than pausing.
pub fn older_pause_state() -> String {
    "This Quip service is older than pausing model installs; it updates at its next restart. \
     Run quip restart, then pause or resume the job again; quip model cancel JOB stops a job \
     now and keeps its files."
        .into()
}

fn download_command(model: Option<&str>) -> String {
    format!("quip model download {}", model.unwrap_or("ID"))
}

/// Decimal bytes with one decimal place, as `12.3 GB`. Downloads use decimal
/// units throughout.
pub fn human_bytes(bytes: u64) -> String {
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = "B";
    for next in ["kB", "MB", "GB", "TB", "PB", "EB"] {
        if value < 999.95 {
            break;
        }
        value /= 1000.0;
        unit = next;
    }
    format!("{value:.1} {unit}")
}

/// A duration as `9m 50s`, `1h 05m` or `42s`.
pub fn human_duration(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m {:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h {:02}m", seconds / 3600, seconds / 60 % 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_durations_read_as_people_say_them() {
        assert_eq!(human_bytes(999), "999 B");
        assert_eq!(human_bytes(12_300_000_000), "12.3 GB");
        assert_eq!(human_bytes(62_060_000_000), "62.1 GB");
        assert_eq!(human_bytes(85_200_000), "85.2 MB");
        assert_eq!(human_duration(42), "42s");
        assert_eq!(human_duration(590), "9m 50s");
        assert_eq!(human_duration(3_900), "1h 05m");
    }
}
