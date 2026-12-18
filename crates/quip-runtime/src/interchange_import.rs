//! Client half of Claude Code and Codex imports.
//!
//! The client finds the transcript, reads a snapshot of it up to its last
//! complete line (a compressed rollout whole), decides the chat's folder,
//! collects Claude tool-result sidecars from the session's own layout, and
//! uploads everything as one bundle. The daemon converts and commits it; it
//! never opens a path from the transcript.

use crate::{
    Client, EnvironmentStore, RuntimeError, RuntimePaths,
    interchange_client::{EnvView, ExternalListError, Notice, PathLabel},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use quip_external_config::{RealFs, claude as claude_config, codex as codex_config, label};
use quip_external_session::{
    DiscoveryLimits,
    bundle::{
        self, BundleAgent, BundleHeader, Encoding, MAX_TRANSCRIPT_BYTES, Sidecar, Transcript,
        TranscriptSource,
    },
    claude::{self, discover as claude_discover, read as claude_read, sidecars},
    codex::{discover as codex_discover, filename::parse_rollout_file_name, read as codex_read},
    lines::{self, LineLimits},
    recorded_cwd_matches, scan,
};
use quip_types::*;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    fmt,
    io::{self, Read},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

/// Which transcript `quip session import --from` imports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ForeignSource {
    /// A Claude session id or a Codex thread id, looked up in the store.
    SessionId(String),
    /// The newest session recorded in the current folder.
    Latest,
    /// A transcript file.
    Path(PathBuf),
}

/// `quip session import --from claude|codex` options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignImportOptions {
    pub agent: ExternalAgent,
    pub source: ForeignSource,
    /// `--cwd`: the folder the chat runs in.
    pub cwd: Option<PathBuf>,
    /// `--use-recorded-cwd`: run in the folder the transcript records.
    pub use_recorded_cwd: bool,
    pub fit: FitMode,
    pub policy: FitPolicy,
}

/// Why an import could not start or finish.
#[derive(Debug)]
pub enum ForeignImportError {
    /// No such store, session or file: exit code 7.
    NotFound(String),
    /// The import cannot be done as asked: exit code 3.
    Refused(String),
    /// The store could not be read.
    Store(ExternalListError),
    Runtime(RuntimeError),
}

impl ForeignImportError {
    pub fn is_not_found(&self) -> bool {
        match self {
            Self::NotFound(_) => true,
            Self::Store(error) => error.is_not_found(),
            Self::Runtime(RuntimeError::Remote(error)) => error.code == ErrorCode::NotFound,
            _ => false,
        }
    }

    /// The transcript or the daemon refused the import as asked.
    pub fn is_refused(&self) -> bool {
        match self {
            Self::Refused(_) => true,
            Self::Runtime(RuntimeError::Remote(error)) => {
                matches!(error.code, ErrorCode::InvalidRequest | ErrorCode::Conflict)
            }
            _ => false,
        }
    }
}

impl fmt::Display for ForeignImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(message) | Self::Refused(message) => f.write_str(message),
            Self::Store(error) => error.fmt(f),
            Self::Runtime(RuntimeError::Remote(error)) => f.write_str(&error.message),
            Self::Runtime(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ForeignImportError {}

impl From<RuntimeError> for ForeignImportError {
    fn from(error: RuntimeError) -> Self {
        Self::Runtime(error)
    }
}

impl From<io::Error> for ForeignImportError {
    fn from(error: io::Error) -> Self {
        Self::Runtime(RuntimeError::Io(error))
    }
}

fn refused(message: impl Into<String>) -> ForeignImportError {
    ForeignImportError::Refused(message.into())
}

/// A transcript read and framed for upload. Nothing has reached the daemon.
#[derive(Clone, Debug)]
pub struct ForeignUpload {
    pub agent: ExternalAgent,
    /// The Claude session id or the Codex thread id.
    pub session_id: String,
    /// The transcript file, canonical.
    pub path: PathBuf,
    /// The folder the transcript records, when the client could read it.
    pub recorded_cwd: Option<String>,
    pub cwd: String,
    pub cwd_source: CwdSource,
    /// Tool-result sidecars uploaded with a Claude session.
    pub sidecars: usize,
    /// Sidecars that exist but were not read.
    pub skipped_sidecars: u32,
    /// What the user should know before the daemon converts anything.
    pub notices: Vec<Notice>,
    fit: FitMode,
    policy: FitPolicy,
    /// `--use-recorded-cwd` for a compressed rollout, whose folder only the
    /// daemon can read.
    recorded_after_inspect: bool,
    header: BundleHeader,
    transcript: Transcript<'static>,
    sidecar_files: Vec<Sidecar<'static>>,
}

impl ForeignUpload {
    /// The bundle's size in bytes.
    pub fn bundle_bytes(&self) -> io::Result<u64> {
        Ok(self.encoded()?.length)
    }

    fn encoded(&self) -> io::Result<bundle::EncodedBundle<'_>> {
        bundle::encode(&self.header, &self.transcript, &self.sidecar_files)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))
    }
}

