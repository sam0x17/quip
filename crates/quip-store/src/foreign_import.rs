//! The external conversation import ledger, and the transaction that turns a
//! converted transcript into a new chat.
//!
//! Callers convert the transcript and write every blob it references (the
//! sanitized source, sidecars, bounded tool output) before entering this
//! layer, so the transaction inserts rows only: the chat, its single branch,
//! the nodes in parent-first order (boundary notices included), an optional
//! fit checkpoint, the ledger revision and entries, the receipt and a
//! `ForeignImportPublished` event. Nothing imported runs: no runs, tool
//! invocations, goals or mail are created, and the chat counts as imported
//! history that needs a new user turn before execution.

use crate::*;
use rusqlite::types::Value;
use serde::Deserialize;
use std::collections::HashSet;

/// The most nodes one import creates, twice the source entries the
/// materialization window keeps (75,000) to leave room for the notices,
/// synthetic results and metadata Quip adds. The maximum commits in one
/// transaction within the 2-second target that `tests/foreign_import.rs`
/// checks, so an import never holds the journal for long.
pub const MAX_FOREIGN_NODES: usize = 150_000;
/// The largest consumed transcript, after decompression.
pub const MAX_FOREIGN_SOURCE_BYTES: u64 = 256 * 1024 * 1024;
/// The largest serialized payload of one imported node. Its journal record
/// also holds the node's ids, and its event wraps the record.
pub const MAX_FOREIGN_PAYLOAD_BYTES: usize = MAX_RECORD_BYTES - 1024;
/// The longest title an import records.
pub const MAX_FOREIGN_TITLE_BYTES: usize = 16 * 1024;
const MAX_KEY_BYTES: usize = 1024;
const MAX_PROVENANCE_BYTES: usize = 16 * 1024;
/// The page cache during an import, as SQLite's negative KiB count.
const IMPORT_CACHE_KIB: i64 = -256 * 1024;

/// What a ledger entry stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForeignEntryRole {
    /// One source message.
    Message,
    /// Several source lines merged into one node, such as Claude's split
    /// assistant blocks.
    Merged,
    ToolResult,
    /// The source's own summary, or the fit checkpoint.
    Checkpoint,
    /// Model, reasoning or usage facts, kept as imported metadata.
    Metadata,
    /// Written by Quip, such as the result for a call the source recorded
    /// none for.
    Synthetic,
    /// A boundary notice.
    Notice,
}

impl ForeignEntryRole {
    fn as_str(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::Merged => "merged",
            Self::ToolResult => "tool_result",
            Self::Checkpoint => "checkpoint",
            Self::Metadata => "metadata",
            Self::Synthetic => "synthetic",
            Self::Notice => "notice",
        }
    }
}

/// Identifies one conversion of one source file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignSourceIdentity {
    pub format: ExternalAgent,
    /// The source conversation or thread id.
    pub external_session_id: String,
    /// SHA-256 of the source's canonical path, computed by the client.
    pub source_path_sha256: String,
    /// SHA-256 of the consumed bytes as uploaded.
    pub consumed_sha256: String,
    pub converter_version: u32,
}

/// The new chat's local binding and the settings the history was fitted
/// with. Together with the identity they make the receipt's request hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignImportRequest {
    pub command_id: CommandId,
    /// An absolute directory on this machine.
    pub cwd: String,
    pub cwd_source: CwdSource,
    /// A snapshot captured by the importing client.
    pub environment: EnvironmentId,
    /// `None` when no fit was planned.
    pub policy: Option<FitPolicy>,
}

/// One prepared node and its ledger entry.
#[derive(Clone, Debug, PartialEq)]
pub struct PreparedForeignNode {
    /// Unique within the import: a Claude `uuid`, `line:<n>` for Codex, or a
    /// Quip key such as `notice:start` or `syn:<call id>`.
    pub source_key: String,
    /// The nearest kept source ancestor's key.
    pub source_parent_key: Option<String>,
    /// The first source line (1-based); 0 for nodes Quip wrote.
    pub source_ordinal: u64,
    /// SHA-256 of the source line, or of what the node was made from.
    pub source_sha256: String,
    pub role: ForeignEntryRole,
    /// Facts about the source that are not part of the payload.
    pub provenance: Option<serde_json::Value>,
    pub id: NodeId,
    /// The previous node; the chain is linear.
    pub parent: Option<NodeId>,
    pub created_at: TimestampMs,
    pub payload: NodePayload,
}

/// A checkpoint appended after the imported history so the chat fits its
/// context. The store builds the payload as native compaction does.
#[derive(Clone, Debug, PartialEq)]
pub struct ForeignCheckpoint {
    pub id: NodeId,
    pub summary: String,
    /// The oldest imported node kept verbatim after the checkpoint.
    pub first_kept: Option<NodeId>,
    pub system_checkpoint: SystemPatch,
}

