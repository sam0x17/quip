//! Per-connection staging for chat export and import.
//!
//! The daemon renders exports into, and receives imports into, private files
//! under `<state>/transfers`. A connection owns at most one staged file, which
//! is removed when the transfer ends, fails, or the connection closes. File
//! paths and environment values never cross the protocol: the client reads or
//! writes its own files and captures any environment snapshot itself.

use crate::{
    ephemeral::EphemeralChats,
    execution::{protocol, store_error},
    interchange::{self, ForeignServices, ForeignStage},
    interchange_render,
    journal::JournalHandle,
    lifecycle::Activity,
    migration::{FILE_PREFIX, SessionImportError, prepare_legacy_file},
    now_ms,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use quip_store::{
    BlobStore, HtmlHeader, InspectedSessionExport, LegacyImportRequest, PreparedImport,
    SessionImportRequest, Store, inspect_session_export, is_session_export_header,
};
use quip_types::*;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, BufWriter, Read, Write},
    os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::Semaphore;

type Reply<T> = std::result::Result<T, ProtocolError>;

const MAX_LEGACY_FILE_BYTES: u64 = 64 * 1024 * 1024;
const STAGED_SUFFIX: &str = ".transfer";
/// How long the daemon waits for a client's next frame.
const IDLE_CLIENT: std::time::Duration = std::time::Duration::from_secs(60);
/// A client holding a verified import may be waiting for its user to choose a
/// directory, as it is asked when the recorded one is missing.
const IDLE_STAGED_IMPORT: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Create the private staging directory and discard files a crash left behind.
pub(crate) fn prepare_staging(state: &Path) -> std::io::Result<PathBuf> {
    let directory = state.join("transfers");
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&directory)?;
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
    for entry in fs::read_dir(&directory)? {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.ends_with(STAGED_SUFFIX))
        {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(directory)
}

#[derive(Clone)]
pub(crate) struct TransferServices {
    pub(crate) database: PathBuf,
    /// The state directory, whose `environments` hold the snapshots a new
    /// import binds.
    pub(crate) state: PathBuf,
    pub(crate) staging: PathBuf,
    pub(crate) journal: JournalHandle,
    pub(crate) blobs: Arc<BlobStore>,
    pub(crate) ephemeral: EphemeralChats,
    pub(crate) permits: Arc<Semaphore>,
    pub(crate) foreign: ForeignServices,
}

/// A private file that is deleted when dropped.
pub(crate) struct StagedFile {
    id: String,
    path: PathBuf,
    file: File,
}

impl StagedFile {
    pub(crate) fn create(directory: &Path) -> std::io::Result<Self> {
        let id = CommandId::new().to_string();
        let path = directory.join(format!("{id}{STAGED_SUFFIX}"));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        Ok(Self { id, path, file })
    }

    /// A random name, unique to this staged file.
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// Writes `bytes` at the start of the file and flushes them.
    pub(crate) fn write_all(&self, bytes: &[u8]) -> std::io::Result<()> {
        (&self.file).write_all(bytes)?;
        (&self.file).flush()
    }

    pub(crate) fn reader(&self) -> std::io::Result<BufReader<File>> {
        Ok(BufReader::with_capacity(
            256 * 1024,
            File::open(&self.path)?,
        ))
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[derive(Clone)]
struct Verified {
    format: SessionImportFormat,
    sha256: String,
    /// The store's proof that a native export passed every check.
    native: Option<Arc<InspectedSessionExport>>,
}

enum Staged {
    Export {
        file: Arc<StagedFile>,
        length: u64,
    },
    Import {
        file: Arc<StagedFile>,
        expected: u64,
        received: u64,
        verified: Option<Verified>,
        /// A Claude Code or Codex upload after its first inspection.
        foreign: Option<Box<ForeignStage>>,
    },
}

/// The transfer owned by one connection.
#[derive(Default)]
pub(crate) struct Transfer(Option<Staged>);

fn invalid(message: impl Into<String>) -> ProtocolError {
    protocol(ErrorCode::InvalidRequest, message)
}

fn internal(error: impl std::fmt::Display) -> ProtocolError {
    protocol(ErrorCode::Internal, error.to_string())
}

fn import_error(error: SessionImportError) -> ProtocolError {
    match error {
        SessionImportError::Store(error) => store_error(error),
        error @ (SessionImportError::InvalidLegacyFile { .. }
        | SessionImportError::Conversion(_)) => invalid(error.to_string()),
        error => internal(error),
    }
}

fn transfer(result: SessionTransferResult) -> Reply<ServerResult> {
    Ok(ServerResult::SessionTransfer(Box::new(result)))
}

pub(crate) async fn blocking<T: Send + 'static>(
    permits: &Arc<Semaphore>,
    work: impl FnOnce() -> Reply<T> + Send + 'static,
) -> Reply<T> {
    let permit = permits
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| internal("daemon is shutting down"))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(|_| internal("transfer worker stopped"))?
}