fn agent_of(agent: ExternalAgent) -> BundleAgent {
    match agent {
        ExternalAgent::ClaudeCode => BundleAgent::ClaudeCode,
        ExternalAgent::Codex => BundleAgent::Codex,
        ExternalAgent::Antigravity => BundleAgent::Antigravity,
    }
}

fn utf8_dir(path: &Path) -> Result<String, ForeignImportError> {
    canonical_dir(path).map_err(ForeignImportError::Refused)
}

/// `path` as an existing canonical UTF-8 folder, or why it cannot be used.
pub(crate) fn canonical_dir(path: &Path) -> Result<String, String> {
    let canonical = std::fs::canonicalize(path)
        .map_err(|error| format!("cannot use the folder {} ({error})", path.display()))?;
    if !canonical.is_dir() {
        return Err(format!("{} is not a folder", path.display()));
    }
    canonical
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("{} is not a UTF-8 path", path.display()))
}

/// The agent's store directory, absolute, which must exist: the Claude
/// configuration directory or the Codex home.
pub(crate) fn store_dir(
    env: &EnvView,
    agent: ExternalAgent,
) -> Result<(PathBuf, PathLabel), ExternalListError> {
    let (path, source) = match agent {
        ExternalAgent::Antigravity => return Err(ExternalListError::RequiresClient),
        ExternalAgent::ClaudeCode => {
            let dir = claude_config::config_dir(env)?;
            let path = std::path::absolute(&dir.path).map_err(|error| ExternalListError::Io {
                dir: label(&dir.path, env),
                kind: error.kind(),
            })?;
            (path, dir.source)
        }
        ExternalAgent::Codex => {
            let home = codex_config::home(env, &RealFs)?;
            (home.path, home.source)
        }
    };
    let shown = label(&path, env);
    if !path.is_dir() {
        return Err(ExternalListError::StoreMissing {
            agent,
            dir: shown,
            source,
        });
    }
    Ok((path, shown))
}

/// The transcript file the options name.
fn locate(
    env: &EnvView,
    options: &ForeignImportOptions,
    client_cwd: &Path,
) -> Result<PathBuf, ForeignImportError> {
    let limits = DiscoveryLimits::default();
    if let ForeignSource::Path(path) = &options.source {
        let absolute = std::path::absolute(path).unwrap_or_else(|_| path.clone());
        return match std::fs::canonicalize(&absolute) {
            Ok(path) => Ok(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Err(
                ForeignImportError::NotFound(format!("File not found: {}", absolute.display())),
            ),
            Err(error) => Err(refused(format!(
                "cannot read {} ({error})",
                absolute.display()
            ))),
        };
    }
    let name = options.agent.display_name();
    let (store, store_label) = store_dir(env, options.agent).map_err(ForeignImportError::Store)?;
    let found = match (&options.source, options.agent) {
        (ForeignSource::SessionId(id), ExternalAgent::ClaudeCode) => {
            claude_discover::find_by_id(&store, id, limits)?.map(|found| found.newest.path)
        }
        (ForeignSource::SessionId(id), ExternalAgent::Codex) => {
            codex_discover::find_by_id(&store, id, true, limits)?.map(|found| found.newest.path)
        }
        (ForeignSource::Latest, ExternalAgent::ClaudeCode) => {
            claude_discover::latest_for_cwd(&store, client_cwd, limits)
                .map_err(|error| refused(error.to_string()))?
                .map(|listed| listed.file.path)
        }
        (ForeignSource::Latest, ExternalAgent::Codex) => {
            codex_discover::latest_for_cwd(&store, client_cwd, false, limits)?
                .map(|listed| listed.file.path)
        }
        (_, ExternalAgent::Antigravity) => {
            return Err(refused("Use the Antigravity CLI to read the session."));
        }
        (ForeignSource::Path(_), _) => unreachable!("paths are handled above"),
    };
    let found = found.ok_or_else(|| {
        ForeignImportError::NotFound(match &options.source {
            ForeignSource::SessionId(id) => format!("No {name} session {id} in {store_label}."),
            _ => format!("No {name} session is recorded in {}.", client_cwd.display()),
        })
    })?;
    // The ledger knows a source by its canonical path's digest, so a store
    // reached through a link names the same file as the file's real path.
    std::fs::canonicalize(&found)
        .map_err(|error| refused(format!("cannot read {} ({error})", found.display())))
}

/// The external id a transcript file stands for.
fn session_id_of(
    agent: ExternalAgent,
    path: &Path,
    head_thread: Option<&str>,
) -> Result<String, ForeignImportError> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let id = match agent {
        ExternalAgent::Antigravity => return Err(refused("Antigravity requires a session ID.")),
        ExternalAgent::ClaudeCode => name.strip_suffix(".jsonl").map(str::to_owned),
        ExternalAgent::Codex => parse_rollout_file_name(name)
            .map(|parsed| parsed.thread_id)
            .or_else(|| head_thread.map(str::to_owned)),
    };
    id.filter(|id| bundle::is_sidecar_id(id)).ok_or_else(|| {
        refused(format!(
            "{} does not name a {} session; expected {}",
            path.display(),
            agent.display_name(),
            match agent {
                ExternalAgent::Antigravity => "a session ID",
                ExternalAgent::ClaudeCode => "<session id>.jsonl",
                ExternalAgent::Codex => "rollout-<time>-<thread id>.jsonl[.zst]",
            }
        ))
    })
}

