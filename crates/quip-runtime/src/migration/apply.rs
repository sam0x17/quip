use super::{
    CapturedSession, FILE_PREFIX, InventoryError, LegacySource, SourceDigest, changed_source,
    import_destination, parse_capture,
};
use crate::{EnvironmentStore, RuntimeError, RuntimePaths, StateGuard, now_ms};
use quip_agent::context::legacy::{
    LEGACY_CONVERTER_VERSION, LegacyConversionError, LegacyConversionOptions, LegacyImportLimits,
    LegacySession, PreparedLegacyImport, prepare_incremental_legacy_import,
};
use quip_store::{
    BlobStore, LegacyImportBranch, LegacyImportOutcome, LegacyImportRequest, PreparedImport,
    PreparedImportEntry, Store, StoreError,
};
use quip_types::{CommandId, Revision, Session, SessionId};
use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

#[derive(Debug)]
pub struct ImportSessionRequest<'a> {
    /// Relative to `sessions` in the source runtime's [`super::AGENT_DIR`].
    pub path: &'a Path,
    /// Digest selected in the inventory.
    pub sha256: &'a str,
    pub command_id: CommandId,
    /// Required for a new digest once any revision has been imported.
    pub expected_revision: Option<Revision>,
    /// Override the destination cwd for a first import.
    pub cwd_override: Option<&'a Path>,
}

#[derive(Debug, thiserror::Error)]
pub enum SessionImportError {
    #[error(transparent)]
    Inventory(#[from] InventoryError),
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Conversion(#[from] LegacyConversionError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("could not serialize session compatibility findings: {0}")]
    Findings(#[from] serde_json::Error),
    #[error(
        "saved session source exceeds the size limit or cannot be parsed as a version 3 session"
    )]
    InvalidSavedSource,
    #[error("choose a lowercase SHA-256 digest from quip migration inventory")]
    InvalidDigest,
    #[error("Quip state and config must be outside both directories of your previous setup")]
    OverlappingSource,
    #[error("working directory must be an existing UTF-8 directory: {0:?}")]
    InvalidWorkingDirectory(PathBuf),
    #[error("chat {0:?} and its SHA-256 must match a reviewed session from your previous setup")]
    UnreviewedChat(PathBuf),
    #[error("chat {0:?} already selects this source revision")]
    DuplicateChat(PathBuf),
    #[error("pending chat import has an invalid source, path, or position")]
    InvalidChatBatch,
    #[error("the file is not a valid version 3 session{}", line.map_or(String::new(), |line| format!(" (line {line})")))]
    InvalidLegacyFile { line: Option<usize> },
}

impl LegacySource {
    /// Import one explicitly reviewed snapshot while the destination daemon is
    /// stopped. No command or embedded path in the source is executed.
    pub fn import_session(
        &self,
        paths: &RuntimePaths,
        request: &ImportSessionRequest<'_>,
    ) -> Result<LegacyImportOutcome, SessionImportError> {
        check_digest(request.sha256)?;
        let cwd_override = request.cwd_override.map(working_directory).transpose()?;
        let (runtime, capture) = self.capture_import(request.path, request.sha256)?;
        let paths = import_destination(paths, &runtime, &self.config)?
            .ok_or(SessionImportError::OverlappingSource)?;
        let guard = StateGuard::acquire(&paths)?;
        crate::environment_purge::check_journal_start(&guard.paths)?;
        let mut store = Store::open(guard.paths.database())?;
        let blobs = BlobStore::open(guard.paths.state.join("blobs"))?;
        import_captured(
            &mut store,
            &blobs,
            &capture.session,
            &LegacyImportRequest {
                command_id: request.command_id,
                expected_revision: request.expected_revision,
                cwd_override,
            },
        )
    }

