use super::{
    CapturedSession, InventoryError, QwenPiSource, SourceDigest, changed_source,
    import_destination, parse_capture,
};
use crate::{EnvironmentStore, RuntimeError, RuntimePaths, StateGuard, now_ms};
use quip_agent::context::pi::{
    PI_CONVERTER_VERSION, PiConversionError, PiConversionOptions, PiImportLimits, PiSession,
    PreparedPiImport, prepare_incremental_pi_import,
};
use quip_store::{
    BlobStore, PiImportBranch, PiImportOutcome, PiImportRequest, PreparedImport,
    PreparedImportEntry, Store, StoreError,
};
use quip_types::{CommandId, Revision, Session, SessionId};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Debug)]
pub struct ImportSessionRequest<'a> {
    /// Relative to the source runtime's pi/sessions directory.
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
    Conversion(#[from] PiConversionError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("could not serialize Pi compatibility findings: {0}")]
    Findings(#[from] serde_json::Error),
    #[error("choose a lowercase SHA-256 digest from quip migration inventory")]
    InvalidDigest,
    #[error("Quip state and config must be outside both qwen-pi source directories")]
    OverlappingSource,
    #[error("working directory must be an existing UTF-8 directory: {0:?}")]
    InvalidWorkingDirectory(PathBuf),
    #[error("chat {0:?} and its SHA-256 must match a reviewed qwen-pi session")]
    UnreviewedChat(PathBuf),
    #[error("chat {0:?} already selects this source revision")]
    DuplicateChat(PathBuf),
    #[error("pending chat import has an invalid source, path, or position")]
    InvalidChatBatch,
}

impl QwenPiSource {
    /// Import one explicitly reviewed snapshot while the destination daemon is
    /// stopped. No command or embedded path in the source is executed.
    pub fn import_session(
        &self,
        paths: &RuntimePaths,
        request: &ImportSessionRequest<'_>,
    ) -> Result<PiImportOutcome, SessionImportError> {
        check_digest(request.sha256)?;
        let cwd_override = request.cwd_override.map(working_directory).transpose()?;
        let (runtime, capture) = self.capture_import(request.path, request.sha256)?;
        let paths = import_destination(paths, &runtime, &self.config)?
            .ok_or(SessionImportError::OverlappingSource)?;
        let guard = StateGuard::acquire(&paths)?;
        let mut store = Store::open(guard.paths.database())?;
        let blobs = BlobStore::open(guard.paths.state.join("blobs"))?;
        import_captured(
            &mut store,
            &blobs,
            &capture.session,
            &PiImportRequest {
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
        let limits = PiImportLimits::default();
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
    session: &PiSession,
    request: &PiImportRequest,
) -> Result<PiImportOutcome, SessionImportError> {
    let identity = &session.provenance().source_identity;
    let mappings = match store.latest_pi_import(identity)? {
        Some(prior) if prior.converter_version == PI_CONVERTER_VERSION => {
            store.pi_import_entry_mappings(identity, prior.revision)?
        }
        _ => Vec::new(),
    };
    let prepared =
        prepare_incremental_pi_import(session, blobs, &mappings, PiConversionOptions::default())?;
    Ok(store.import_pi(request, prepared_records(prepared)?, now_ms())?)
}

/// Bind an imported chat to a directory and the environment of the invoking
/// client. The source environment is never inferred from saved Pi history.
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
) -> Result<Vec<PiImportBranch>, SessionImportError> {
    let guard = StateGuard::acquire(paths)?;
    Ok(open_existing(&guard)?.pi_import_branches(source_identity, revision, after, limit)?)
}

/// Write the original Pi JSONL for one immutable import revision.
pub fn write_imported_jsonl(
    paths: &RuntimePaths,
    source_identity: &str,
    revision: Revision,
    output: &mut impl io::Write,
) -> Result<(), SessionImportError> {
    let guard = StateGuard::acquire(paths)?;
    let imported = open_existing(&guard)?.get_pi_import(source_identity, revision)?;
    let blobs = BlobStore::open(guard.paths.state.join("blobs"))?;
    let mut reader = blobs.open_reader(&imported.source)?;
    io::copy(&mut reader, output)?;
    output.flush()?;
    Ok(())
}

pub(super) fn open_existing(guard: &StateGuard) -> Result<Store, SessionImportError> {
    let path = guard.paths.database();
    fs::symlink_metadata(&path)?;
    Ok(Store::open(path)?)
}

fn prepared_records(prepared: PreparedPiImport) -> Result<PreparedImport, serde_json::Error> {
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