/// Whether the folder Claude Code stored a transcript under is the slug of
/// the folder it records.
fn stored_under_recorded(transcript: &Path, recorded: &str) -> bool {
    let Some(stored) = transcript
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
    else {
        return false;
    };
    let mut slugs = vec![claude::slug_for(recorded)];
    if let Ok(Some(canonical)) =
        std::fs::canonicalize(recorded).map(|path| path.to_str().map(str::to_owned))
    {
        slugs.push(claude::slug_for(&canonical));
    }
    slugs.iter().any(|slug| {
        if slug.len() <= claude::MAX_SLUG_LEN {
            stored == slug
        } else {
            stored
                .strip_prefix(&slug[..claude::MAX_SLUG_LEN])
                .is_some_and(|rest| rest.len() > 1 && rest.starts_with('-'))
        }
    })
}

/// Finds and reads the transcript, decides the chat's folder and frames the
/// upload. `client_cwd` is the folder `quip` runs in.
pub fn prepare_foreign_import(
    env: &EnvView,
    options: &ForeignImportOptions,
    client_cwd: &Path,
) -> Result<ForeignUpload, ForeignImportError> {
    if options.agent == ExternalAgent::Antigravity {
        return Err(refused("Antigravity imports require a session replay."));
    }
    let client = utf8_dir(client_cwd)?;
    let path = locate(env, options, Path::new(&client))?;
    let (file, metadata) = scan::open_regular(&path)
        .map_err(|error| refused(format!("cannot read {} ({error})", path.display())))?;
    let size = metadata.len();
    if size > MAX_TRANSCRIPT_BYTES {
        return Err(refused(format!(
            "{} is larger than {} MiB",
            path.display(),
            MAX_TRANSCRIPT_BYTES / (1024 * 1024)
        )));
    }
    let compressed = path
        .file_name()
        .is_some_and(|name| name.as_bytes().ends_with(b".zst"));
    if compressed && options.agent == ExternalAgent::ClaudeCode {
        return Err(refused("Claude Code sessions are never compressed"));
    }
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(size).read_to_end(&mut bytes)?;
    if !compressed {
        bytes.truncate(lines::snapshot_len(&bytes));
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Err(refused(format!("{} has no complete lines", path.display())));
        }
        let limits = LineLimits::default();
        let count = bytes.iter().filter(|byte| **byte == b'\n').count();
        if count > limits.max_lines {
            return Err(refused(format!(
                "the transcript has more than {} lines",
                limits.max_lines
            )));
        }
    }
    let limits = LineLimits::default();
    let (head_thread, recorded) = match (options.agent, compressed) {
        (ExternalAgent::ClaudeCode, _) => (None, claude_read::recorded_cwd(&bytes, limits)),
        (ExternalAgent::Codex, false) => codex_read::recorded_head(&bytes, limits),
        (ExternalAgent::Codex, true) => (None, None),
        (ExternalAgent::Antigravity, _) => {
            return Err(refused("Antigravity requires a session replay."));
        }
    };
    let session_id = session_id_of(options.agent, &path, head_thread.as_deref())?;
    let mut notices = Vec::new();
    let mut recorded_after_inspect = false;
    let (cwd, cwd_source) = if let Some(flag) = &options.cwd {
        (utf8_dir(flag)?, CwdSource::Flag)
    } else if options.use_recorded_cwd {
        match &recorded {
            None if compressed => {
                recorded_after_inspect = true;
                (client.clone(), CwdSource::Client)
            }
            None => return Err(refused("the transcript records no folder")),
            Some(recorded) => {
                if !Path::new(recorded).is_dir() {
                    return Err(refused(format!(
                        "the recorded folder {recorded} does not exist here"
                    )));
                }
                if options.agent == ExternalAgent::ClaudeCode
                    && !stored_under_recorded(&path, recorded)
                {
                    return Err(refused(
                        "the recorded folder does not match where the transcript is stored",
                    ));
                }
                (recorded.clone(), CwdSource::RecordedExplicit)
            }
        }
    } else if recorded_cwd_matches(recorded.as_deref(), Path::new(&client)) {
        (
            recorded.clone().expect("a matching folder is recorded"),
            CwdSource::RecordedMatch,
        )
    } else {
        (client.clone(), CwdSource::Client)
    };
    let (sidecar_files, skipped) = match options.agent {
        ExternalAgent::ClaudeCode => {
            let collected = sidecars::collect(&path, &session_id, &bytes)?;
            let files = collected
                .sidecars
                .into_iter()
                .map(|(id, bytes)| Sidecar {
                    id,
                    bytes: Cow::Owned(bytes),
                })
                .collect::<Vec<_>>();
            (files, collected.skipped)
        }
        ExternalAgent::Codex | ExternalAgent::Antigravity => (Vec::new(), 0),
    };
    if skipped > 0 {
        notices.push(Notice {
            code: "sidecars.skipped",
            text: format!(
                "{skipped} saved tool outputs were not read: they are links, not regular files, or past the upload limits."
            ),
        });
    }
    let consumed = bytes.len() as u64;
    let transcript = Transcript {
        source: TranscriptSource {
            source_file: shown_name(&path),
            source_path_sha256: hex(&Sha256::digest(path.as_os_str().as_bytes())),
            source_size: size,
            consumed_bytes: consumed,
            mtime_ms: scan::modified_ms(&metadata),
        },
        encoding: if compressed {
            Encoding::Zstd
        } else {
            Encoding::Identity
        },
        bytes: Cow::Owned(bytes),
    };
    let upload = ForeignUpload {
        agent: options.agent,
        session_id: session_id.clone(),
        path,
        recorded_cwd: recorded,
        cwd,
        cwd_source,
        sidecars: sidecar_files.len(),
        skipped_sidecars: skipped,
        notices,
        fit: options.fit,
        policy: options.policy,
        recorded_after_inspect,
        header: BundleHeader {
            agent: agent_of(options.agent),
            external_session_id: session_id,
            created_by: format!("quip {}", env!("CARGO_PKG_VERSION")),
        },
        transcript,
        sidecar_files,
    };
    // Refuse what the daemon would refuse before sending anything.
    upload
        .encoded()
        .map_err(|error| refused(error.to_string()))?;
    Ok(upload)
}