/// Which importer a file needs, judged from its first line.
fn detect(reader: impl BufRead) -> Reply<SessionImportFormat> {
    let mut first = Vec::new();
    reader
        .take(64 * 1024)
        .read_until(b'\n', &mut first)
        .map_err(internal)?;
    if is_session_export_header(&first) {
        return Ok(SessionImportFormat::Quip);
    }
    if let Some(agent) = quip_external_session::bundle::sniff(&first) {
        return Ok(interchange::format_of(agent));
    }
    #[derive(serde::Deserialize)]
    struct LegacyHeader<'a> {
        #[serde(rename = "type", borrow)]
        kind: &'a str,
        version: Option<u64>,
    }
    match serde_json::from_slice::<LegacyHeader<'_>>(&first) {
        Ok(LegacyHeader {
            kind: "session",
            version: Some(3),
        }) => Ok(SessionImportFormat::LegacyV3),
        Ok(LegacyHeader {
            kind: "session", ..
        }) => Err(invalid(
            "only version 3 session files can be imported; open the session in the agent that wrote it to upgrade it",
        )),
        _ => Err(invalid(
            "the file is neither a Quip session export nor a version 3 session",
        )),
    }
}

fn read_legacy(file: &StagedFile, length: u64) -> Reply<Vec<u8>> {
    read_legacy_bytes(file.reader().map_err(internal)?, length)
}