/// Counts and facts about an import, kept in the ledger. None of them hold
/// source text.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignImportDetails {
    pub turns: u64,
    pub spliced_harness: u64,
    pub findings: FindingCounts,
    pub redactions: u32,
    /// Problems the projection check found, by kind.
    #[serde(default)]
    pub issue_counts: std::collections::BTreeMap<String, u64>,
    /// Tool-result sidecars stored with the import.
    #[serde(default)]
    pub sidecars: Vec<BlobRef>,
    #[serde(default)]
    pub fit: Option<FitSummary>,
}

/// A converted transcript, ready for its transaction.
#[derive(Clone, Debug)]
pub struct PreparedForeignImport {
    pub identity: ForeignSourceIdentity,
    /// The transcript's file name; full paths stay on the client.
    pub source_file: String,
    pub consumed_bytes: u64,
    /// The sanitized source, already in the blob store.
    pub stored: BlobRef,
    /// The first source turn that became nodes (1-based).
    pub materialized_from_turn: u64,
    pub read_only: bool,
    pub title: Option<String>,
    pub source_cwd: Option<String>,
    pub created_at: Option<TimestampMs>,
    /// Parent first, as one linear chain.
    pub entries: Vec<PreparedForeignNode>,
    pub checkpoint: Option<ForeignCheckpoint>,
    pub details: ForeignImportDetails,
}

/// One committed import, as the ledger records it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignImportRevision {
    pub source_id: String,
    pub revision: Revision,
    pub identity: ForeignSourceIdentity,
    pub source_file: String,
    pub consumed_bytes: u64,
    pub stored: BlobRef,
    pub materialized_from_turn: u64,
    pub read_only: bool,
    pub title: Option<String>,
    pub source_cwd: Option<String>,
    pub cwd: String,
    pub cwd_source: CwdSource,
    pub session_id: SessionId,
    pub branch_id: BranchId,
    /// The last imported node, before any checkpoint.
    pub imported_head: NodeId,
    pub checkpoint: Option<NodeId>,
    pub entry_count: u64,
    pub details: ForeignImportDetails,
    pub imported_at: TimestampMs,
    pub first_event: EventSequence,
    pub last_event: EventSequence,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignImportOutcome {
    pub revision: ForeignImportRevision,
    pub session: Session,
    /// False for a command retry and for bytes that were already imported.
    pub applied: bool,
}

/// What a Quip export says about a foreign import: never the source, its
/// path or its blob.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForeignImportMetadata {
    pub format: ExternalAgent,
    pub external_session_id: String,
    pub revision: Revision,
    pub consumed_sha256: String,
    pub consumed_bytes: u64,
    pub stored_sha256: String,
    pub converter_version: u32,
    pub materialized_from_turn: u64,
    pub read_only: bool,
    pub entries: u64,
    pub checkpoint: bool,
}

impl ForeignImportMetadata {
    fn of(revision: &ForeignImportRevision) -> Self {
        Self {
            format: revision.identity.format,
            external_session_id: revision.identity.external_session_id.clone(),
            revision: revision.revision,
            consumed_sha256: revision.identity.consumed_sha256.clone(),
            consumed_bytes: revision.consumed_bytes,
            stored_sha256: revision.stored.sha256.clone(),
            converter_version: revision.identity.converter_version,
            materialized_from_turn: revision.materialized_from_turn,
            read_only: revision.read_only,
            entries: revision.entry_count,
            checkpoint: revision.checkpoint.is_some(),
        }
    }

    /// Checks a record read from an export.
    pub(crate) fn validate(&self) -> Result<()> {
        if !bounded_external_id(&self.external_session_id)
            || self.revision == 0
            || !valid_digest(&self.consumed_sha256)
            || !valid_digest(&self.stored_sha256)
            || self.converter_version == 0
            || self.materialized_from_turn == 0
            || self.consumed_bytes > MAX_FOREIGN_SOURCE_BYTES
            || self.entries > MAX_FOREIGN_NODES as u64
        {
            return Err(invalid("an exported foreign import record is invalid"));
        }
        sql_integer(self.revision)?;
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct ReceiptResult {
    session_id: SessionId,
    source_id: String,
    revision: Revision,
}

// Import normally creates fresh session and ledger identifiers. Benchmark
// fixtures need stable IDs, so prepare only the schema part of the import.
#[cfg(feature = "bench")]
impl Store {
    /// Apply the migration for Antigravity histories in a synthetic journal.
    #[doc(hidden)]
    pub fn prepare_benchmark_import_ledger(&mut self) -> Result<()> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        schema::activate_interchange(
            &tx,
            self.path.as_deref(),
            schema::ANTIGRAVITY_SCHEMA_VERSION,
        )?;
        crate::txn::commit(tx, "foreign_import.schema", self.path.as_deref())
    }
}

impl Store {
    /// What the ledger knows about a source: the chat holding these exact
    /// bytes from this path, else the newest chat holding any import of the
    /// same session.
    pub fn foreign_import_status(
        &self,
        identity: &ForeignSourceIdentity,
    ) -> Result<ReimportStatus> {
        status(&self.connection, identity)
    }