/// Frame an explicit session/load replay. The CLI has already confirmed
/// use of the workspace. A user's destination override cannot redirect ACP.
pub fn prepare_antigravity_import(
    options: &ForeignImportOptions,
    workspace: &Path,
    bytes: Vec<u8>,
) -> Result<ForeignUpload, ForeignImportError> {
    let ForeignSource::SessionId(id) = &options.source else {
        return Err(refused("Antigravity requires an explicit session ID."));
    };
    let recorded = utf8_dir(workspace)?;
    let replay =
        quip_external_session::antigravity::decode(&bytes).map_err(|e| refused(e.to_string()))?;
    if options.agent != ExternalAgent::Antigravity
        || &replay.session_id != id
        || replay.cwd != recorded
    {
        return Err(refused(
            "Antigravity returned a different session or workspace.",
        ));
    }
    drop(replay);
    let (cwd, cwd_source) = if let Some(dir) = &options.cwd {
        (utf8_dir(dir)?, CwdSource::Flag)
    } else {
        (
            recorded.clone(),
            if options.use_recorded_cwd {
                CwdSource::RecordedExplicit
            } else {
                CwdSource::RecordedMatch
            },
        )
    };
    let size = bytes.len() as u64;
    let file = format!("antigravity-{id}.jsonl");
    let upload = ForeignUpload {
        agent: ExternalAgent::Antigravity,
        session_id: id.clone(),
        path: workspace.to_owned(),
        recorded_cwd: Some(recorded.clone()),
        cwd, cwd_source,
        sidecars: 0,
        skipped_sidecars: 0,
        notices: vec![Notice {
            code: "antigravity.replay",
            text: "Only replayed messages and displayed tool results are available. Attachments, private reasoning, raw tool data and account metadata are omitted.".into(),
        }],
        fit: options.fit,
        policy: options.policy,
        recorded_after_inspect: false,
        header: BundleHeader {
            agent: BundleAgent::Antigravity,
            external_session_id: id.clone(),
            created_by: format!("quip {}", env!("CARGO_PKG_VERSION")),
        },
        transcript: Transcript {
            source: TranscriptSource {
                source_file: file,
                source_path_sha256: hex(&Sha256::digest(recorded.as_bytes())),
                source_size: size,
                consumed_bytes: size,
                mtime_ms: 0,
            },
            encoding: Encoding::Identity,
            bytes: Cow::Owned(bytes),
        },
        sidecar_files: Vec::new(),
    };
    upload.encoded().map_err(|e| refused(e.to_string()))?;
    Ok(upload)
}

