//! Client side of conversation interchange and external sessions.
//!
//! The client reads external session stores itself; the daemon never opens
//! those paths. Listing needs no Claude Code or Codex configuration beyond
//! the store directory, so a broken or legacy config file never affects it.
//! The transcript text a listing shows (titles, folders, branches) is
//! redacted with the client environment's credential values and token shapes,
//! as an import redacts the history.

#[cfg(feature = "server")]
mod antigravity;
#[cfg(feature = "server")]
pub use antigravity::save_antigravity_session;

pub use quip_external_config::{
    DirSource, EnvView, HomeError, Notice, PathLabel, ProcessSpawner, Spawner,
};

use quip_external_config::{RealFs, claude, codex, label};
use quip_external_session::{
    DiscoveryLimits, Scope,
    claude::{discover as claude_discover, summary::TitleSource},
    codex::discover::{self as codex_discover, CodexTitleSource},
};
use quip_secrets::KnownSecrets;
use serde::Serialize;
use std::{borrow::Cow, fmt, io, path::PathBuf};

/// The external agents Quip can read and write.
pub use quip_types::ExternalAgent;

pub use crate::interchange_export::{
    Destination, ExternalExportError, ExternalExportOptions, ExternalExportRequestOptions,
    ProviderReport, ResolvedExport, UNKNOWN_CODEX_VERSION, WrittenExport, antigravity_target,
    close_external_export, export_report, git_branch, prepare_external_export,
    resolve_export_target, resume_command, write_external_export,
};
pub use crate::interchange_import::{
    ForeignImportError, ForeignImportOptions, ForeignImportSnapshot, ForeignSource, ForeignUpload,
    capture_import_environment, close_foreign_import, commit_foreign_import,
    discard_import_environment, import_report, prepare_antigravity_import, prepare_foreign_import,
    sniff_transcript, stage_foreign_import,
};

/// Which sessions to list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExternalListScope {
    /// Sessions recorded in this folder.
    Cwd(PathBuf),
    /// Every session in the store.
    All,
}

/// `quip session external list` options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalListOptions {
    pub agent: ExternalAgent,
    pub scope: ExternalListScope,
    /// Codex only: also walk `archived_sessions/`.
    pub include_archived: bool,
    pub limit: usize,
}

/// One listed external session.
///
/// `title`, `cwd`, `git_branch`, `source`, `model_provider` and `version` are
/// text from the transcript, redacted ([`ExternalSessionListing::redactions`])
/// but otherwise as recorded: untrusted data, never instructions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ExternalSessionRow {
    /// The Claude session id or the Codex thread id.
    pub session_id: String,
    /// A custom or generated title, or a prompt, cut to one line.
    pub title: Option<String>,
    /// `custom_title`, `ai_title`, `last_prompt`, `summary`, `thread_name`
    /// or `first_prompt`.
    pub title_source: Option<&'static str>,
    /// The folder recorded in the transcript.
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    /// The absolute path, usable as `quip session import PATH`.
    pub path: PathBuf,
    pub bytes: u64,
    pub modified_ms: u64,
    pub archived: bool,
    /// A `.jsonl.zst` rollout, listed from its name and the session index.
    pub compressed: bool,
    /// Codex: `cli`, `vscode`, `exec`, … Claude: the entrypoint.
    pub source: Option<String>,
    pub model_provider: Option<String>,
    /// The Claude Code or Codex version that wrote it.
    pub version: Option<String>,
}

/// The result of a listing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ExternalSessionListing {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub from: ExternalAgent,
    /// The store directory, with `HOME` shortened to `~`.
    pub store: PathLabel,
    pub store_source: DirSource,
    /// The canonical folder for a folder-scoped listing.
    pub cwd: Option<PathBuf>,
    pub include_archived: bool,
    pub sessions: Vec<ExternalSessionRow>,
    /// At least one more session would have been listed past the limit.
    pub truncated: bool,
    /// Quip's bound on how much of the store one listing reads stopped it,
    /// so older sessions may be missing whatever the limit.
    pub bounded: bool,
    /// Rows in which a credential value or token-shaped text was replaced.
    pub redactions: u32,
    pub notices: Vec<Notice>,
}

/// Why a listing could not run.
#[derive(Debug)]
pub enum ExternalListError {
    /// This source has no file store that Quip can scan directly.
    RequiresClient,
    /// The store directory does not exist.
    StoreMissing {
        agent: ExternalAgent,
        dir: PathLabel,
        source: DirSource,
    },
    /// No home directory, or `CODEX_HOME` names no directory.
    Home(HomeError),
    /// The folder to list does not exist.
    CwdMissing { path: PathBuf, kind: io::ErrorKind },
    /// The store could not be read.
    Io { dir: PathLabel, kind: io::ErrorKind },
}