    /// The import of these exact bytes from this path, if there is one.
    pub fn find_foreign_import(
        &self,
        identity: &ForeignSourceIdentity,
    ) -> Result<Option<ForeignImportRevision>> {
        if !schema_available(&self.connection)? {
            return Ok(None);
        }
        unchanged(&self.connection, identity)
    }

    /// Recover the outcome of a command that may already have committed.
    pub fn replay_foreign_import(
        &self,
        request: &ForeignImportRequest,
        identity: &ForeignSourceIdentity,
    ) -> Result<Option<ForeignImportOutcome>> {
        if !schema_available(&self.connection)? {
            return Ok(None);
        }
        replay(
            &self.connection,
            request.command_id,
            &request_hash(request, identity)?,
        )
    }

    /// The newest foreign import committed into a chat.
    pub fn session_foreign_import(&self, id: SessionId) -> Result<Option<ForeignImportRevision>> {
        Ok(revisions(&self.connection, id)?.pop())
    }

    /// Create a chat from a converted transcript in one short transaction.
    /// Repeating a command returns its receipt; importing bytes that are
    /// already imported from the same path returns their chat.
    pub fn import_foreign(
        &mut self,
        request: &ForeignImportRequest,
        prepared: PreparedForeignImport,
        now: TimestampMs,
    ) -> Result<ForeignImportOutcome> {
        sql_integer(now)?;
        validate(request, &prepared)?;
        let hash = request_hash(request, &prepared.identity)?;
        // The schema step commits on its own, so an import that fails later
        // does not repeat the pre-migration backup on every retry.
        {
            let tx = self
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            if schema_available(&tx)?
                && let Some(outcome) = replay(&tx, request.command_id, &hash)?
            {
                return Ok(outcome);
            }
            let target = if prepared.identity.format == ExternalAgent::Antigravity {
                schema::ANTIGRAVITY_SCHEMA_VERSION
            } else {
                schema::INTERCHANGE_SCHEMA_VERSION
            };
            if schema::version(&tx)? < target {
                schema::activate_interchange(&tx, self.path.as_deref(), target)?;
                crate::txn::commit(tx, "foreign_import.schema", self.path.as_deref())?;
            }
        }
        // Each insert keeps a statement journal for its triggers and foreign
        // keys. In memory it costs little; in a temporary file it would
        // dominate a large import. A larger page cache keeps the new rows
        // out of the write-ahead log until the commit.
        let c = &self.connection;
        let temp_store: i64 = c.pragma_query_value(None, "temp_store", |row| row.get(0))?;
        let cache_size: i64 = c.pragma_query_value(None, "cache_size", |row| row.get(0))?;
        c.pragma_update(None, "temp_store", "MEMORY")?;
        c.pragma_update(None, "cache_size", IMPORT_CACHE_KIB)?;
        let result = self.commit_foreign(request, prepared, &hash, now);
        let c = &self.connection;
        let restored = c
            .pragma_update(None, "temp_store", temp_store)
            .and_then(|()| c.pragma_update(None, "cache_size", cache_size));
        let outcome = result?;
        restored?;
        Ok(outcome)
    }

    fn commit_foreign(
        &mut self,
        request: &ForeignImportRequest,
        prepared: PreparedForeignImport,
        hash: &str,
        now: TimestampMs,
    ) -> Result<ForeignImportOutcome> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(outcome) = replay(&tx, request.command_id, hash)? {
            return Ok(outcome);
        }
        if let Some(saved) = unchanged(&tx, &prepared.identity)? {
            insert_receipt(&tx, request.command_id, hash, &saved)?;
            let chat = session(&tx, saved.session_id)?;
            crate::txn::commit(tx, "foreign_import.publish", self.path.as_deref())?;
            return Ok(ForeignImportOutcome {
                revision: saved,
                session: chat,
                applied: false,
            });
        }
        let saved = publish(&tx, request, prepared, now)?;
        insert_receipt(&tx, request.command_id, hash, &saved)?;
        let chat = session(&tx, saved.session_id)?;
        crate::txn::commit(tx, "foreign_import.publish", self.path.as_deref())?;
        Ok(ForeignImportOutcome {
            revision: saved,
            session: chat,
            applied: true,
        })
    }
}