    pub(super) fn capture_import(
        &self,
        path: &Path,
        expected_sha256: &str,
    ) -> Result<(PathBuf, CapturedSession), SessionImportError> {
        let limits = LegacyImportLimits::default();
        let (runtime, bytes) = self.snapshot_session(path, limits)?;
        let digest = SourceDigest::of(&bytes);
        if digest.sha256 != expected_sha256 {
            return Err(changed_source(path).into());
        }
        let capture = parse_capture(&runtime, path, &bytes, digest, limits).map_err(|problem| {
            InventoryError::Source {
                path: path.to_owned(),
                problem,
            }
        })?;
        Ok((runtime, capture))
    }
}

pub(super) fn check_digest(digest: &str) -> Result<(), SessionImportError> {
    if digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        Ok(())
    } else {
        Err(SessionImportError::InvalidDigest)
    }
}

pub(super) fn import_captured(
    store: &mut Store,
    blobs: &BlobStore,
    session: &LegacySession,
    request: &LegacyImportRequest,
) -> Result<LegacyImportOutcome, SessionImportError> {
    let identity = &session.provenance().source_identity;
    let mappings = match store.latest_legacy_import(identity)? {
        Some(prior) if prior.converter_version == LEGACY_CONVERTER_VERSION => {
            store.legacy_import_entry_mappings(identity, prior.revision)?
        }
        _ => Vec::new(),
    };
    let prepared = prepare_incremental_legacy_import(
        session,
        blobs,
        &mappings,
        LegacyConversionOptions::default(),
    )?;
    Ok(store.import_legacy(request, prepared_records(prepared)?, now_ms())?)
}

/// Reconvert a read-only import using the verified original in Quip's blob
/// store. This is an offline operation and preserves the chat's identity.
pub fn reconvert_imported_session(
    paths: &RuntimePaths,
    id: SessionId,
) -> Result<LegacyImportOutcome, SessionImportError> {
    let guard = StateGuard::acquire(paths)?;
    let mut store = open_existing(&guard)?;
    let prior = store.session_legacy_import(id)?;
    if !prior.read_only || prior.converter_version >= LEGACY_CONVERTER_VERSION {
        return Ok(LegacyImportOutcome {
            revision: prior,
            applied: false,
        });
    }
    let limits = LegacyImportLimits::default();
    if prior.source.byte_length > limits.max_source_bytes as u64 {
        return Err(SessionImportError::InvalidSavedSource);
    }
    let blobs = BlobStore::open(guard.paths.state.join("blobs"))?;
    let mut text = String::new();
    blobs
        .open_reader(&prior.source)?
        .take(prior.source.byte_length + 1)
        .read_to_string(&mut text)?;
    let session = LegacySession::parse_with_limits(&prior.source_identity, &text, limits)
        .map_err(|_| SessionImportError::InvalidSavedSource)?;
    let prepared = prepare_incremental_legacy_import(
        &session,
        &blobs,
        &[],
        LegacyConversionOptions::default(),
    )?;
    Ok(store.reconvert_legacy(
        &LegacyImportRequest {
            command_id: CommandId::new(),
            expected_revision: Some(prior.revision),
            cwd_override: None,
        },
        prepared_records(prepared)?,
        now_ms(),
    )?)
}

/// Bind an imported chat to a directory and the environment of the invoking
/// client. The source environment is never inferred from saved session history.
pub fn bind_imported_session(
    paths: &RuntimePaths,
    id: SessionId,
    expected_revision: Revision,
    cwd: &Path,
) -> Result<Session, SessionImportError> {
    let cwd = working_directory(cwd)?;
    let guard = StateGuard::acquire(paths)?;
    let mut store = open_existing(&guard)?;
    let session = store.get_session(id)?;
    if session.metadata_revision != expected_revision {
        return Err(StoreError::Conflict("the session metadata revision changed".into()).into());
    }
    let environment = EnvironmentStore::open(&guard.paths.state)?.capture_current()?;
    Ok(store.bind_imported_environment(id, expected_revision, &cwd, environment, now_ms())?)
}

pub fn list_imported_branches(
    paths: &RuntimePaths,
    source_identity: &str,
    revision: Revision,
    after: Option<u64>,
    limit: u32,
) -> Result<Vec<LegacyImportBranch>, SessionImportError> {
    let guard = StateGuard::acquire(paths)?;
    Ok(open_existing(&guard)?.legacy_import_branches(source_identity, revision, after, limit)?)
}