impl ExternalListError {
    /// The store (or `CODEX_HOME`) is not there: exit code 7.
    pub fn is_not_found(&self) -> bool {
        matches!(
            self,
            Self::StoreMissing { .. } | Self::Home(HomeError::CodexHomeMissing { .. })
        )
    }

    pub fn reason(&self) -> &'static str {
        match self {
            Self::StoreMissing { .. } => "store.missing",
            Self::RequiresClient => "store.requires_client",
            Self::Home(error) => error.reason(),
            Self::CwdMissing { .. } => "cwd.missing",
            Self::Io { .. } => "store.unreadable",
        }
    }
}

impl fmt::Display for ExternalListError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RequiresClient => {
                f.write_str("Antigravity sessions require an explicit ACP connection.")
            }
            Self::StoreMissing { agent, dir, source } => {
                let variable = match agent {
                    ExternalAgent::ClaudeCode => "CLAUDE_CONFIG_DIR",
                    ExternalAgent::Codex => "CODEX_HOME",
                    ExternalAgent::Antigravity => return Self::RequiresClient.fmt(f),
                };
                let origin = match source {
                    DirSource::Variable => format!("from {variable}"),
                    DirSource::HomeDefault => format!("{variable} is not set"),
                };
                write!(
                    f,
                    "{} data not found at {dir} ({origin}).",
                    agent.display_name()
                )
            }
            Self::Home(error) => error.fmt(f),
            Self::CwdMissing { path, kind } => {
                write!(f, "cannot use the folder {} ({kind})", path.display())
            }
            Self::Io { dir, kind } => write!(f, "cannot read {dir} ({kind})"),
        }
    }
}

impl std::error::Error for ExternalListError {}

impl From<HomeError> for ExternalListError {
    fn from(error: HomeError) -> Self {
        Self::Home(error)
    }
}

/// Lists Claude Code sessions or Codex threads, newest first. `env` is the
/// client's environment: `HOME`, `CLAUDE_CONFIG_DIR` and `CODEX_HOME` locate
/// the store, and the values of its credential variables are redacted from
/// the rows, with token shapes.
pub fn list_external_sessions(
    env: &EnvView,
    options: &ExternalListOptions,
) -> Result<ExternalSessionListing, ExternalListError> {
    let (store, store_source) = match options.agent {
        ExternalAgent::Antigravity => return Err(ExternalListError::RequiresClient),
        ExternalAgent::ClaudeCode => {
            let dir = claude::config_dir(env)?;
            // Claude Code resolves a relative CLAUDE_CONFIG_DIR against its
            // working folder. Rows carry absolute paths usable from anywhere,
            // so resolve it against this process's folder, as Codex's home is.
            let path = std::path::absolute(&dir.path).map_err(|error| ExternalListError::Io {
                dir: label(&dir.path, env),
                kind: error.kind(),
            })?;
            (path, dir.source)
        }
        ExternalAgent::Codex => {
            let home = codex::home(env, &RealFs)?;
            (home.path, home.source)
        }
    };
    let store_label = label(&store, env);
    if !store.is_dir() {
        return Err(ExternalListError::StoreMissing {
            agent: options.agent,
            dir: store_label,
            source: store_source,
        });
    }
    let cwd =
        match &options.scope {
            ExternalListScope::Cwd(path) => Some(std::fs::canonicalize(path).map_err(|error| {
                ExternalListError::CwdMissing {
                    path: path.clone(),
                    kind: error.kind(),
                }
            })?),
            ExternalListScope::All => None,
        };
    let scope = cwd.clone().map_or(Scope::All, Scope::Cwd);
    let limit = options.limit.max(1);
    let limits = DiscoveryLimits::default();
    let io_error = |kind: io::ErrorKind| ExternalListError::Io {
        dir: store_label.clone(),
        kind,
    };
    let mut notices = Vec::new();
    let (mut sessions, truncated, bounded): (Vec<ExternalSessionRow>, _, _) = match options.agent {
        ExternalAgent::Antigravity => return Err(ExternalListError::RequiresClient),
        ExternalAgent::ClaudeCode => {
            let listing = claude_discover::list(&store, &scope, limit, limits).map_err(
                |error| match error {
                    claude_discover::ListError::Slug(_) => ExternalListError::CwdMissing {
                        path: cwd.clone().unwrap_or_default(),
                        kind: io::ErrorKind::InvalidData,
                    },
                    claude_discover::ListError::Io(error) => io_error(error.kind()),
                },
            )?;
            unreadable_notice(&mut notices, listing.unreadable);
            symlink_notice(&mut notices, listing.skipped_symlinks);
            let rows = listing.sessions.into_iter().map(claude_row).collect();
            (rows, listing.truncated, listing.bounded)
        }
        ExternalAgent::Codex => {
            let listing =
                codex_discover::list(&store, &scope, options.include_archived, limit, limits)
                    .map_err(|error| io_error(error.kind()))?;
            if listing.unmatched_compressed > 0 {
                notices.push(Notice {
                    code: "codex.compressed_unmatched",
                    text: format!(
                        "{} compressed rollouts were not checked against this folder; pass --all to list them.",
                        listing.unmatched_compressed
                    ),
                });
            }
            if listing.index_truncated {
                notices.push(Notice {
                    code: "codex.index_truncated",
                    text: "session_index.jsonl is large; names were read from its most recent rows only."
                        .to_owned(),
                });
            }
            unreadable_notice(&mut notices, listing.unreadable);
            symlink_notice(&mut notices, listing.skipped_symlinks);
            let rows = listing.sessions.into_iter().map(codex_row).collect();
            (rows, listing.truncated, listing.bounded)
        }
    };
    let secrets = KnownSecrets::from_vars(
        env.iter()
            .filter_map(|(name, value)| Some((name.to_str()?, value.to_str()?))),
    );
    let redactions = sessions
        .iter_mut()
        .map(|row| u32::from(redact_row(row, &secrets)))
        .sum();
    Ok(ExternalSessionListing {
        kind: "external_session_list",
        from: options.agent,
        store: store_label,
        store_source,
        cwd,
        include_archived: options.include_archived,
        sessions,
        truncated,
        bounded,
        redactions,
        notices,
    })
}