pub(crate) fn schema_available(c: &Connection) -> Result<bool> {
    Ok(schema::version(c)? >= schema::INTERCHANGE_SCHEMA_VERSION)
}

/// Whether a chat was created by an external conversation import.
pub(crate) fn is_foreign_session(c: &Connection, id: SessionId) -> Result<bool> {
    if !schema_available(c)? {
        return Ok(false);
    }
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM foreign_import_sources WHERE session_id = ?1)",
        [id.to_string()],
        |row| row.get(0),
    )?)
}

/// Whether a branch holds history from a read-only foreign import: it is
/// the import's branch, or its head is an imported node of one.
pub(crate) fn is_read_only_branch(c: &Connection, branch: &Branch) -> Result<bool> {
    if !schema_available(c)? {
        return Ok(false);
    }
    Ok(c.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM foreign_import_revisions
            WHERE read_only = 1 AND json_extract(record, '$.branch_id') = ?1)
         OR EXISTS(
            SELECT 1 FROM foreign_import_entries e
            JOIN foreign_import_revisions r USING (source_id, revision)
            WHERE r.read_only = 1 AND e.node_id = ?2)",
        params![branch.id.to_string(), branch.head.map(|id| id.to_string())],
        |row| row.get(0),
    )?)
}

/// The foreign imports of a chat as a Quip export describes them.
pub(crate) fn export_metadata(c: &Connection, id: SessionId) -> Result<Vec<ForeignImportMetadata>> {
    Ok(revisions(c, id)?
        .iter()
        .map(ForeignImportMetadata::of)
        .collect())
}

fn revisions(c: &Connection, id: SessionId) -> Result<Vec<ForeignImportRevision>> {
    if !schema_available(c)? {
        return Ok(Vec::new());
    }
    let mut statement = c.prepare(
        "SELECT r.record FROM foreign_import_sources s
         JOIN foreign_import_revisions r ON r.source_id = s.id
         WHERE s.session_id = ?1 ORDER BY s.created_at, s.rowid, r.revision",
    )?;
    let rows = statement.query_map([id.to_string()], |row| row.get::<_, String>(0))?;
    rows.map(|record| {
        let record = record?;
        check_record(&record)?;
        Ok(serde_json::from_str(&record)?)
    })
    .collect()
}

