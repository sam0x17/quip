//! Atomic publication of converted version 3 session histories. Callers
//! retain the source bytes in the blob store and prepare payloads before
//! entering this layer.

mod graph;

use crate::*;
use graph::ImportGraph;
use serde::Deserialize;
use std::collections::BTreeMap;

const MAX_ENTRIES: usize = 250_000;
const MAX_SOURCE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ID_BYTES: usize = 1024;

// The tables of the first import schema. Journals keep the names they were
// created with, so every query names them as they are.
pub(crate) const SOURCES: &str = "pi_import_sources";
pub(crate) const REVISIONS: &str = "pi_import_revisions";
pub(crate) const ENTRIES: &str = "pi_import_entries";
pub(crate) const BRANCHES: &str = "pi_import_branches";
pub(crate) const RECEIPTS: &str = "pi_import_receipts";

/// Hashed before a reconversion request. Receipts keep the hashes this made,
/// so a replayed request still matches.
const RECONVERT_DOMAIN: &[u8] = b"quip:reconvert-pi:";

/// The start of the messages the shipped schema's triggers refuse a change
/// of an import record with. Journals keep the triggers as they were
/// created.
const TRIGGER_PREFIX: &str = "Pi import ";

/// `error` with a trigger message of the shipped import schema in Quip's
/// words. Only an internal error, a write that would change an append-only
/// import record, raises one.
pub(crate) fn trigger_message(error: rusqlite::Error) -> rusqlite::Error {
    match error {
        rusqlite::Error::SqliteFailure(code, Some(message)) => {
            let message = match message.strip_prefix(TRIGGER_PREFIX) {
                Some(rest) => format!("Imported session {rest}"),
                None => message,
            };
            rusqlite::Error::SqliteFailure(code, Some(message))
        }
        error => error,
    }
}

#[derive(Clone, Debug)]
pub struct LegacyImportRequest {
    pub command_id: CommandId,
    /// Requires the latest revision used to prepare the entry mapping. None
    /// allows the first import only. Historical receipts precede this check.
    pub expected_revision: Option<Revision>,
    /// The caller verifies the directory before entering the journal worker.
    pub cwd_override: Option<String>,
}

#[derive(Debug)]
pub struct PreparedImport {
    pub source_identity: String,
    pub format_version: u32,
    pub converter_version: u32,
    pub source: BlobRef,
    pub original_session_id: String,
    pub name: Option<String>,
    pub source_cwd: Option<String>,
    pub parent_session: Option<String>,
    pub created_at: Option<TimestampMs>,
    /// Parent-first order. Source lines and the reopened head preserve the source's
    /// independent serialization order.
    pub entries: Vec<PreparedImportEntry>,
    pub reopened_head: Option<NodeId>,
    pub heads: Vec<NodeId>,
    pub issue_counts: BTreeMap<String, u64>,
    pub read_only: bool,
}