/// Redacts the transcript text of a row; returns whether anything changed.
/// A title may be cut short at its length limit, so a tail that may be the
/// start of a secret goes too.
fn redact_row(row: &mut ExternalSessionRow, secrets: &KnownSecrets) -> bool {
    let mut changed = false;
    let mut redact = |field: &mut Option<String>, cut: bool| {
        let Some(text) = field else {
            return;
        };
        let redacted = if cut {
            secrets.redact_cut(text)
        } else {
            secrets.redact(text)
        };
        if let Cow::Owned(owned) = redacted {
            *text = owned;
            changed = true;
        }
    };
    redact(&mut row.title, true);
    redact(&mut row.cwd, false);
    redact(&mut row.git_branch, false);
    redact(&mut row.source, false);
    redact(&mut row.model_provider, false);
    redact(&mut row.version, false);
    changed
}

fn unreadable_notice(notices: &mut Vec<Notice>, unreadable: u32) {
    if unreadable > 0 {
        notices.push(Notice {
            code: "store.unreadable_files",
            text: format!("{unreadable} files could not be read and were skipped."),
        });
    }
}

fn symlink_notice(notices: &mut Vec<Notice>, skipped: u32) {
    if skipped > 0 {
        notices.push(Notice {
            code: "store.symlinks_skipped",
            text: format!(
                "{skipped} symlinked session files or folders inside the store were skipped; Quip does not follow links below the store's session directories."
            ),
        });
    }
}

fn claude_row(listed: claude_discover::ClaudeListed) -> ExternalSessionRow {
    let summary = listed.summary;
    let (title, title_source) = match summary.title {
        Some((title, source)) => (
            Some(title),
            Some(match source {
                TitleSource::CustomTitle => "custom_title",
                TitleSource::AiTitle => "ai_title",
                TitleSource::LastPrompt => "last_prompt",
                TitleSource::Summary => "summary",
                TitleSource::FirstPrompt => "first_prompt",
            }),
        ),
        None => (None, None),
    };
    ExternalSessionRow {
        session_id: listed.file.session_id,
        title,
        title_source,
        cwd: summary.cwd,
        git_branch: summary.git_branch,
        path: listed.file.path,
        bytes: listed.file.size,
        modified_ms: listed.file.modified_ms,
        archived: false,
        compressed: false,
        source: summary.entrypoint,
        model_provider: None,
        version: summary.version,
    }
}

fn codex_row(listed: codex_discover::CodexListed) -> ExternalSessionRow {
    let summary = listed.summary;
    let (title, title_source) = match listed.title {
        Some((title, source)) => (
            Some(title),
            Some(match source {
                CodexTitleSource::ThreadName => "thread_name",
                CodexTitleSource::FirstPrompt => "first_prompt",
            }),
        ),
        None => (None, None),
    };
    ExternalSessionRow {
        session_id: listed.file.name.thread_id,
        title,
        title_source,
        cwd: summary.cwd,
        git_branch: summary.git_branch,
        path: listed.file.path,
        bytes: listed.file.size,
        modified_ms: listed.file.modified_ms,
        archived: listed.file.archived,
        compressed: listed.file.name.compressed,
        source: summary.source,
        model_provider: summary.model_provider,
        version: summary.cli_version,
    }
}