fn status(c: &Connection, identity: &ForeignSourceIdentity) -> Result<ReimportStatus> {
    if !schema_available(c)? {
        return Ok(ReimportStatus::New);
    }
    if let Some(saved) = unchanged(c, identity)? {
        return Ok(ReimportStatus::Unchanged {
            session: saved.session_id,
        });
    }
    let earlier: Option<String> = c
        .query_row(
            "SELECT session_id FROM foreign_import_sources
             WHERE format = ?1 AND external_session_id = ?2
             ORDER BY created_at DESC, rowid DESC LIMIT 1",
            params![format_name(identity.format), identity.external_session_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match earlier {
        Some(id) => ReimportStatus::EarlierImportExists {
            session: parse_id(&id)?,
        },
        None => ReimportStatus::New,
    })
}

fn unchanged(
    c: &Connection,
    identity: &ForeignSourceIdentity,
) -> Result<Option<ForeignImportRevision>> {
    let record: Option<String> = c
        .query_row(
            "SELECT r.record FROM foreign_import_sources s
             JOIN foreign_import_revisions r ON r.source_id = s.id
             WHERE s.format = ?1 AND s.external_session_id = ?2 AND s.source_path_sha256 = ?3
               AND r.consumed_sha256 = ?4 AND r.converter_version = ?5
             ORDER BY s.created_at DESC, s.rowid DESC, r.revision DESC LIMIT 1",
            params![
                format_name(identity.format),
                identity.external_session_id,
                identity.source_path_sha256,
                identity.consumed_sha256,
                identity.converter_version
            ],
            |row| row.get(0),
        )
        .optional()?;
    record
        .map(|record| {
            check_record(&record)?;
            Ok(serde_json::from_str(&record)?)
        })
        .transpose()
}

/// Compare the identity replay actually decodes with the ledger. SQLite's
/// JSON operators accept duplicate keys that replay would refuse.
pub(crate) fn check_receipts(db: &Connection) -> Result<()> {
    let mut receipts = db.prepare(
        "SELECT r.result, r.source_id, r.revision, s.session_id
           FROM foreign_import_receipts r
           JOIN foreign_import_sources s ON s.id = r.source_id",
    )?;
    let mut rows = receipts.query([])?;
    let invalid = || StoreError::Corrupt("invalid foreign import receipt identity".into());
    while let Some(row) = rows.next()? {
        let encoded: String = row.get(0)?;
        check_record(&encoded)?;
        let result: ReceiptResult = serde_json::from_str(&encoded).map_err(|_| invalid())?;
        if result.source_id != row.get::<_, String>(1)?
            || Some(result.revision) != u64::try_from(row.get::<_, i64>(2)?).ok()
            || result.session_id.to_string() != row.get::<_, String>(3)?
        {
            return Err(invalid());
        }
    }
    Ok(())
}

fn replay(c: &Connection, id: CommandId, hash: &str) -> Result<Option<ForeignImportOutcome>> {
    let receipt: Option<(String, String)> = c
        .query_row(
            "SELECT request_hash, result FROM foreign_import_receipts WHERE id = ?1",
            [id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((stored, result)) = receipt else {
        return Ok(None);
    };
    if stored != hash {
        return Err(StoreError::Conflict(
            "import request ID was used with different input".into(),
        ));
    }
    let result: ReceiptResult = serde_json::from_str(&result)?;
    let record: String = c.query_row(
        "SELECT record FROM foreign_import_revisions WHERE source_id = ?1 AND revision = ?2",
        params![result.source_id, sql_integer(result.revision)?],
        |row| row.get(0),
    )?;
    check_record(&record)?;
    Ok(Some(ForeignImportOutcome {
        revision: serde_json::from_str(&record)?,
        session: session(c, result.session_id)?,
        applied: false,
    }))
}

fn insert_receipt(
    c: &Connection,
    id: CommandId,
    hash: &str,
    saved: &ForeignImportRevision,
) -> Result<()> {
    let result = ReceiptResult {
        session_id: saved.session_id,
        source_id: saved.source_id.clone(),
        revision: saved.revision,
    };
    c.execute(
        "INSERT INTO foreign_import_receipts(id, request_hash, source_id, revision, result)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            id.to_string(),
            hash,
            saved.source_id,
            sql_integer(saved.revision)?,
            json(&result)?
        ],
    )?;
    Ok(())
}

fn request_hash(
    request: &ForeignImportRequest,
    identity: &ForeignSourceIdentity,
) -> Result<String> {
    intent_hash(&(
        "foreign_import_v1",
        identity,
        &request.policy,
        &request.cwd,
        request.cwd_source,
    ))
}

fn format_name(format: ExternalAgent) -> &'static str {
    match format {
        ExternalAgent::ClaudeCode => "claude_code",
        ExternalAgent::Codex => "codex",
        ExternalAgent::Antigravity => "antigravity",
    }
}

fn bounded_external_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control)
}

fn bounded_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= MAX_KEY_BYTES && !key.contains('\0')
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

fn invalid(message: &str) -> StoreError {
    StoreError::Invalid(message.into())
}

fn parse_id<T: std::str::FromStr>(value: &str) -> Result<T> {
    value
        .parse()
        .map_err(|_| StoreError::Corrupt("invalid foreign import ledger ID".into()))
}

/// Checks what an import records about its source besides the nodes: the
/// file's basename, its title and the folder it records. The import
/// transaction runs it; a converter runs it before asking to commit.
pub fn check_foreign_descriptors(
    source_file: &str,
    title: Option<&str>,
    source_cwd: Option<&str>,
) -> Result<()> {
    if source_file.is_empty()
        || source_file.len() > 255
        || source_file.contains('/')
        || source_file.chars().any(char::is_control)
        || source_cwd.is_some_and(|cwd| cwd.len() > 16_384 || cwd.contains('\0'))
        || title.is_some_and(|title| title.len() > MAX_FOREIGN_TITLE_BYTES)
    {
        return Err(invalid(
            "the import's file name, title or recorded folder is invalid",
        ));
    }
    Ok(())
}