/// Write the original session JSONL for one immutable import revision.
pub fn write_imported_jsonl(
    paths: &RuntimePaths,
    source_identity: &str,
    revision: Revision,
    output: &mut impl io::Write,
) -> Result<(), SessionImportError> {
    let guard = StateGuard::acquire(paths)?;
    let imported = open_existing(&guard)?.get_legacy_import(source_identity, revision)?;
    let blobs = BlobStore::open(guard.paths.state.join("blobs"))?;
    let mut reader = blobs.open_reader(&imported.source)?;
    io::copy(&mut reader, output)?;
    output.flush()?;
    Ok(())
}

/// Convert one version 3 session file that a client sent to the daemon. Its identity is
/// the file digest: the same bytes always reach the same chat, and a changed
/// file becomes another chat. `quip migration` remains the way to follow one
/// session of the earlier install across revisions. Original bytes and attachments are stored
/// in `blobs`; nothing in the file is executed.
pub(crate) fn prepare_legacy_file(
    bytes: &[u8],
    sha256: &str,
    blobs: &BlobStore,
) -> Result<PreparedImport, SessionImportError> {
    check_digest(sha256)?;
    let limits = LegacyImportLimits::default();
    if bytes.len() > limits.max_source_bytes {
        return Err(SessionImportError::InvalidLegacyFile { line: None });
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| SessionImportError::InvalidLegacyFile { line: None })?;
    // Parser errors can quote source text. Report only the location.
    let session =
        LegacySession::parse_with_limits("unidentified", text, limits).map_err(|error| {
            SessionImportError::InvalidLegacyFile {
                line: match error {
                    quip_agent::context::ProjectionError::InvalidImport { line, .. } => Some(line),
                    _ => None,
                },
            }
        })?;
    let session = session.with_source_identity(format!("{FILE_PREFIX}{sha256}"));
    let prepared = prepare_incremental_legacy_import(
        &session,
        blobs,
        &[],
        LegacyConversionOptions::default(),
    )?;
    Ok(prepared_records(prepared)?)
}

pub(super) fn open_existing(guard: &StateGuard) -> Result<Store, SessionImportError> {
    let path = guard.paths.database();
    crate::environment_purge::check_journal_start(&guard.paths)?;
    fs::symlink_metadata(&path)?;
    Ok(Store::open(path)?)
}

fn prepared_records(prepared: PreparedLegacyImport) -> Result<PreparedImport, serde_json::Error> {
    let read_only = prepared.read_only();
    let mut issue_counts = serde_json::from_value::<std::collections::BTreeMap<_, _>>(
        serde_json::to_value(prepared.issue_counts)?,
    )?;
    if prepared.validation_limit_reached {
        issue_counts.insert("validation_limit_reached".into(), 1);
    }
    Ok(PreparedImport {
        source_identity: prepared.source_identity,
        format_version: prepared.format_version,
        converter_version: prepared.converter_version,
        source: prepared.source,
        original_session_id: prepared.original_session_id,
        name: prepared.name,
        source_cwd: prepared.source_cwd,
        parent_session: prepared.parent_session,
        created_at: prepared.created_at,
        entries: prepared
            .entries
            .into_iter()
            .map(|entry| PreparedImportEntry {
                source_id: entry.source_id,
                source_parent_id: entry.source_parent_id,
                source_line: entry.source_line,
                source_sha256: entry.source_sha256,
                id: entry.id,
                parent: entry.parent,
                created_at: entry.created_at,
                payload: entry.payload,
            })
            .collect(),
        reopened_head: prepared.reopened_head,
        heads: prepared.heads,
        issue_counts,
        read_only,
    })
}