fn read_legacy_bytes(reader: impl Read, length: u64) -> Reply<Vec<u8>> {
    if length > MAX_LEGACY_FILE_BYTES {
        return Err(invalid("a session file can be at most 64 MiB"));
    }
    let mut bytes = Vec::with_capacity(length as usize);
    reader
        .take(MAX_LEGACY_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(internal)?;
    if bytes.len() as u64 > MAX_LEGACY_FILE_BYTES {
        return Err(invalid("a session file can be at most 64 MiB"));
    }
    Ok(bytes)
}

fn digest(file: &StagedFile) -> Reply<String> {
    digest_reader(file.reader().map_err(internal)?)
}

fn digest_reader(mut reader: impl BufRead) -> Reply<String> {
    let mut hash = Sha256::new();
    loop {
        let buffer = reader.fill_buf().map_err(internal)?;
        if buffer.is_empty() {
            break;
        }
        hash.update(buffer);
        let consumed = buffer.len();
        reader.consume(consumed);
    }
    Ok(hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

use interchange::valid_cwd;

impl Transfer {
    /// How long the connection that owns this transfer may stay silent.
    pub(crate) fn idle_timeout(&self) -> std::time::Duration {
        match &self.0 {
            Some(Staged::Import {
                verified: Some(_), ..
            })
            | Some(Staged::Import {
                foreign: Some(_), ..
            }) => IDLE_STAGED_IMPORT,
            _ => IDLE_CLIENT,
        }
    }

    /// Drops a cached foreign conversion, as a daemon restart would.
    #[cfg(test)]
    pub(crate) fn forget_conversion(&mut self) {
        if let Some(Staged::Import {
            foreign: Some(stage),
            ..
        }) = &mut self.0
        {
            stage.converted = None;
        }
    }

    pub(crate) async fn handle(
        &mut self,
        services: &TransferServices,
        action: SessionTransferAction,
        activity: Option<Activity>,
    ) -> Reply<ServerResult> {
        match action {
            SessionTransferAction::Export { session_id, format } => {
                self.0 = None;
                if services.ephemeral.contains(session_id).await {
                    return Err(invalid(
                        "ephemeral chats are not saved, so they cannot be exported",
                    ));
                }
                let database = services.database.clone();
                let staging = services.staging.clone();
                let blobs = services.blobs.clone();
                let (file, summary) = blocking(&services.permits, move || {
                    let file = StagedFile::create(&staging).map_err(internal)?;
                    let store = Store::open_snapshot(&database).map_err(store_error)?;
                    let mut writer = BufWriter::with_capacity(256 * 1024, &file.file);
                    let summary = match format {
                        SessionExportFormat::Html => {
                            store.export_session_html(session_id, &blobs, &mut writer, now_ms())
                        }
                        SessionExportFormat::Jsonl => {
                            store.export_session_jsonl(session_id, &blobs, &mut writer, now_ms())
                        }
                    }
                    .map_err(store_error)?;
                    writer.flush().map_err(internal)?;
                    drop(writer);
                    Ok((file, summary))
                })
                .await?;
                self.0 = Some(Staged::Export {
                    file: Arc::new(file),
                    length: summary.bytes,
                });
                transfer(SessionTransferResult::Exported {
                    length: summary.bytes,
                    sha256: summary.sha256,
                })
            }
            SessionTransferAction::Read { offset, length } => {
                let Some(Staged::Export {
                    file,
                    length: total,
                }) = &self.0
                else {
                    return Err(invalid("no export is staged on this connection"));
                };
                if length == 0 || length as usize > SESSION_TRANSFER_CHUNK_BYTES || offset > *total
                {
                    return Err(invalid("export read is outside the staged file"));
                }
                let size = (*total - offset).min(u64::from(length)) as usize;
                let file = file.clone();
                let base64 = blocking(&services.permits, move || {
                    let mut buffer = vec![0u8; size];
                    file.file
                        .read_exact_at(&mut buffer, offset)
                        .map_err(internal)?;
                    Ok(STANDARD.encode(buffer))
                })
                .await?;
                transfer(SessionTransferResult::Data { offset, base64 })
            }
            SessionTransferAction::BeginImport { length } => {
                self.0 = None;
                if length == 0 || length > MAX_SESSION_EXPORT_BYTES {
                    return Err(invalid(format!(
                        "an import file must be between 1 byte and {} MiB",
                        MAX_SESSION_EXPORT_BYTES / (1024 * 1024)
                    )));
                }
                let file = StagedFile::create(&services.staging).map_err(internal)?;
                self.0 = Some(Staged::Import {
                    file: Arc::new(file),
                    expected: length,
                    received: 0,
                    verified: None,
                    foreign: None,
                });
                transfer(SessionTransferResult::Received { length: 0 })
            }
            SessionTransferAction::Write { offset, base64 } => {
                let Some(Staged::Import {
                    file,
                    expected,
                    received,
                    verified,
                    foreign,
                }) = &mut self.0
                else {
                    return Err(invalid("no import is staged on this connection"));
                };
                *foreign = None;
                if offset != *received
                    || base64.is_empty()
                    || base64.len() > SESSION_TRANSFER_CHUNK_BYTES.div_ceil(3) * 4
                {
                    return Err(invalid("import data is out of order or too large"));
                }
                let bytes = STANDARD
                    .decode(base64)
                    .map_err(|_| invalid("import data must use standard base64"))?;
                if *received + bytes.len() as u64 > *expected {
                    return Err(invalid("import data exceeds the declared length"));
                }
                let target = file.clone();
                let start = *received;
                let length = bytes.len() as u64;
                blocking(&services.permits, move || {
                    target.file.write_all_at(&bytes, start).map_err(internal)
                })
                .await?;
                *received += length;
                *verified = None;
                transfer(SessionTransferResult::Received { length: *received })
            }
            SessionTransferAction::Inspect => {
                let Some(Staged::Import {
                    file,
                    expected,
                    received,
                    verified,
                    ..
                }) = &mut self.0
                else {
                    return Err(invalid("no import is staged on this connection"));
                };
                if received != expected {
                    return Err(invalid("the import file has not been fully sent"));
                }
                let staged = file.clone();
                let length = *expected;
                let blobs = services.blobs.clone();
                let (preview, native) = blocking(&services.permits, move || {
                    match detect(staged.reader().map_err(internal)?)? {
                        SessionImportFormat::Quip => {
                            let reader = staged.reader().map_err(internal)?;
                            let inspected = inspect_session_export(reader).map_err(store_error)?;
                            let preview = SessionImportPreview {
                                format: SessionImportFormat::Quip,
                                sha256: inspected.sha256.clone(),
                                name: inspected.name.clone(),
                                cwd: Some(inspected.cwd.clone()).filter(|cwd| !cwd.is_empty()),
                                branches: inspected.branches,
                                nodes: inspected.nodes,
                                existing: None,
                                foreign: None,
                            };
                            Ok((preview, Some(Arc::new(inspected))))
                        }
                        SessionImportFormat::LegacyV3 => {
                            let sha256 = digest(&staged)?;
                            let bytes = read_legacy(&staged, length)?;
                            let prepared = prepare_legacy_file(&bytes, &sha256, &blobs)
                                .map_err(import_error)?;
                            Ok((legacy_preview(&prepared, sha256), None))
                        }
                        SessionImportFormat::ClaudeCode
                        | SessionImportFormat::Codex
                        | SessionImportFormat::Antigravity => Err(foreign_action()),
                    }
                })
                .await?;
                let sha256 = preview.sha256.clone();
                let format = preview.format;
                let existing = services
                    .journal
                    .call(move |store| match format {
                        SessionImportFormat::Quip => store.session_import(&sha256),
                        SessionImportFormat::LegacyV3 => Ok(store
                            .latest_legacy_import(&format!("{FILE_PREFIX}{sha256}"))?
                            .map(|revision| revision.session_id)),
                        SessionImportFormat::ClaudeCode
                        | SessionImportFormat::Codex
                        | SessionImportFormat::Antigravity => Ok(None),
                    })
                    .await
                    .map_err(store_error)?;
                *verified = Some(Verified {
                    format,
                    sha256: preview.sha256.clone(),
                    native,
                });
                transfer(SessionTransferResult::Inspected(SessionImportPreview {
                    existing,
                    ..preview
                }))
            }
            SessionTransferAction::Commit { environment, cwd } => {
                let Some(Staged::Import {
                    file,
                    expected,
                    verified: Some(verified),
                    ..
                }) = &self.0
                else {
                    return Err(invalid("inspect the import before committing it"));
                };
                if cwd.as_deref().is_some_and(|cwd| !valid_cwd(cwd)) {
                    return Err(invalid(
                        "an import requires an absolute bounded working directory",
                    ));
                }
                let binding = environment.zip(cwd);
                let receipt = match verified.format {
                    SessionImportFormat::Quip => {
                        commit_native(services, file.clone(), verified.clone(), binding, activity)
                            .await?
                    }
                    SessionImportFormat::LegacyV3 => {
                        commit_legacy(
                            services,
                            file.clone(),
                            *expected,
                            verified.clone(),
                            binding,
                            activity,
                        )
                        .await?
                    }
                    SessionImportFormat::ClaudeCode
                    | SessionImportFormat::Codex
                    | SessionImportFormat::Antigravity => {
                        return Err(foreign_action());
                    }
                };
                self.0 = None;
                transfer(SessionTransferResult::Imported(receipt))
            }
            SessionTransferAction::InspectForeign(request) => {
                let Some(Staged::Import {
                    file,
                    expected,
                    received,
                    verified,
                    foreign,
                }) = &mut self.0
                else {
                    return Err(invalid("no import is staged on this connection"));
                };
                if received != expected {
                    return Err(invalid("the import file has not been fully sent"));
                }
                *verified = None;
                *foreign = None;
                let (bundle_sha256, converted) =
                    interchange::inspect(services, file.clone(), (*request).clone()).await?;
                let preview = SessionImportPreview {
                    format: match converted.preview.agent {
                        ExternalAgent::ClaudeCode => SessionImportFormat::ClaudeCode,
                        ExternalAgent::Codex => SessionImportFormat::Codex,
                        ExternalAgent::Antigravity => SessionImportFormat::Antigravity,
                    },
                    sha256: bundle_sha256.clone(),
                    name: converted.preview.title.clone().unwrap_or_default(),
                    cwd: converted.preview.recorded_cwd.clone(),
                    branches: 1,
                    nodes: converted.preview.entries,
                    existing: match converted.preview.status {
                        ReimportStatus::Unchanged { session } => Some(session),
                        _ => None,
                    },
                    foreign: Some(Box::new(converted.preview.clone())),
                };
                *foreign = Some(Box::new(ForeignStage {
                    inspect: *request,
                    bundle_sha256,
                    converted: Some(converted),
                }));
                transfer(SessionTransferResult::Inspected(preview))
            }
            SessionTransferAction::CommitForeign(commit) => {
                let Some(Staged::Import {
                    file,
                    foreign: Some(stage),
                    ..
                }) = &mut self.0
                else {
                    return Err(invalid("inspect the import before committing it"));
                };
                let file = file.clone();
                let converted =
                    interchange::conversion_for_commit(services, file.clone(), stage, &commit)
                        .await?;
                let receipt =
                    interchange::commit(services, file, converted, &commit, activity).await?;
                self.0 = None;
                transfer(SessionTransferResult::ImportedForeign(Box::new(receipt)))
            }
            SessionTransferAction::ExportExternal(request) => {
                self.0 = None;
                let (file, prepared) = interchange_render::export(services, *request).await?;
                if let Some(file) = file {
                    self.0 = Some(Staged::Export {
                        file: Arc::new(file),
                        length: prepared.length,
                    });
                }
                transfer(SessionTransferResult::ExportedExternal(Box::new(prepared)))
            }
            SessionTransferAction::Close => {
                self.0 = None;
                transfer(SessionTransferResult::Closed)
            }
        }
    }
}

fn legacy_preview(prepared: &PreparedImport, sha256: String) -> SessionImportPreview {
    SessionImportPreview {
        format: SessionImportFormat::LegacyV3,
        sha256,
        name: prepared.name.clone().unwrap_or_default(),
        cwd: prepared.source_cwd.clone(),
        branches: prepared.heads.len().max(1) as u64,
        nodes: prepared.entries.len() as u64,
        existing: None,
        foreign: None,
    }
}

fn foreign_action() -> ProtocolError {
    invalid(
        "a Claude Code or Codex upload is inspected and committed with the foreign import actions",
    )
}

fn binding_required() -> ProtocolError {
    invalid("a new import requires a captured environment and a working directory")
}

/// A new import binds a snapshot its client captured; one that disappeared
/// or is not a private file of this user is refused before anything
/// commits. Only the file's metadata is read.
pub(crate) fn check_snapshot(state: &Path, environment: EnvironmentId) -> Reply<()> {
    crate::EnvironmentStore::check_file(state, environment).map_err(|_| {
        invalid(
            "the captured environment snapshot disappeared or is not a private file of this user; capture the environment again and retry",
        )
    })
}

async fn commit_native(
    services: &TransferServices,
    file: Arc<StagedFile>,
    verified: Verified,
    binding: Option<(EnvironmentId, String)>,
    activity: Option<Activity>,
) -> Reply<SessionImportReceipt> {
    let blobs = services.blobs.clone();
    let state = services.state.clone();
    let reader = file.reader().map_err(internal)?;
    let (session, applied) = services
        .journal
        .call(move |store| {
            let _activity = activity;
            let _file = file;
            if let Some(existing) = store.session_import(&verified.sha256)? {
                return Ok(Ok((store.get_session(existing)?, false)));
            }
            let Some((environment, cwd)) = binding else {
                return Ok(Err(binding_required()));
            };
            if let Err(error) = check_snapshot(&state, environment) {
                return Ok(Err(error));
            }
            let Some(export) = verified.native.as_deref() else {
                return Ok(Err(invalid("inspect the import before committing it")));
            };
            store
                .import_session_export(
                    reader,
                    &blobs,
                    SessionImportRequest {
                        export,
                        cwd: &cwd,
                        environment,
                    },
                    now_ms(),
                )
                .map(Ok)
        })
        .await
        .map_err(store_error)??;
    Ok(SessionImportReceipt {
        session,
        format: SessionImportFormat::Quip,
        applied,
    })
}

async fn commit_legacy(
    services: &TransferServices,
    file: Arc<StagedFile>,
    length: u64,
    verified: Verified,
    binding: Option<(EnvironmentId, String)>,
    activity: Option<Activity>,
) -> Reply<SessionImportReceipt> {
    let identity = format!("{FILE_PREFIX}{}", verified.sha256);
    let lookup = identity.clone();
    let existing = services
        .journal
        .call(move |store| store.latest_legacy_import(&lookup))
        .await
        .map_err(store_error)?;
    let prepared = if existing.is_some() {
        None
    } else {
        let blobs = services.blobs.clone();
        let sha256 = verified.sha256.clone();
        Some(
            blocking(&services.permits, move || {
                let bytes = read_legacy(&file, length)?;
                if digest(&file)? != sha256 {
                    return Err(protocol(
                        ErrorCode::Conflict,
                        "the import changed after it was inspected",
                    ));
                }
                let mut prepared =
                    prepare_legacy_file(&bytes, &sha256, &blobs).map_err(import_error)?;
                // A file from elsewhere must not set this machine's system prompt.
                for entry in &mut prepared.entries {
                    let payload = std::mem::replace(
                        &mut entry.payload,
                        NodePayload::ImportedMetadata(ImportedMetadata::ExcludedShell),
                    );
                    entry.payload = quip_store::without_system_prompt(payload);
                }
                Ok(prepared)
            })
            .await?,
        )
    };
    if prepared.is_some() && binding.is_none() {
        return Err(binding_required());
    }
    let state = services.state.clone();
    let (session, applied) = services
        .journal
        .call(move |store| {
            let _activity = activity;
            let now = now_ms();
            let (session_id, applied) = match prepared {
                Some(prepared) => {
                    if let Some((environment, _)) = &binding
                        && let Err(error) = check_snapshot(&state, *environment)
                    {
                        return Ok(Err(error));
                    }
                    let request = LegacyImportRequest {
                        command_id: CommandId::new(),
                        expected_revision: None,
                        cwd_override: binding.as_ref().map(|(_, cwd)| cwd.clone()),
                    };
                    let outcome = store.import_legacy(&request, prepared, now)?;
                    (outcome.revision.session_id, outcome.applied)
                }
                None => (
                    store
                        .latest_legacy_import(&identity)?
                        .map(|revision| revision.session_id)
                        .ok_or_else(|| {
                            quip_store::StoreError::Conflict(
                                "the earlier import of this file is unavailable".into(),
                            )
                        })?,
                    false,
                ),
            };
            let mut session = store.get_session(session_id)?;
            // Binding follows the committed import. If it fails, the chat stays
            // unbound until `quip migration bind-session` binds it.
            if session.environment.is_none()
                && let Some((environment, cwd)) = &binding
            {
                if let Err(error) = check_snapshot(&state, *environment) {
                    return Ok(Err(error));
                }
                session = store.bind_imported_environment(
                    session_id,
                    session.metadata_revision,
                    cwd,
                    *environment,
                    now,
                )?;
            }
            Ok(Ok((session, applied)))
        })
        .await
        .map_err(store_error)??;
    Ok(SessionImportReceipt {
        session,
        format: SessionImportFormat::LegacyV3,
        applied,
    })
}

/// Removes a scratch directory when dropped.
struct ScratchDirectory(PathBuf);

impl Drop for ScratchDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn file_error(path: &Path, error: impl std::fmt::Display) -> crate::RuntimeError {
    crate::RuntimeError::State(format!("{}: {error}", path.display()))
}

fn reply_error(error: ProtocolError) -> crate::RuntimeError {
    crate::RuntimeError::State(error.message)
}

/// Render a Quip export or version 3 session file as HTML without a daemon, as
/// `--export` does. The file is imported into a private scratch journal
/// that is deleted afterwards; nothing in it runs. The page names the session
/// recorded in the file. The returned path is `output` as given.
pub fn render_session_file(input: &Path, output: &Path) -> crate::Result<crate::ExportedSession> {
    let open = || File::open(input).map_err(|error| file_error(input, error));
    let length = open()?
        .metadata()
        .map_err(|error| file_error(input, error))?
        .len();
    if length == 0 || length > MAX_SESSION_EXPORT_BYTES {
        return Err(file_error(
            input,
            "the file is empty or larger than 512 MiB",
        ));
    }
    let reader =
        || -> crate::Result<BufReader<File>> { Ok(BufReader::with_capacity(256 * 1024, open()?)) };
    let format = detect(reader()?).map_err(reply_error)?;
    let scratch =
        ScratchDirectory(std::env::temp_dir().join(format!("quip-export-{}", CommandId::new())));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let store_error = |error: quip_store::StoreError| crate::RuntimeError::State(error.to_string());
    let mut store = Store::open(scratch.0.join("journal.sqlite3")).map_err(store_error)?;
    let blobs = BlobStore::open(scratch.0.join("blobs")).map_err(store_error)?;
    let now = now_ms();
    let (session, header) = match format {
        SessionImportFormat::Quip => {
            let inspected = inspect_session_export(reader()?).map_err(store_error)?;
            let cwd = if valid_cwd(&inspected.cwd) {
                inspected.cwd.clone()
            } else {
                "/".to_owned()
            };
            let header = HtmlHeader {
                session_id: inspected.original_session_id.to_string(),
                updated_at: Some(inspected.updated_at),
            };
            let session = store
                .import_session_export(
                    reader()?,
                    &blobs,
                    SessionImportRequest {
                        export: &inspected,
                        cwd: &cwd,
                        environment: EnvironmentId::new(),
                    },
                    now,
                )
                .map_err(store_error)?
                .0
                .id;
            (session, header)
        }
        SessionImportFormat::LegacyV3 => {
            let bytes = read_legacy_bytes(reader()?, length).map_err(reply_error)?;
            let sha256 = digest_reader(&bytes[..]).map_err(reply_error)?;
            let prepared = prepare_legacy_file(&bytes, &sha256, &blobs)
                .map_err(|error| crate::RuntimeError::State(error.to_string()))?;
            // The export names the session recorded in its header.
            let header = HtmlHeader {
                session_id: prepared.original_session_id.clone(),
                updated_at: None,
            };
            let request = LegacyImportRequest {
                command_id: CommandId::new(),
                expected_revision: None,
                cwd_override: None,
            };
            let session = store
                .import_legacy(&request, prepared, now)
                .map_err(store_error)?
                .revision
                .session_id;
            (session, header)
        }
        SessionImportFormat::ClaudeCode
        | SessionImportFormat::Codex
        | SessionImportFormat::Antigravity => {
            return Err(file_error(
                input,
                "a Claude Code or Codex upload bundle cannot be rendered; import the session with `quip session import --from` first",
            ));
        }
    };
    let destination = std::path::absolute(output)?;
    let directory = destination
        .parent()
        .ok_or_else(|| file_error(&destination, "the destination has no parent directory"))?;
    let temporary = directory.join(format!(
        ".{}.{}.part",
        destination
            .file_name()
            .ok_or_else(|| file_error(&destination, "the destination has no file name"))?
            .to_string_lossy(),
        CommandId::new()
    ));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .map_err(|error| file_error(&temporary, error))?;
    let written = (|| {
        let mut writer = BufWriter::with_capacity(256 * 1024, &file);
        let summary = store
            .export_session_html_as(session, &blobs, &mut writer, now, Some(&header))
            .map_err(store_error)?;
        writer.flush()?;
        drop(writer);
        file.sync_all()?;
        fs::rename(&temporary, &destination)?;
        Ok(summary)
    })();
    let summary = match written {
        Ok(summary) => summary,
        Err(error) => {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
    };
    Ok(crate::ExportedSession {
        path: output.to_owned(),
        bytes: summary.bytes,
        sha256: summary.sha256,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_verified_import_waits_longer_for_its_directory() {
        let directory = tempfile::tempdir().unwrap();
        let file = Arc::new(StagedFile::create(directory.path()).unwrap());
        let mut transfer = Transfer::default();
        assert_eq!(transfer.idle_timeout(), IDLE_CLIENT);
        transfer.0 = Some(Staged::Import {
            file: file.clone(),
            expected: 2,
            received: 1,
            verified: None,
            foreign: None,
        });
        assert_eq!(transfer.idle_timeout(), IDLE_CLIENT);
        transfer.0 = Some(Staged::Import {
            file: file.clone(),
            expected: 2,
            received: 2,
            verified: Some(Verified {
                format: SessionImportFormat::Quip,
                sha256: "0".repeat(64),
                native: None,
            }),
            foreign: None,
        });
        assert_eq!(transfer.idle_timeout(), IDLE_STAGED_IMPORT);
        transfer.0 = Some(Staged::Export { file, length: 2 });
        assert_eq!(transfer.idle_timeout(), IDLE_CLIENT);
    }
}