/// Checks an import's nodes and checkpoint as the import transaction will:
/// one linear chain with unique bounded keys, payloads that fit a journal
/// record and pass the content rules of imported history, and a checkpoint
/// that keeps one of the nodes. A converter runs it before asking to commit,
/// so a conversion the journal would refuse is refused in its preview.
pub fn check_foreign_entries(
    entries: &[PreparedForeignNode],
    checkpoint: Option<&ForeignCheckpoint>,
    read_only: bool,
) -> Result<()> {
    if entries.is_empty() || entries.len() > MAX_FOREIGN_NODES {
        return Err(invalid("the import's source or size is invalid"));
    }
    let mut keys = HashSet::with_capacity(entries.len());
    let mut ids = HashSet::with_capacity(entries.len() + 1);
    let mut previous = None;
    for entry in entries {
        if entry.parent != previous
            || !ids.insert(entry.id)
            || !bounded_key(&entry.source_key)
            || !keys.insert(entry.source_key.as_str())
            || entry
                .source_parent_key
                .as_deref()
                .is_some_and(|key| !bounded_key(key))
            || !valid_digest(&entry.source_sha256)
            || entry.provenance.as_ref().is_some_and(|value| {
                serde_json::to_vec(value).map_or(true, |bytes| bytes.len() > MAX_PROVENANCE_BYTES)
            })
        {
            return Err(invalid(
                "the import's entries are not one linear chain with unique keys",
            ));
        }
        sql_integer(entry.source_ordinal)?;
        sql_integer(entry.created_at)?;
        if validate_record_size_within(&entry.payload, MAX_FOREIGN_PAYLOAD_BYTES).is_err() {
            return Err(invalid(
                "an imported entry is larger than one journal record holds",
            ));
        }
        transfer::validate_imported_payload(&entry.payload)?;
        previous = Some(entry.id);
    }
    if let Some(checkpoint) = checkpoint {
        if !ids.insert(checkpoint.id)
            || checkpoint.first_kept.is_some_and(|id| !ids.contains(&id))
            || keys.contains("fit")
        {
            return Err(invalid("the import's checkpoint is invalid"));
        }
        if read_only {
            return Err(invalid("a read-only import cannot be fitted"));
        }
        let payload = compact::checkpoint_payload(
            checkpoint.summary.clone(),
            checkpoint.first_kept,
            entries.len() as u64,
            checkpoint.system_checkpoint.clone(),
        )?;
        // An import writes no schema step, so its checkpoint holds the
        // system prompt as text.
        if crate::commands::section_blobs(&payload).next().is_some() {
            return Err(invalid(
                "the import's checkpoint must hold its system sections as text",
            ));
        }
        if validate_record_size_within(&payload, MAX_FOREIGN_PAYLOAD_BYTES).is_err() {
            return Err(invalid(
                "the import's checkpoint is larger than one journal record holds",
            ));
        }
    }
    Ok(())
}

fn validate(request: &ForeignImportRequest, prepared: &PreparedForeignImport) -> Result<()> {
    let identity = &prepared.identity;
    if !valid_cwd(&request.cwd)
        || request.policy.is_some_and(|policy| !policy.is_valid())
        || !bounded_external_id(&identity.external_session_id)
        || !valid_digest(&identity.source_path_sha256)
        || !valid_digest(&identity.consumed_sha256)
        || identity.converter_version == 0
        || prepared.consumed_bytes > MAX_FOREIGN_SOURCE_BYTES
        || prepared.materialized_from_turn == 0
    {
        return Err(invalid(
            "the import's identity, metadata or working directory is invalid",
        ));
    }
    check_foreign_descriptors(
        &prepared.source_file,
        prepared.title.as_deref(),
        prepared.source_cwd.as_deref(),
    )?;
    if prepared.stored.media_type != "application/x-ndjson"
        || prepared.stored.byte_length == 0
        || prepared.stored.byte_length > MAX_FOREIGN_SOURCE_BYTES
        || !valid_digest(&prepared.stored.sha256)
    {
        return Err(invalid("the import's source or size is invalid"));
    }
    if let Some(created_at) = prepared.created_at {
        sql_integer(created_at)?;
    }
    check_foreign_entries(
        &prepared.entries,
        prepared.checkpoint.as_ref(),
        prepared.read_only,
    )
}