fn working_directory(path: &Path) -> Result<String, SessionImportError> {
    let canonical = fs::canonicalize(path)?;
    match canonical.to_str() {
        Some(cwd) if canonical.is_dir() && cwd.len() <= 16_384 => Ok(cwd.to_owned()),
        _ => Err(SessionImportError::InvalidWorkingDirectory(path.to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::{Command, CommandRequest, Message, NodeId, NodePayload, Role};

    #[test]
    fn reconvert_saved_source_preserves_history_and_switches_the_matching_branch_once() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().join("state"), dir.path().join("config")).unwrap();
        let source = concat!(
            r#"{"type":"session","version":3,"id":"example","cwd":"/tmp","timestamp":"2026-01-01T00:00:00Z"}"#,
            "\n",
            r#"{"type":"message","id":"first","parentId":null,"timestamp":"2026-01-01T00:00:00Z","message":{"role":"user","content":"First"}}"#,
            "\n",
            r#"{"type":"message","id":"other","parentId":null,"timestamp":"2026-01-01T00:00:00Z","message":{"role":"user","content":"Other"}}"#,
            "\n",
        );
        let identity = "synthetic-import";
        let session = LegacySession::parse(identity, source).unwrap();
        let guard = StateGuard::acquire(&paths).unwrap();
        let blobs = BlobStore::open(guard.paths.state.join("blobs")).unwrap();
        let mut store = Store::open(guard.paths.database()).unwrap();
        let first_command = LegacyImportRequest {
            command_id: CommandId::new(),
            expected_revision: None,
            cwd_override: None,
        };
        let records = || {
            prepared_records(
                prepare_incremental_legacy_import(
                    &session,
                    &blobs,
                    &[],
                    LegacyConversionOptions::default(),
                )
                .unwrap(),
            )
            .unwrap()
        };
        let mut older = records();
        older.read_only = true;
        older.converter_version = 1;
        older
            .issue_counts
            .insert("unsupported_imported_node".into(), 1);
        let initial = store
            .import_legacy(&first_command, older, 1)
            .unwrap()
            .revision;
        let alternate = store.legacy_import_branches(identity, 1, None, 10).unwrap()[1].clone();
        let chat = store.get_session(initial.session_id).unwrap();
        store
            .execute(
                &CommandRequest::new(Command::SelectBranch {
                    session_id: chat.id,
                    branch_id: alternate.branch_id,
                    expected_revision: chat.metadata_revision,
                }),
                2,
            )
            .unwrap();
        assert!(reconvert_imported_session(&paths, chat.id).is_err());
        drop(store);
        drop(guard);

        let result = reconvert_imported_session(&paths, chat.id).unwrap();
        assert!(result.applied);
        let upgraded = result.revision;
        assert!(!upgraded.read_only);
        assert_eq!(upgraded.source, initial.source);
        assert_eq!(upgraded.revision, 2);
        assert_eq!(upgraded.session_id, chat.id);
        assert_ne!(upgraded.reopened_branch, initial.reopened_branch);
        let repeat = reconvert_imported_session(&paths, chat.id).unwrap();
        assert!(!repeat.applied);
        assert_eq!(repeat.revision, upgraded);

        let mut store = Store::open(paths.database()).unwrap();
        assert_eq!(store.get_legacy_import(identity, 1).unwrap(), initial);
        let active = store.get_session(chat.id).unwrap().active_branch;
        let new_alternate = store.legacy_import_branches(identity, 2, None, 10).unwrap()[1].clone();
        assert_eq!(active, new_alternate.branch_id);
        assert_ne!(active, alternate.branch_id);
        assert_eq!(
            store
                .import_legacy(&first_command, records(), 3)
                .unwrap()
                .revision,
            initial
        );
        assert_eq!(store.read_branch(active, None, 100).unwrap().len(), 1);
        assert_eq!(
            store.legacy_import_branches(identity, 1, None, 10).unwrap()[1],
            alternate
        );
        let append = |branch_id| {
            CommandRequest::new(Command::AppendNode {
                session_id: chat.id,
                branch_id,
                expected_revision: 1,
                id: NodeId::new(),
                payload: NodePayload::Message(Message::text(Role::User, "Continue")),
                lease: None,
                consume_mail: None,
            })
        };
        assert!(
            matches!(store.execute(&append(alternate.branch_id), 4), Err(StoreError::Conflict(message)) if message.contains("read-only"))
        );
        store.execute(&append(active), 4).unwrap();
        let mut exported = Vec::new();
        write_imported_jsonl(&paths, identity, 2, &mut exported).unwrap();
        assert_eq!(exported, source.as_bytes());
    }
}