fn hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The transcript's basename as the import records it: valid UTF-8 with
/// control characters replaced, within 255 bytes. The ledger identifies the
/// file by its path's digest, so the name is only shown.
fn shown_name(path: &Path) -> String {
    let name: String = path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default()
        .chars()
        .map(|character| {
            if character.is_control() {
                char::REPLACEMENT_CHARACTER
            } else {
                character
            }
        })
        .collect();
    let mut end = name.len().min(255);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name[..end].to_owned()
}

async fn transfer(
    client: &mut Client,
    action: SessionTransferAction,
) -> Result<SessionTransferResult, ForeignImportError> {
    match client
        .request(ClientAction::SessionTransfer(Box::new(action)))
        .await?
    {
        ServerResult::SessionTransfer(result) => Ok(*result),
        _ => Err(
            RuntimeError::State("daemon returned an unexpected transfer response".into()).into(),
        ),
    }
}

async fn send(
    client: &mut Client,
    offset: &mut u64,
    chunk: &mut Vec<u8>,
) -> Result<(), ForeignImportError> {
    if chunk.is_empty() {
        return Ok(());
    }
    let action = SessionTransferAction::Write {
        offset: *offset,
        base64: STANDARD.encode(&chunk[..]),
    };
    transfer(client, action).await?;
    *offset += chunk.len() as u64;
    chunk.clear();
    Ok(())
}

async fn inspect(
    client: &mut Client,
    upload: &ForeignUpload,
    cwd: String,
    cwd_source: CwdSource,
    reported: Option<String>,
    environment: Option<EnvironmentId>,
) -> Result<ForeignImportPreview, ForeignImportError> {
    let action = SessionTransferAction::InspectForeign(Box::new(ForeignInspect {
        cwd,
        cwd_source,
        reported_recorded_cwd: reported,
        environment,
        fit: upload.fit,
        policy: upload.policy,
    }));
    match transfer(client, action).await? {
        SessionTransferResult::Inspected(preview) => {
            preview.foreign.map(|preview| *preview).ok_or_else(|| {
                RuntimeError::State("daemon returned an import preview without its details".into())
                    .into()
            })
        }
        _ => Err(RuntimeError::State("daemon returned an unexpected import preview".into()).into()),
    }
}