#[derive(Debug)]
pub struct PreparedImportEntry {
    pub source_id: String,
    pub source_parent_id: Option<String>,
    pub source_line: usize,
    pub source_sha256: String,
    pub id: NodeId,
    pub parent: Option<NodeId>,
    pub created_at: TimestampMs,
    pub payload: NodePayload,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyImportRevision {
    pub source_identity: String,
    pub revision: Revision,
    pub source: BlobRef,
    pub format_version: u32,
    pub converter_version: u32,
    pub original_session_id: String,
    pub original_parent_session: Option<String>,
    pub source_cwd: Option<String>,
    pub cwd_override: Option<String>,
    pub original_name: Option<String>,
    pub original_created_at: Option<TimestampMs>,
    pub issue_counts: BTreeMap<String, u64>,
    pub read_only: bool,
    pub session_id: SessionId,
    pub reopened_branch: BranchId,
    pub reopened_head: Option<NodeId>,
    pub entry_count: usize,
    pub first_event: EventSequence,
    pub last_event: EventSequence,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyImportOutcome {
    pub revision: LegacyImportRevision,
    /// False for both command retries and a new request for an existing digest.
    pub applied: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyImportEntryMapping {
    pub source_id: String,
    pub source_parent_id: Option<String>,
    pub source_line: usize,
    pub source_sha256: String,
    pub node_id: NodeId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyImportBranch {
    pub position: u64,
    pub branch_id: BranchId,
    /// Snapshot of the head at import time. The live branch can advance.
    pub imported_head: Option<NodeId>,
}

impl Store {
    /// Prepare artifacts before calling this transaction. This method inserts
    /// no runs, tool invocations, or executable actor leases.
    pub fn import_legacy(
        &mut self,
        request: &LegacyImportRequest,
        input: PreparedImport,
        now: TimestampMs,
    ) -> Result<LegacyImportOutcome> {
        self.publish_legacy(request, input, now, false)
    }

    /// Reprocess the latest preserved source with a newer converter. The old
    /// verdict and branches remain available under the previous revision.
    pub fn reconvert_legacy(
        &mut self,
        request: &LegacyImportRequest,
        input: PreparedImport,
        now: TimestampMs,
    ) -> Result<LegacyImportOutcome> {
        self.publish_legacy(request, input, now, true)
    }

    fn publish_legacy(
        &mut self,
        request: &LegacyImportRequest,
        input: PreparedImport,
        now: TimestampMs,
        reconvert: bool,
    ) -> Result<LegacyImportOutcome> {
        validate_header(request, &input)?;
        let request_hash =
            import_request_hash(request, &input, input.converter_version, reconvert)?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let available = schema_available(&tx)?;
        let latest = if available {
            if let Some(saved) = import_receipt(&tx, request, &input, &request_hash, reconvert)? {
                return Ok(LegacyImportOutcome {
                    revision: saved,
                    applied: false,
                });
            }
            if !reconvert && let Some(saved) = digest_revision(&tx, &input)? {
                if request.cwd_override.is_some() && request.cwd_override != saved.cwd_override {
                    return Err(StoreError::Conflict(
                        "use explicit environment binding to change an imported working directory"
                            .into(),
                    ));
                }
                insert_receipt(&tx, request.command_id, &request_hash, &saved)?;
                crate::txn::commit(tx, "legacy_import.publish", self.path.as_deref())?;
                return Ok(LegacyImportOutcome {
                    revision: saved,
                    applied: false,
                });
            }
            latest_revision(&tx, &input.source_identity)?
        } else {
            None
        };

        if latest.as_ref().map(|revision| revision.revision) != request.expected_revision {
            return Err(StoreError::Conflict(
                "the source import revision changed after preparation".into(),
            ));
        }
        if reconvert
            && !latest.as_ref().is_some_and(|saved| {
                saved.read_only
                    && input.source == saved.source
                    && input.converter_version > saved.converter_version
            })
        {
            return Err(StoreError::Conflict(
                "reconversion requires the newest read-only source and a newer converter".into(),
            ));
        }
        if let Some(latest) = &latest {
            if request.cwd_override.is_some() {
                return Err(StoreError::Conflict(
                    "working directory override applies only to the first import".into(),
                ));
            }
            if latest.original_session_id != input.original_session_id
                || latest.format_version != input.format_version
            {
                return Err(StoreError::Conflict(
                    "source import identity belongs to a different session or format".into(),
                ));
            }
            if commands::live_run(&tx, latest.session_id)?
                .is_some_and(|run| matches!(run.state, RunState::Running | RunState::Waiting))
            {
                return Err(StoreError::Busy(
                    "pause the executor before importing another source revision".into(),
                ));
            }
        }
        let graph = ImportGraph::new(&input)?;
        if reconvert {
            schema::activate_legacy_reconversion(&tx, self.path.as_deref())?;
        } else if !available {
            schema::activate_legacy_import(&tx, self.path.as_deref())?;
        }
        let saved = publish(&tx, request, input, graph, latest.as_ref(), reconvert, now)?;
        insert_receipt(&tx, request.command_id, &request_hash, &saved)?;
        crate::txn::commit(tx, "legacy_import.publish", self.path.as_deref())?;
        Ok(LegacyImportOutcome {
            revision: saved,
            applied: true,
        })
    }

    pub fn latest_legacy_import(&self, identity: &str) -> Result<Option<LegacyImportRevision>> {
        if !schema_available(&self.connection)? {
            return Ok(None);
        }
        latest_revision(&self.connection, identity)
    }

    pub fn session_legacy_import(&self, id: SessionId) -> Result<LegacyImportRevision> {
        if schema_available(&self.connection)? {
            let record: Option<String> = self.connection.query_row(
                &format!("SELECT r.record FROM {SOURCES} s JOIN {REVISIONS} r
                 ON r.identity = s.identity AND r.revision = s.latest_revision WHERE s.session_id = ?1"),
                [id.to_string()], |row| row.get(0),
            ).optional()?;
            if let Some(record) = record {
                return Ok(serde_json::from_str(&record)?);
            }
        }
        Err(StoreError::NotFound {
            kind: "legacy import for session",
            id: id.to_string(),
        })
    }

    pub fn get_legacy_import(
        &self,
        identity: &str,
        revision: Revision,
    ) -> Result<LegacyImportRevision> {
        get_revision(&self.connection, identity, revision)
    }

    /// Recover a batch receipt from the journal without rereading a mutable
    /// source. A prior import of the same digest may already have set a cwd.
    pub fn replay_legacy_import(
        &self,
        command_id: CommandId,
        identity: &str,
        sha256: &str,
        format_version: u32,
    ) -> Result<Option<LegacyImportOutcome>> {
        if !schema_available(&self.connection)? {
            return Ok(None);
        }
        let Some((_, revision)) = recorded_receipt(&self.connection, command_id)? else {
            return Ok(None);
        };
        if revision.source_identity != identity
            || revision.source.sha256 != sha256
            || revision.format_version != format_version
        {
            return Err(StoreError::Conflict(
                "import request ID was used with different input".into(),
            ));
        }
        Ok(Some(LegacyImportOutcome {
            revision,
            applied: false,
        }))
    }

    pub fn legacy_import_entry_mappings(
        &self,
        identity: &str,
        revision: Revision,
    ) -> Result<Vec<LegacyImportEntryMapping>> {
        get_revision(&self.connection, identity, revision)?;
        entry_mappings(&self.connection, identity, revision)
    }

    pub fn legacy_import_branches(
        &self,
        identity: &str,
        revision: Revision,
        after: Option<u64>,
        limit: u32,
    ) -> Result<Vec<LegacyImportBranch>> {
        query_limit(limit)?;
        get_revision(&self.connection, identity, revision)?;
        let mut statement = self.connection.prepare(&format!(
            "SELECT position, branch_id, imported_head FROM {BRANCHES}
             WHERE identity = ?1 AND revision = ?2 AND position > ?3
             ORDER BY position LIMIT ?4"
        ))?;
        let rows = statement.query_map(
            params![
                identity,
                sql_integer(revision)?,
                after.map(sql_integer).transpose()?.unwrap_or(-1),
                limit
            ],
            |row| {
                Ok((
                    read_u64(row, 0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )?;
        rows.map(|row| {
            let (position, id, head) = row?;
            Ok(LegacyImportBranch {
                position,
                branch_id: parse_id(&id)?,
                imported_head: head.as_deref().map(parse_id).transpose()?,
            })
        })
        .collect()
    }

    /// Bind the caller's validated private snapshot to an idle imported chat.
    /// The original working directory remains visible in import provenance.
    pub fn bind_imported_environment(
        &mut self,
        id: SessionId,
        expected_revision: Revision,
        cwd: &str,
        environment: EnvironmentId,
        now: TimestampMs,
    ) -> Result<Session> {
        if !valid_cwd(cwd) {
            return Err(invalid(
                "binding requires an absolute bounded working directory",
            ));
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut chat = session(&tx, id)?;
        if !is_imported_session(&tx, id)? {
            return Err(invalid("environment binding requires an imported session"));
        }
        if chat.metadata_revision != expected_revision {
            return Err(StoreError::Conflict(
                "the session metadata revision changed".into(),
            ));
        }
        if chat.archived || commands::live_run(&tx, id)?.is_some() {
            return Err(StoreError::Busy(
                "environment binding requires an idle, unarchived session".into(),
            ));
        }
        // Once the journal holds bindings, binding offline records the change
        // as a refresh into the new directory does: the next revision, and the
        // agent chats that shared the old snapshot or directory come along.
        // Before that step no chat has a binding record or an override, so the
        // chat keeps the revision it was created with.
        if schema::environment_binding_active(&tx)? {
            let (chat, _) = environment_binding::replace_snapshot(
                &tx,
                chat,
                environment,
                Some(cwd),
                true,
                now,
            )?;
            crate::txn::commit(tx, "legacy_import.bind_environment", self.path.as_deref())?;
            return Ok(chat);
        }
        chat.environment = Some(environment);
        chat.cwd = cwd.to_owned();
        chat.metadata_revision = increment(chat.metadata_revision)?;
        chat.updated_at = chat.updated_at.max(now);
        put_session(&tx, &chat)?;
        emit(
            &tx,
            id,
            Event::SessionEnvironmentBound {
                environment,
                cwd: chat.cwd.clone(),
                metadata_revision: chat.metadata_revision,
                binding: chat.binding.clone(),
            },
            now,
        )?;
        crate::txn::commit(tx, "legacy_import.bind_environment", self.path.as_deref())?;
        Ok(chat)
    }
}

pub(super) fn schema_available(connection: &Connection) -> Result<bool> {
    Ok(schema::version(connection)? >= schema::LEGACY_IMPORT_SCHEMA_VERSION)
}

pub(super) fn require_executable(
    connection: &Connection,
    chat: &Session,
    branch: &Branch,
) -> Result<bool> {
    if !is_imported_session(connection, chat.id)? {
        return Ok(false);
    }
    require_editable(connection, branch)?;
    if chat.environment.is_none() || !valid_cwd(&chat.cwd) {
        return Err(StoreError::Conflict(
            "bind a working directory and environment before running imported history".into(),
        ));
    }
    Ok(true)
}

pub(super) fn require_editable(connection: &Connection, branch: &Branch) -> Result<()> {
    if !schema_available(connection)? {
        return Ok(());
    }
    // An imported branch keeps the verdict of its source revision. A native
    // fork at an imported node may proceed only if some compatible revision
    // contains that exact node and its immutable ancestry.
    let read_only: bool = connection.query_row(
        &format!(
            "SELECT COALESCE(
            (SELECT r.read_only
             FROM {BRANCHES} b
             JOIN {REVISIONS} r USING (identity, revision)
             WHERE b.branch_id = ?1),
            (SELECT MIN(r.read_only)
             FROM {ENTRIES} e
             JOIN {REVISIONS} r USING (identity, revision)
             WHERE e.node_id = ?2),
            0
        )"
        ),
        params![branch.id.to_string(), branch.head.map(|id| id.to_string())],
        |row| row.get(0),
    )?;
    if read_only {
        return Err(StoreError::Conflict(
            "branch contains unresolved read-only imported history".into(),
        ));
    }
    if foreign_import::is_read_only_branch(connection, branch)?
        || transfer::is_read_only_copy(connection, branch.session_id)?
    {
        return Err(StoreError::Conflict(
            "branch contains read-only imported history".into(),
        ));
    }
    Ok(())
}

/// Whether a chat holds history recorded elsewhere: a reviewed version 3 session import, a
/// Claude Code or Codex import, or a native export from another journal. Such
/// history never runs as pending work.
pub(super) fn is_imported_session(connection: &Connection, id: SessionId) -> Result<bool> {
    if !schema_available(connection)? {
        return Ok(false);
    }
    if transfer::is_transferred_session(connection, id)?
        || foreign_import::is_foreign_session(connection, id)?
    {
        return Ok(true);
    }
    Ok(connection.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM {SOURCES} WHERE session_id = ?1)"),
        [id.to_string()],
        |row| row.get(0),
    )?)
}

fn select_reconverted_branch(
    connection: &Connection,
    previous: &LegacyImportRevision,
    branches: &[Branch],
    entries: &[PreparedImportEntry],
    graph: &ImportGraph,
    now: TimestampMs,
) -> Result<()> {
    let chat = session(connection, previous.session_id)?;
    if chat.archived {
        return Ok(());
    }
    // Match the active source entry even if a newer converter orders its
    // branches differently. A native or advanced branch has no matching row.
    let source_id: Option<Option<String>> = connection
        .query_row(
            &format!(
                "SELECT e.source_id FROM {BRANCHES} b
         JOIN branches active ON active.id = b.branch_id AND active.head IS b.imported_head
         LEFT JOIN {ENTRIES} e ON e.identity = b.identity
             AND e.revision = b.revision AND e.node_id = b.imported_head
         WHERE b.branch_id = ?1 AND b.revision = ?2"
            ),
            params![
                chat.active_branch.to_string(),
                sql_integer(previous.revision)?
            ],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(id) = source_id
        && let Some(branch) = branches.iter().find(|branch| {
            branch
                .head
                .map(|head| entries[graph.by_id[&head]].source_id.as_str())
                == id.as_deref()
        })
    {
        commands::apply(
            connection,
            &Command::SelectBranch {
                session_id: chat.id,
                expected_revision: chat.metadata_revision,
                branch_id: branch.id,
            },
            now,
        )?;
    }
    Ok(())
}

fn get_revision(
    connection: &Connection,
    identity: &str,
    revision: Revision,
) -> Result<LegacyImportRevision> {
    if !schema_available(connection)? {
        return Err(StoreError::NotFound {
            kind: "legacy import revision",
            id: revision.to_string(),
        });
    }
    let row: Option<String> = connection
        .query_row(
            &format!("SELECT record FROM {REVISIONS} WHERE identity = ?1 AND revision = ?2"),
            params![identity, sql_integer(revision)?],
            |row| row.get(0),
        )
        .optional()?;
    let record = row.ok_or_else(|| StoreError::NotFound {
        kind: "legacy import revision",
        id: revision.to_string(),
    })?;
    Ok(serde_json::from_str(&record)?)
}

fn latest_revision(
    connection: &Connection,
    identity: &str,
) -> Result<Option<LegacyImportRevision>> {
    let row: Option<String> = connection
        .query_row(
            &format!(
                "SELECT r.record FROM {SOURCES} s
         JOIN {REVISIONS} r ON r.identity = s.identity AND r.revision = s.latest_revision
         WHERE s.identity = ?1"
            ),
            [identity],
            |row| row.get(0),
        )
        .optional()?;
    row.map(|record| Ok(serde_json::from_str(&record)?))
        .transpose()
}

fn digest_revision(
    connection: &Connection,
    source: &PreparedImport,
) -> Result<Option<LegacyImportRevision>> {
    let row: Option<String> = connection.query_row(
        &format!("SELECT record FROM {REVISIONS} WHERE identity = ?1 AND source_sha256 = ?2 AND format_version = ?3 ORDER BY revision DESC LIMIT 1"),
        params![source.source_identity, source.source.sha256, source.format_version],
        |row| row.get(0),
    ).optional()?;
    row.map(|record| Ok(serde_json::from_str(&record)?))
        .transpose()
}

fn import_receipt(
    connection: &Connection,
    request: &LegacyImportRequest,
    input: &PreparedImport,
    request_hash: &str,
    reconvert: bool,
) -> Result<Option<LegacyImportRevision>> {
    let Some((stored, revision)) = recorded_receipt(connection, request.command_id)? else {
        return Ok(None);
    };
    if stored != request_hash
        && stored != import_request_hash(request, input, revision.converter_version, reconvert)?
    {
        return Err(StoreError::Conflict(
            "import request ID was used with different input".into(),
        ));
    }
    Ok(Some(revision))
}

fn recorded_receipt(
    connection: &Connection,
    id: CommandId,
) -> Result<Option<(String, LegacyImportRevision)>> {
    let receipt: Option<(String, String, u64)> = connection
        .query_row(
            &format!("SELECT request_hash, identity, revision FROM {RECEIPTS} WHERE id = ?1"),
            [id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, read_u64(row, 2)?)),
        )
        .optional()?;
    receipt
        .map(|(stored, identity, revision)| {
            Ok((stored, get_revision(connection, &identity, revision)?))
        })
        .transpose()
}

fn insert_receipt(
    connection: &Connection,
    id: CommandId,
    request_hash: &str,
    imported: &LegacyImportRevision,
) -> Result<()> {
    connection.execute(
        &format!(
            "INSERT INTO {RECEIPTS} (id, request_hash, identity, revision) VALUES (?1, ?2, ?3, ?4)"
        ),
        params![
            id.to_string(),
            request_hash,
            imported.source_identity,
            sql_integer(imported.revision)?
        ],
    )?;
    Ok(())
}

fn entry_mappings(
    connection: &Connection,
    identity: &str,
    revision: Revision,
) -> Result<Vec<LegacyImportEntryMapping>> {
    let mut statement = connection.prepare(&format!(
        "SELECT source_id, source_parent_id, source_line, source_sha256, node_id
         FROM {ENTRIES} WHERE identity = ?1 AND revision = ?2 ORDER BY source_line"
    ))?;
    let rows = statement.query_map(params![identity, sql_integer(revision)?], |row| {
        Ok((
            row.get(0)?,
            row.get(1)?,
            read_u64(row, 2)?,
            row.get(3)?,
            row.get::<_, String>(4)?,
        ))
    })?;
    rows.map(|row| {
        let (source_id, source_parent_id, source_line, source_sha256, id) = row?;
        Ok(LegacyImportEntryMapping {
            source_id,
            source_parent_id,
            source_line: usize::try_from(source_line)
                .map_err(|_| StoreError::Corrupt("invalid session source line".into()))?,
            source_sha256,
            node_id: parse_id(&id)?,
        })
    })
    .collect()
}

fn import_request_hash(
    request: &LegacyImportRequest,
    input: &PreparedImport,
    converter: u32,
    reconvert: bool,
) -> Result<String> {
    let bytes = serde_json::to_vec(&(
        &input.source_identity,
        &input.original_session_id,
        &input.source,
        input.format_version,
        converter,
        &request.cwd_override,
    ))?;
    let mut hash = Sha256::new();
    if reconvert {
        hash.update(RECONVERT_DOMAIN);
    }
    hash.update(bytes);
    Ok(hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn validate_header(request: &LegacyImportRequest, input: &PreparedImport) -> Result<()> {
    if !bounded_id(&input.source_identity)
        || !bounded_id(&input.original_session_id)
        || input
            .parent_session
            .as_deref()
            .is_some_and(|id| !bounded_id(id))
        || input
            .source_cwd
            .as_ref()
            .is_some_and(|path| path.len() > 16_384)
        || input.name.as_ref().is_some_and(|name| name.len() > 16_384)
        || request
            .cwd_override
            .as_deref()
            .is_some_and(|cwd| !valid_cwd(cwd))
    {
        return Err(invalid(
            "import identity, metadata, or working directory is invalid",
        ));
    }
    if input.format_version != 3
        || input.converter_version == 0
        || input.source.media_type != "application/x-ndjson"
        || input.source.byte_length == 0
        || input.source.byte_length > MAX_SOURCE_BYTES
        || !valid_digest(&input.source.sha256)
        || input.entries.len() > MAX_ENTRIES
        || input.heads.len() > input.entries.len()
    {
        return Err(invalid(
            "import source version, artifact, or size is invalid",
        ));
    }
    if input.issue_counts.len() > 128
        || input.issue_counts.iter().any(|(code, count)| {
            code.is_empty()
                || code.len() > 128
                || !code
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                || *count == 0
        })
        || (!input.issue_counts.is_empty() && !input.read_only)
    {
        return Err(invalid("import compatibility findings are invalid"));
    }
    Ok(())
}

fn bounded_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_ID_BYTES && !id.contains('\0')
}

fn valid_cwd(cwd: &str) -> bool {
    cwd.len() <= 16_384 && !cwd.contains('\0') && Path::new(cwd).is_absolute()
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn parse_id<T: std::str::FromStr>(value: &str) -> Result<T> {
    value
        .parse()
        .map_err(|_| StoreError::Corrupt("invalid legacy import ledger ID".into()))
}

fn invalid(message: &str) -> StoreError {
    StoreError::Invalid(message.into())
}

fn publish(
    tx: &Connection,
    request: &LegacyImportRequest,
    mut prepared: PreparedImport,
    graph: ImportGraph,
    latest: Option<&LegacyImportRevision>,
    reconvert: bool,
    now: TimestampMs,
) -> Result<LegacyImportRevision> {
    let before = last_sequence(tx)?;
    let revision = increment(latest.map_or(0, |previous| previous.revision))?;
    let session_id = latest.map_or_else(SessionId::new, |previous| previous.session_id);
    let branches: Vec<_> = graph
        .branch_heads
        .iter()
        .map(|head| Branch {
            id: BranchId::new(),
            session_id,
            head: *head,
            context_revision: graph.head_depth(*head),
        })
        .collect();
    let reopened_branch = branches[0].id;
    if latest.is_none() {
        create_imported_session(tx, request, &prepared, session_id, reopened_branch, now)?;
    }
    for branch in &branches {
        commands::insert_branch(tx, branch)?;
        emit(tx, session_id, Event::BranchCreated(branch.clone()), now)?;
    }
    let mut created_nodes = 0;
    for (index, entry) in prepared.entries.iter_mut().enumerate() {
        if verify_existing_node(tx, &prepared.source_identity, session_id, entry)? {
            continue;
        }
        let node = ConversationNode {
            step_ms: None,
            id: entry.id,
            session_id,
            branch_id: branches[graph.branch_for_entry[index]].id,
            parent: entry.parent,
            payload: std::mem::replace(
                &mut entry.payload,
                NodePayload::SystemPatch(SystemPatch::default()),
            ),
            created_at: entry.created_at,
        };
        let record = json(&node)?;
        tx.execute(
            "INSERT INTO nodes(id,session_id,branch_id,parent_id,record) VALUES (?1,?2,?3,?4,?5)",
            params![
                node.id.to_string(),
                session_id.to_string(),
                node.branch_id.to_string(),
                node.parent.map(|id| id.to_string()),
                record
            ],
        )?;
        emit(
            tx,
            session_id,
            Event::NodeAppended {
                node,
                context_revision: graph.depth[index],
            },
            now,
        )?;
        created_nodes += 1;
    }
    if reconvert && let Some(previous) = latest {
        select_reconverted_branch(tx, previous, &branches, &prepared.entries, &graph, now)?;
    }
    let last_event = emit(
        tx,
        session_id,
        Event::LegacyImportPublished {
            revision,
            source_sha256: prepared.source.sha256.clone(),
            format_version: prepared.format_version,
            reopened_branch,
            entry_count: prepared.entries.len() as u64,
            created_nodes,
            read_only: prepared.read_only,
        },
        now,
    )?;
    let record = LegacyImportRevision {
        source_identity: prepared.source_identity,
        revision,
        source: prepared.source,
        format_version: prepared.format_version,
        converter_version: prepared.converter_version,
        original_session_id: prepared.original_session_id,
        original_parent_session: prepared.parent_session,
        source_cwd: prepared.source_cwd,
        cwd_override: request.cwd_override.clone(),
        original_name: prepared.name,
        original_created_at: prepared.created_at,
        issue_counts: prepared.issue_counts,
        read_only: prepared.read_only,
        session_id,
        reopened_branch,
        reopened_head: prepared.reopened_head,
        entry_count: prepared.entries.len(),
        first_event: increment(before)?,
        last_event,
    };
    save_revision(tx, &record, &prepared.entries, &branches)?;
    Ok(record)
}

fn create_imported_session(
    tx: &Connection,
    request: &LegacyImportRequest,
    input: &PreparedImport,
    id: SessionId,
    active_branch: BranchId,
    now: TimestampMs,
) -> Result<()> {
    let cwd = request
        .cwd_override
        .clone()
        .or_else(|| input.source_cwd.clone().filter(|cwd| valid_cwd(cwd)))
        .unwrap_or_default();
    let name = input
        .name
        .as_deref()
        .filter(|name| name.len() <= MAX_ID_BYTES && !name.chars().any(char::is_control))
        .unwrap_or_default()
        .to_owned();
    let created_at = input.created_at.unwrap_or(now);
    sql_integer(created_at)?;
    let chat = Session {
        id,
        root_id: id,
        parent_id: None,
        copied_from: None,
        cwd,
        name,
        environment: None,
        active_branch,
        metadata_revision: 0,
        created_at,
        updated_at: now,
        archived: false,
        binding: None,
    };
    crate::first_turn::check_destination(tx, id)?;
    tx.execute(
        "INSERT INTO sessions(id,root_id,parent_id,active_branch,metadata_revision,updated_at,archived,record)
         VALUES (?1,?1,NULL,?2,0,?3,0,?4)",
        params![id.to_string(), active_branch.to_string(), sql_integer(now)?, json(&chat)?],
    )?;
    tx.execute(
        "INSERT INTO mailbox_cursors(session_id) VALUES (?1)",
        [id.to_string()],
    )?;
    emit(tx, id, Event::SessionCreated(chat), now)?;
    Ok(())
}

fn verify_existing_node(
    tx: &Connection,
    identity: &str,
    session_id: SessionId,
    entry: &PreparedImportEntry,
) -> Result<bool> {
    let loaded = match node(tx, entry.id) {
        Ok(node) => node,
        Err(StoreError::NotFound { .. }) => return Ok(false),
        Err(error) => return Err(error),
    };
    let source_matches: bool = tx.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM {ENTRIES} WHERE node_id=?1 AND identity=?2
          AND source_id=?3 AND source_sha256=?4 AND source_parent_id IS ?5)"
        ),
        params![
            entry.id.to_string(),
            identity,
            entry.source_id,
            entry.source_sha256,
            entry.source_parent_id
        ],
        |row| row.get(0),
    )?;
    if !source_matches
        || loaded.session_id != session_id
        || loaded.parent != entry.parent
        || loaded.created_at != entry.created_at
        || loaded.payload != entry.payload
    {
        return Err(StoreError::Conflict(
            "reused imported node does not match its immutable source mapping and payload".into(),
        ));
    }
    Ok(true)
}

fn save_revision(
    tx: &Connection,
    imported: &LegacyImportRevision,
    entries: &[PreparedImportEntry],
    branches: &[Branch],
) -> Result<()> {
    let revision = sql_integer(imported.revision)?;
    tx.execute(
        &format!(
            "INSERT INTO {SOURCES}(identity,original_session_id,session_id,latest_revision)
         VALUES (?1,?2,?3,?4)
         ON CONFLICT(identity) DO UPDATE SET latest_revision=excluded.latest_revision"
        ),
        params![
            imported.source_identity,
            imported.original_session_id,
            imported.session_id.to_string(),
            revision
        ],
    )?;
    tx.execute(
        &format!("INSERT INTO {REVISIONS}(identity,revision,source_sha256,format_version,read_only,record)
         VALUES (?1,?2,?3,?4,?5,?6)"),
        params![imported.source_identity, revision, imported.source.sha256, imported.format_version, imported.read_only, json(imported)?],
    )?;
    let mut insert_entry = tx.prepare(
        &format!("INSERT INTO {ENTRIES}(identity,revision,source_id,source_parent_id,source_line,source_sha256,node_id)
         VALUES (?1,?2,?3,?4,?5,?6,?7)"),
    )?;
    for entry in entries {
        insert_entry.execute(params![
            imported.source_identity,
            revision,
            entry.source_id,
            entry.source_parent_id,
            sql_integer(entry.source_line as u64)?,
            entry.source_sha256,
            entry.id.to_string()
        ])?;
    }
    let mut insert_branch = tx.prepare(&format!(
        "INSERT INTO {BRANCHES}(identity,revision,branch_id,imported_head,position)
         VALUES (?1,?2,?3,?4,?5)"
    ))?;
    for (position, branch) in branches.iter().enumerate() {
        insert_branch.execute(params![
            imported.source_identity,
            revision,
            branch.id.to_string(),
            branch.head.map(|head| head.to_string()),
            sql_integer(position as u64)?
        ])?;
    }
    Ok(())
}
