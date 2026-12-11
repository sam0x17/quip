use super::{
    CapturedSession, ImportInventory, LegacySource, SessionImportError,
    apply::{check_digest, import_captured, open_existing},
    canonical_future, changed_source, deserialize_path, import_destination, serialize_path,
    session_path,
};
use crate::{RuntimePaths, StateGuard};
use quip_store::{BlobStore, LegacyImportOutcome, LegacyImportRequest, Store};
use quip_types::{CommandId, Revision};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
};

/// One source path and digest selected from the migration inventory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatImportSelection {
    pub path: PathBuf,
    pub sha256: String,
    /// Required for a new digest when this source has been imported before.
    pub expected_revision: Option<Revision>,
}

/// Private operation state containing selected snapshots and command IDs.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewedChatBatch {
    pub(crate) source: LegacySource,
    pub(crate) entries: Vec<ReviewedChat>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviewedChat {
    #[serde(
        serialize_with = "serialize_path",
        deserialize_with = "deserialize_path"
    )]
    pub(crate) path: PathBuf,
    pub(crate) sha256: String,
    pub(crate) expected_revision: Option<Revision>,
    pub(crate) source_identity: String,
    pub(crate) format_version: u32,
    pub(crate) command_id: CommandId,
}

/// Keeps exclusive ownership while the reviewed batch updates the journal.
pub struct ChatImportWriter {
    store: Store,
    blobs: BlobStore,
    source: LegacySource,
    _guard: StateGuard,
}

impl LegacySource {
    /// Check that the selected source bytes still match the read-only inventory.
    /// Each selected alias stays bound to its own path, even if it is an exact
    /// copy of another file at review time.
    pub fn review_chat_imports(
        &self,
        inventory: &ImportInventory,
        selections: Vec<ChatImportSelection>,
    ) -> Result<ReviewedChatBatch, SessionImportError> {
        let source = LegacySource {
            runtime: canonical_future(&self.runtime)?,
            config: canonical_future(&self.config)?,
        };
        if source.runtime != inventory.runtime {
            return Err(self.relabel(changed_source(&self.runtime)).into());
        }
        let by_path: BTreeMap<&Path, _> = inventory
            .sessions
            .iter()
            .flat_map(|session| {
                std::iter::once(&session.path)
                    .chain(&session.aliases)
                    .map(move |path| (path.as_path(), session))
            })
            .collect();
        let mut seen = BTreeSet::new();
        let mut entries = Vec::with_capacity(selections.len());
        for selection in selections {
            let ChatImportSelection {
                path,
                sha256,
                expected_revision,
            } = selection;
            check_digest(&sha256)?;
            let Some(session) = by_path
                .get(path.as_path())
                .filter(|session| session.sha256 == sha256)
            else {
                return Err(SessionImportError::UnreviewedChat(path));
            };
            if !seen.insert((session.source_identity.as_str(), session.sha256.as_str())) {
                return Err(SessionImportError::DuplicateChat(path));
            }
            let reviewed = ReviewedChat {
                path,
                sha256,
                expected_revision,
                source_identity: session.source_identity.clone(),
                format_version: session.format_version,
                command_id: CommandId::new(),
            };
            reviewed.capture(&source)?;
            entries.push(reviewed);
        }
        Ok(ReviewedChatBatch { source, entries })
    }
}

impl ReviewedChatBatch {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn validate(&self) -> Result<(), SessionImportError> {
        for root in [&self.source.runtime, &self.source.config] {
            if !root.is_absolute()
                || root.as_os_str().as_encoded_bytes().contains(&0)
                || root.components().any(|part| part == Component::ParentDir)
            {
                return Err(SessionImportError::InvalidChatBatch);
            }
        }
        let mut paths = BTreeSet::new();
        let mut receipts = BTreeSet::new();
        let mut revisions = BTreeSet::new();
        for row in &self.entries {
            if session_path(&row.path).is_none()
                || row.path.as_os_str().as_encoded_bytes().contains(&0)
                || row.format_version != 3
                || row.command_id.0.is_nil()
                || check_digest(&row.sha256).is_err()
                || row
                    .source_identity
                    .strip_prefix(super::SOURCE_PREFIX)
                    .is_none_or(|digest| check_digest(digest).is_err())
                || !paths.insert(&row.path)
                || !receipts.insert(row.command_id)
                || !revisions.insert((&row.source_identity, &row.sha256))
            {
                return Err(SessionImportError::InvalidChatBatch);
            }
        }
        Ok(())
    }

    /// Imports follow managed activation. The destination must have a journal
    /// that has already opened successfully under the active daemon generation.
    pub fn open(&self, paths: &RuntimePaths) -> Result<ChatImportWriter, SessionImportError> {
        self.validate()?;
        let paths = import_destination(paths, &self.source.runtime, &self.source.config)?
            .ok_or(SessionImportError::OverlappingSource)?;
        let current_runtime = canonical_future(&self.source.runtime)?;
        if current_runtime != self.source.runtime {
            import_destination(&paths, &current_runtime, &self.source.config)?
                .ok_or(SessionImportError::OverlappingSource)?;
        }
        // Do not acquire a fresh state binding when activation has not opened a journal.
        std::fs::symlink_metadata(paths.database())?;
        let guard = StateGuard::acquire(&paths)?;
        let store = open_existing(&guard)?;
        let blobs = BlobStore::open(guard.paths.state.join("blobs"))?;
        Ok(ChatImportWriter {
            store,
            blobs,
            source: self.source.clone(),
            _guard: guard,
        })
    }
}

impl ChatImportWriter {
    /// Apply or replay the selected row. SQLite receipts bridge the crash
    /// window between committing a row and recording progress for the batch.
    pub fn apply(
        &mut self,
        batch: &ReviewedChatBatch,
        position: usize,
    ) -> Result<LegacyImportOutcome, SessionImportError> {
        if self.source.runtime != batch.source.runtime || self.source.config != batch.source.config
        {
            return Err(SessionImportError::InvalidChatBatch);
        }
        let row = batch
            .entries
            .get(position)
            .ok_or(SessionImportError::InvalidChatBatch)?;
        check_digest(&row.sha256)?;
        if let Some(outcome) = self.store.replay_legacy_import(
            row.command_id,
            &row.source_identity,
            &row.sha256,
            row.format_version,
        )? {
            return Ok(outcome);
        }
        let capture = row.capture(&self.source)?;
        import_captured(
            &mut self.store,
            &self.blobs,
            &capture.session,
            &LegacyImportRequest {
                command_id: row.command_id,
                expected_revision: row.expected_revision,
                cwd_override: None,
            },
        )
    }
}

impl ReviewedChat {
    fn capture(&self, source: &LegacySource) -> Result<CapturedSession, SessionImportError> {
        let (root, capture) = source.capture_import(&self.path, &self.sha256)?;
        if root != source.runtime
            || capture.source.source_identity != self.source_identity
            || capture.source.format_version != self.format_version
        {
            return Err(changed_source(&self.path).into());
        }
        Ok(capture)
    }
}