/// Uploads the bundle and has the daemon convert it. `environment` is the
/// snapshot the new chat will bind, whose credential values are redacted
/// from the history; a dry run passes `None`. The upload stays staged on
/// this connection for [`commit_foreign_import`].
pub async fn stage_foreign_import(
    client: &mut Client,
    upload: &ForeignUpload,
    environment: Option<EnvironmentId>,
) -> Result<ForeignImportPreview, ForeignImportError> {
    let encoded = upload.encoded()?;
    if encoded.length > MAX_SESSION_EXPORT_BYTES {
        return Err(refused(format!(
            "the upload is larger than {} MiB",
            MAX_SESSION_EXPORT_BYTES / (1024 * 1024)
        )));
    }
    transfer(
        client,
        SessionTransferAction::BeginImport {
            length: encoded.length,
        },
    )
    .await?;
    let mut offset = 0_u64;
    let mut chunk = Vec::with_capacity(SESSION_TRANSFER_CHUNK_BYTES);
    for part in &encoded.parts {
        let mut rest: &[u8] = part;
        while !rest.is_empty() {
            let room = SESSION_TRANSFER_CHUNK_BYTES - chunk.len();
            let (now, later) = rest.split_at(room.min(rest.len()));
            chunk.extend_from_slice(now);
            rest = later;
            if chunk.len() == SESSION_TRANSFER_CHUNK_BYTES {
                send(client, &mut offset, &mut chunk).await?;
            }
        }
    }
    send(client, &mut offset, &mut chunk).await?;
    let preview = inspect(
        client,
        upload,
        upload.cwd.clone(),
        upload.cwd_source,
        upload.recorded_cwd.clone(),
        environment,
    )
    .await?;
    if !upload.recorded_after_inspect {
        return Ok(preview);
    }
    // Only the daemon reads a compressed rollout, so its folder is known now.
    let Some(recorded) = preview.recorded_cwd.clone() else {
        return Err(refused("the transcript records no folder"));
    };
    if !Path::new(&recorded).is_dir() {
        return Err(refused(format!(
            "the recorded folder {recorded} does not exist here"
        )));
    }
    inspect(
        client,
        upload,
        recorded.clone(),
        CwdSource::RecordedExplicit,
        Some(recorded),
        environment,
    )
    .await
}

/// Creates the chat a preview describes, bound to `environment`. Importing
/// bytes that were imported before returns that chat and needs none.
pub async fn commit_foreign_import(
    client: &mut Client,
    preview: &ForeignImportPreview,
    environment: Option<EnvironmentId>,
) -> Result<ForeignImportReceipt, ForeignImportError> {
    let unchanged = matches!(preview.status, ReimportStatus::Unchanged { .. });
    let commit = ForeignImportCommit {
        command_id: CommandId::new(),
        prepared_key: preview.prepared_key.clone(),
        environment: if unchanged { None } else { environment },
        cwd: preview.cwd.clone(),
        cwd_source: preview.cwd_source,
    };
    match transfer(
        client,
        SessionTransferAction::CommitForeign(Box::new(commit)),
    )
    .await?
    {
        SessionTransferResult::ImportedForeign(receipt) => Ok(*receipt),
        _ => Err(RuntimeError::State("daemon returned an unexpected import result".into()).into()),
    }
}

/// Discards a staged upload without creating anything.
pub async fn close_foreign_import(client: &mut Client) -> Result<(), ForeignImportError> {
    transfer(client, SessionTransferAction::Close).await?;
    Ok(())
}

/// A snapshot for an import that may be cancelled before confirmation or
/// lose its reply after commit. Drops the file only when no chat can use it.
pub struct ForeignImportSnapshot<'a> {
    paths: &'a RuntimePaths,
    id: EnvironmentId,
    keep: bool,
}

impl<'a> ForeignImportSnapshot<'a> {
    pub fn capture(paths: &'a RuntimePaths) -> Result<Self, RuntimeError> {
        Ok(Self {
            paths,
            id: capture_import_environment(paths)?,
            keep: false,
        })
    }

    /// Pass this to staging so the daemon can redact credential values.
    pub fn id(&self) -> EnvironmentId {
        self.id
    }

    pub async fn commit(
        mut self,
        client: &mut Client,
        preview: &ForeignImportPreview,
    ) -> Result<ForeignImportReceipt, ForeignImportError> {
        // A task cancelled during the request can lose a successful reply.
        // An unchanged import never sends this snapshot at all.
        self.keep = !matches!(preview.status, ReimportStatus::Unchanged { .. });
        let result = commit_foreign_import(client, preview, Some(self.id)).await;
        match &result {
            Ok(receipt) => self.keep = receipt.applied,
            Err(ForeignImportError::Runtime(RuntimeError::Remote(error)))
                if !matches!(error.code, ErrorCode::Busy | ErrorCode::Internal)
                    || is_shutdown_refusal(error) =>
            {
                self.keep = false
            }
            _ => {}
        }
        result
    }
}