fn publish(
    tx: &Connection,
    request: &ForeignImportRequest,
    prepared: PreparedForeignImport,
    now: TimestampMs,
) -> Result<ForeignImportRevision> {
    let first_event = increment(last_sequence(tx)?)?;
    let session_id = SessionId::new();
    let branch_id = BranchId::new();
    let source_id = uuid::Uuid::now_v7().to_string();
    let revision: Revision = 1;
    let imported_head = prepared
        .entries
        .last()
        .map(|entry| entry.id)
        .ok_or_else(|| invalid("an import needs at least one entry"))?;
    let history = prepared.entries.len() as u64;
    let checkpoint = prepared
        .checkpoint
        .map(|checkpoint| {
            // The checkpoint follows every imported node, so it summarizes
            // the branch at the revision the history reaches.
            let payload = compact::checkpoint_payload(
                checkpoint.summary,
                checkpoint.first_kept,
                history,
                checkpoint.system_checkpoint,
            )?;
            Ok::<_, StoreError>((checkpoint.id, payload))
        })
        .transpose()?;
    let head = checkpoint.as_ref().map_or(imported_head, |(id, _)| *id);
    let total = history + u64::from(checkpoint.is_some());
    let created_at = prepared.created_at.unwrap_or(now).min(now);
    let name = prepared
        .title
        .as_deref()
        .map(one_line_name)
        .filter(|name| name.len() <= 1024)
        .unwrap_or_default();
    let chat = Session {
        id: session_id,
        root_id: session_id,
        parent_id: None,
        copied_from: None,
        cwd: request.cwd.clone(),
        name,
        environment: Some(request.environment),
        active_branch: branch_id,
        metadata_revision: 0,
        created_at,
        updated_at: now,
        archived: false,
        binding: None,
    };
    crate::first_turn::check_destination(tx, session_id)?;
    tx.execute(
        "INSERT INTO sessions(id,root_id,parent_id,active_branch,metadata_revision,updated_at,archived,record)
         VALUES (?1,?1,NULL,?2,0,?3,0,?4)",
        params![
            session_id.to_string(),
            branch_id.to_string(),
            sql_integer(now)?,
            json(&chat)?
        ],
    )?;
    tx.execute(
        "INSERT INTO mailbox_cursors(session_id) VALUES (?1)",
        [session_id.to_string()],
    )?;
    emit(tx, session_id, Event::SessionCreated(chat), now)?;
    let branch = Branch {
        id: branch_id,
        session_id,
        head: Some(head),
        context_revision: total,
    };
    commands::insert_branch(tx, &branch)?;
    emit(tx, session_id, Event::BranchCreated(branch), now)?;

    let key = session_id.to_string();
    let branch_key = branch_id.to_string();
    let recorded_at = sql_integer(now)?;
    let mut nodes = Rows::new(tx, "nodes(id,session_id,branch_id,parent_id,record)", 5)?;
    let mut events = Rows::new(tx, "events(version,recorded_at,session_id,event)", 4)?;
    let mut append = |node: ConversationNode, context_revision: Revision| -> Result<()> {
        let record = json(&node)?;
        let event = node_appended_json(&record, context_revision)?;
        nodes.push([
            Value::Text(node.id.to_string()),
            Value::Text(key.clone()),
            Value::Text(branch_key.clone()),
            node.parent
                .map_or(Value::Null, |id| Value::Text(id.to_string())),
            Value::Text(record),
        ])?;
        events.push([
            Value::Integer(i64::from(JOURNAL_VERSION)),
            Value::Integer(recorded_at),
            Value::Text(key.clone()),
            Value::Text(event),
        ])
    };
    let mut ledger = Vec::with_capacity(prepared.entries.len() + 1);
    for (index, entry) in prepared.entries.into_iter().enumerate() {
        let payload = transfer::with_reserved_kinds(without_system_prompt(entry.payload));
        append(
            ConversationNode {
                step_ms: None,
                id: entry.id,
                session_id,
                branch_id,
                parent: entry.parent,
                payload,
                created_at: entry.created_at,
            },
            index as u64 + 1,
        )?;
        ledger.push((
            entry.source_key,
            entry.source_parent_key,
            entry.source_ordinal,
            entry.source_sha256,
            entry.id,
            entry.role,
            entry.provenance,
        ));
    }
    let checkpoint_id = if let Some((id, payload)) = checkpoint {
        let digest = match &payload {
            NodePayload::Compaction { summary, .. } => sha256_hex(summary.as_bytes()),
            _ => unreachable!("checkpoint_payload builds a compaction"),
        };
        append(
            ConversationNode {
                step_ms: None,
                id,
                session_id,
                branch_id,
                parent: Some(imported_head),
                payload,
                created_at: now,
            },
            total,
        )?;
        ledger.push((
            "fit".to_owned(),
            None,
            0,
            digest,
            id,
            ForeignEntryRole::Checkpoint,
            None,
        ));
        Some(id)
    } else {
        None
    };
    nodes.finish()?;
    events.finish()?;

    let last_event = emit(
        tx,
        session_id,
        Event::ForeignImportPublished {
            source_id: source_id.clone(),
            revision,
            agent: prepared.identity.format,
            external_session_id: prepared.identity.external_session_id.clone(),
            consumed_sha256: prepared.identity.consumed_sha256.clone(),
            entry_count: total,
            checkpoint: checkpoint_id,
            read_only: prepared.read_only,
        },
        now,
    )?;
    let saved = ForeignImportRevision {
        source_id,
        revision,
        source_file: prepared.source_file,
        consumed_bytes: prepared.consumed_bytes,
        stored: prepared.stored,
        materialized_from_turn: prepared.materialized_from_turn,
        read_only: prepared.read_only,
        title: prepared.title,
        source_cwd: prepared.source_cwd,
        cwd: request.cwd.clone(),
        cwd_source: request.cwd_source,
        session_id,
        branch_id,
        imported_head,
        checkpoint: checkpoint_id,
        entry_count: total,
        details: prepared.details,
        imported_at: now,
        first_event,
        last_event,
        identity: prepared.identity,
    };
    tx.execute(
        "INSERT INTO foreign_import_sources(id, format, external_session_id, source_path_sha256,
             session_id, created_at, latest_revision)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            saved.source_id,
            format_name(saved.identity.format),
            saved.identity.external_session_id,
            saved.identity.source_path_sha256,
            key,
            recorded_at,
            sql_integer(revision)?
        ],
    )?;
    tx.execute(
        "INSERT INTO foreign_import_revisions(source_id, revision, consumed_sha256, consumed_bytes,
             stored_blob, stored_sha256, converter_version, materialized_from_turn, read_only,
             record, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            saved.source_id,
            sql_integer(revision)?,
            saved.identity.consumed_sha256,
            sql_integer(saved.consumed_bytes)?,
            json(&saved.stored)?,
            saved.stored.sha256,
            saved.identity.converter_version,
            sql_integer(saved.materialized_from_turn)?,
            saved.read_only,
            json(&saved)?,
            recorded_at
        ],
    )?;
    let mut entries = Rows::new(
        tx,
        "foreign_import_entries(source_id,revision,source_key,source_parent_key,source_ordinal,
             source_sha256,node_id,role,provenance)",
        9,
    )?;
    let text = |value: Option<String>| value.map_or(Value::Null, Value::Text);
    for (source_key, parent_key, ordinal, digest, node_id, role, provenance) in ledger {
        entries.push([
            Value::Text(saved.source_id.clone()),
            Value::Integer(sql_integer(revision)?),
            Value::Text(source_key),
            text(parent_key),
            Value::Integer(sql_integer(ordinal)?),
            Value::Text(digest),
            Value::Text(node_id.to_string()),
            Value::Text(role.as_str().to_owned()),
            text(provenance.map(|value| value.to_string())),
        ])?;
    }
    entries.finish()?;
    Ok(saved)
}