impl Drop for ForeignImportSnapshot<'_> {
    fn drop(&mut self) {
        if !self.keep {
            let _ = discard_import_environment(self.paths, self.id);
        }
    }
}

/// Captures this process's environment for a new import's chat.
pub fn capture_import_environment(paths: &RuntimePaths) -> Result<EnvironmentId, RuntimeError> {
    EnvironmentStore::open(&paths.state)?.capture_current()
}

/// Removes a snapshot captured for an import that was not committed.
pub fn discard_import_environment(
    paths: &RuntimePaths,
    id: EnvironmentId,
) -> Result<(), RuntimeError> {
    EnvironmentStore::open(&paths.state)?.discard(id)
}

fn status_name(status: &ReimportStatus) -> &'static str {
    match status {
        ReimportStatus::New => "new",
        ReimportStatus::Unchanged { .. } => "unchanged",
        ReimportStatus::EarlierImportExists { .. } => "earlier_import_exists",
    }
}

/// The JSON report of an import or a dry run.
pub fn import_report(
    upload: &ForeignUpload,
    preview: &ForeignImportPreview,
    receipt: Option<&ForeignImportReceipt>,
) -> Value {
    let chat = receipt
        .map(|receipt| receipt.session.id)
        .or(match preview.status {
            ReimportStatus::Unchanged { session } => Some(session),
            _ => None,
        });
    let mut notices: Vec<String> = upload
        .notices
        .iter()
        .map(|notice| notice.text.clone())
        .collect();
    notices.extend(preview.notices.iter().cloned());
    let mut report = json!({
        "type": "import_result",
        "applied": receipt.is_some_and(|receipt| receipt.applied),
        "chat_id": chat,
        "source": {
            "agent": preview.agent,
            "session_id": preview.external_session_id,
            "file": preview.source_file,
            "status": status_name(&preview.status),
            "turns": preview.turns,
            "entries": preview.entries,
            "materialized_from_turn": preview.materialized_from_turn,
            "sidecars": upload.sidecars,
        },
        "cwd": {
            "path": preview.cwd,
            "source": preview.cwd_source,
            "recorded": preview.recorded_cwd,
            "folder_trusted": preview.folder_trusted,
        },
        "fit": preview.fit,
        "read_only": preview.read_only,
        "findings": preview.findings,
        "redactions": preview.redactions,
        "notices": notices,
        "resume": chat.map(|chat| json!(["quip", "--session", chat.to_string()])),
    });
    if receipt.is_none() {
        report["dry_run"] = json!(true);
    }
    report
}

/// Whether a file given to `quip session import FILE` is a Claude Code
/// session or a Codex rollout, judged from its name and first lines. `None`
/// leaves it to the Quip and version 3 session importers.
pub fn sniff_transcript(path: &Path) -> io::Result<Option<ExternalAgent>> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if name.ends_with(".zst") {
        return Ok(Some(ExternalAgent::Codex));
    }
    let Some(head) = scan::read_first_line(path, 1024 * 1024)? else {
        return Ok(None);
    };
    #[derive(serde::Deserialize)]
    struct Probe {
        #[serde(rename = "type")]
        kind: Option<String>,
        #[serde(rename = "sessionId")]
        session_id: Option<Value>,
    }
    let probe = serde_json::from_slice::<Probe>(&head).ok();
    if probe
        .as_ref()
        .is_some_and(|probe| probe.kind.as_deref() == Some("session_meta"))
    {
        return Ok(Some(ExternalAgent::Codex));
    }
    if parse_rollout_file_name(name).is_some() {
        return Ok(Some(ExternalAgent::Codex));
    }
    if probe
        .as_ref()
        .is_some_and(|probe| probe.session_id.is_some())
    {
        return Ok(Some(ExternalAgent::ClaudeCode));
    }
    // A Claude session can open with lines that carry no session id, such
    // as a title or a file-history snapshot; its name is its id.
    let claude_named = name
        .strip_suffix(".jsonl")
        .is_some_and(claude::is_session_id);
    let quip_or_legacy = probe
        .as_ref()
        .and_then(|probe| probe.kind.as_deref())
        .is_some_and(|kind| matches!(kind, "quip_session" | "session"));
    Ok((claude_named && !quip_or_legacy).then_some(ExternalAgent::ClaudeCode))
}