/// Rows per multi-row insert. A statement per row would also update
/// `sqlite_sequence` once per row of the journal's autoincrement tables.
const ROWS_PER_INSERT: usize = 64;

/// Inserts rows into one table, [`ROWS_PER_INSERT`] per statement.
struct Rows<'c> {
    c: &'c Connection,
    table: &'static str,
    columns: usize,
    full: rusqlite::Statement<'c>,
    values: Vec<Value>,
}

fn insert_sql(table: &str, columns: usize, rows: usize) -> String {
    let row = format!("({})", vec!["?"; columns].join(","));
    format!("INSERT INTO {table} VALUES {}", vec![row; rows].join(","))
}

impl<'c> Rows<'c> {
    fn new(c: &'c Connection, table: &'static str, columns: usize) -> Result<Self> {
        Ok(Self {
            c,
            table,
            columns,
            full: c.prepare(&insert_sql(table, columns, ROWS_PER_INSERT))?,
            values: Vec::with_capacity(columns * ROWS_PER_INSERT),
        })
    }

    fn push<const N: usize>(&mut self, row: [Value; N]) -> Result<()> {
        debug_assert_eq!(N, self.columns);
        self.values.extend(row);
        if self.values.len() == self.columns * ROWS_PER_INSERT {
            self.full
                .execute(rusqlite::params_from_iter(self.values.drain(..)))?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        if !self.values.is_empty() {
            let rows = self.values.len() / self.columns;
            self.c
                .prepare(&insert_sql(self.table, self.columns, rows))?
                .execute(rusqlite::params_from_iter(self.values.drain(..)))?;
        }
        Ok(())
    }
}

/// `Event::NodeAppended` around an already serialized node, so each of the
/// many nodes an import appends is serialized once.
fn node_appended_json(node: &str, context_revision: Revision) -> Result<String> {
    let event = format!(
        "{{\"type\":\"node_appended\",\"data\":{{\"node\":{node},\"context_revision\":{context_revision}}}}}"
    );
    if event.len() > MAX_RECORD_BYTES {
        return Err(StoreError::Invalid(
            "journal record exceeds 1MiB; large content requires blob storage".into(),
        ));
    }
    Ok(event)
}

/// A title as a chat name: one line without control characters.
fn one_line_name(title: &str) -> String {
    title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|character| !character.is_control())
        .collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_events_match_their_serialized_form() {
        let node = ConversationNode {
            step_ms: None,
            id: NodeId::new(),
            session_id: SessionId::new(),
            branch_id: BranchId::new(),
            parent: Some(NodeId::new()),
            payload: NodePayload::Message(Message::text(Role::User, "synthetic \"quoted\"")),
            created_at: 7,
        };
        let expected = json(&Event::NodeAppended {
            node: node.clone(),
            context_revision: 42,
        })
        .unwrap();
        assert_eq!(
            node_appended_json(&json(&node).unwrap(), 42).unwrap(),
            expected
        );
    }
}
