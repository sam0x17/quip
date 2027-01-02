use super::*;
use crate::legacy_import::{BRANCHES, ENTRIES, REVISIONS, SOURCES};

/// The chat created by an import receives new IDs and this local binding.
/// The recorded source directory and environment are never reused implicitly.
#[derive(Clone, Copy, Debug)]
pub struct SessionImportRequest<'a> {
    /// The result of inspecting the same bytes.
    pub export: &'a InspectedSessionExport,
    /// An absolute directory on this machine.
    pub cwd: &'a str,
    /// A snapshot captured by the importing client.
    pub environment: EnvironmentId,
}

#[derive(Serialize, Deserialize)]
struct ImportRecord {
    original_session_id: SessionId,
    original_name: String,
    original_cwd: String,
    producer: String,
    exported_at: TimestampMs,
    imported_at: TimestampMs,
    first_event: EventSequence,
    last_event: EventSequence,
    /// External imports the exporting journal recorded, kept as
    /// provenance. Their sources never travel.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    foreign_imports: Vec<ForeignImportMetadata>,
}

impl Store {
    /// The chat that already holds an export with this file digest.
    pub fn session_import(&self, sha256: &str) -> Result<Option<SessionId>> {
        imported_session(&self.connection, sha256)
    }

    /// Create a new chat from an inspected native export in one transaction.
    /// Nothing in the export runs: no runs, tool invocations, goals, or mail
    /// are created, and the chat counts as imported history that needs a new
    /// user turn before execution. The file's system prompt records become
    /// inert metadata, so the chat runs under this machine's system prompt and
    /// tools. Repeating an import of the same file returns its chat.
    pub fn import_session_export(
        &mut self,
        reader: impl BufRead,
        blobs: &BlobStore,
        request: SessionImportRequest<'_>,
        now: TimestampMs,
    ) -> Result<(Session, bool)> {
        sql_integer(now)?;
        let sha256 = request.export.sha256.as_str();
        if request.cwd.len() > 16_384
            || request.cwd.contains('\0')
            || !Path::new(request.cwd).is_absolute()
        {
            return Err(invalid(
                "an import requires an absolute bounded working directory",
            ));
        }
        // The schema step commits on its own. Only an inspected file reaches
        // it, and an import that fails later cannot repeat the pre-migration
        // backup of the whole journal on every retry.
        {
            let tx = self
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            if let Some(existing) = imported_session(&tx, sha256)? {
                return Ok((session(&tx, existing)?, false));
            }
            // The native copy stores the source format in session_imports
            // even though it does not create any foreign ledger entries.
            if request.export.has_antigravity {
                schema::activate_interchange(
                    &tx,
                    self.path.as_deref(),
                    schema::ANTIGRAVITY_SCHEMA_VERSION,
                )?;
            } else {
                schema::activate_session_transfer(&tx, self.path.as_deref())?;
            }
            crate::txn::commit(tx, "transfer.import", self.path.as_deref())?;
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(existing) = imported_session(&tx, sha256)? {
            return Ok((session(&tx, existing)?, false));
        }
        let first_event = increment(last_sequence(&tx)?)?;
        let session_id = SessionId::new();
        let mut importer = Importer {
            c: &tx,
            blobs,
            session_id,
            key: session_id.to_string(),
            salt: *session_id.0.as_bytes(),
            request,
            now,
            first_event,
            identity: format!("transfer:{session_id}"),
            graph: Graph::default(),
            branch_revision: None,
            foreign: Vec::new(),
        };
        let (header, digest) = walk(reader, &mut importer)?;
        if digest != sha256 {
            return Err(StoreError::Conflict(
                "the export changed after it was inspected".into(),
            ));
        }
        let chat = importer.finish(&header, &digest)?;
        crate::txn::commit(tx, "transfer.import", self.path.as_deref())?;
        Ok((chat, true))
    }
}

fn imported_session(c: &Connection, sha256: &str) -> Result<Option<SessionId>> {
    if schema::version(c)? < schema::SESSION_TRANSFER_SCHEMA_VERSION {
        return Ok(None);
    }
    let id: Option<String> = c
        .query_row(
            "SELECT session_id FROM session_imports WHERE sha256 = ?1",
            [sha256],
            |row| row.get(0),
        )
        .optional()?;
    id.map(|id| {
        id.parse()
            .map_err(|_| StoreError::Corrupt("invalid imported session ID".into()))
    })
    .transpose()
}

pub(crate) fn is_transferred_session(c: &Connection, id: SessionId) -> Result<bool> {
    if schema::version(c)? < schema::SESSION_TRANSFER_SCHEMA_VERSION {
        return Ok(false);
    }
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM session_imports WHERE session_id = ?1)",
        [id.to_string()],
        |row| row.get(0),
    )?)
}

/// Whether a chat was copied from a Quip export of a read-only external
/// import. Nothing can be added to such a chat before it is
/// exported, so all of the copy is that history and stays read-only.
pub(crate) fn is_read_only_copy(c: &Connection, id: SessionId) -> Result<bool> {
    if schema::version(c)? < schema::SESSION_TRANSFER_SCHEMA_VERSION {
        return Ok(false);
    }
    Ok(c.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM session_imports s, json_each(s.record, '$.foreign_imports') f
            WHERE s.session_id = ?1 AND json_extract(f.value, '$.read_only') = 1)",
        [id.to_string()],
        |row| row.get(0),
    )?)
}

/// The external import records a copied chat carries, so an
/// export of the copy carries them on.
pub(crate) fn copied_foreign_imports(
    c: &Connection,
    id: SessionId,
) -> Result<Vec<ForeignImportMetadata>> {
    if schema::version(c)? < schema::SESSION_TRANSFER_SCHEMA_VERSION {
        return Ok(Vec::new());
    }
    let record: Option<String> = c
        .query_row(
            "SELECT record FROM session_imports WHERE session_id = ?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    let Some(record) = record else {
        return Ok(Vec::new());
    };
    check_record(&record)?;
    let record: ImportRecord = serde_json::from_str(&record)?;
    Ok(record.foreign_imports)
}

/// Marks where an imported file recorded a system prompt.
pub const IMPORTED_SYSTEM_PROMPT: &str = "imported system prompt (not used)";

/// Whoever wrote a file controls its system prompt records, which would
/// otherwise become the system prompt of every later turn and keep this
/// machine's from being applied. They are kept only as inert markers, and a
/// compaction keeps its summary without the system state it recorded, so the
/// first native turn applies the local system prompt and tools. Native and
/// version 3 session file imports both apply this.
pub fn without_system_prompt(payload: NodePayload) -> NodePayload {
    match payload {
        NodePayload::SystemPatch(_)
        | NodePayload::Message(Message {
            role: Role::System, ..
        }) => NodePayload::ImportedMetadata(ImportedMetadata::Custom {
            kind: IMPORTED_SYSTEM_PROMPT.into(),
        }),
        NodePayload::Compaction {
            summary,
            first_kept,
            source_revision,
            controller_notes,
            ..
        } => NodePayload::Compaction {
            summary,
            first_kept,
            source_revision,
            system_checkpoint: SystemPatch::default(),
            // Imported records cannot vouch for the local user's words
            // or establish pending replies in a different chat.
            controller_notes: controller_notes.map(|mut notes| {
                notes.user_turns.clear();
                notes.recent_tools = None;
                notes.pending_replies.clear();
                notes.reply_due = None;
                notes
            }),
        },
        payload => payload,
    }
}

/// A copied chat keeps genuine import boundaries, but no reply obligation
/// from the original chat. Other reserved notices are treated as data.
pub fn with_reserved_kinds(payload: NodePayload) -> NodePayload {
    match payload {
        NodePayload::CustomMessage {
            kind,
            content,
            display,
        } if matches!(
            kind.as_str(),
            IMPORT_BOUNDARY_KIND | EXTERNAL_REPLY_KIND | OBSERVER_KIND | OBSERVER_FINAL_KIND
        ) =>
        {
            let genuine = kind == IMPORT_BOUNDARY_KIND
                && matches!(content.as_slice(),
                    [ContentBlock::Text { text, .. }] if is_import_boundary_notice(text));
            NodePayload::CustomMessage {
                kind: if genuine {
                    kind
                } else {
                    foreign_custom_kind(kind)
                },
                content,
                display,
            }
        }
        payload => payload,
    }
}

/// Content rules that native appends enforce, applied to imported records.
pub(crate) fn validate_payload(payload: &NodePayload) -> Result<()> {
    validate_record_size(payload)?;
    crate::commands::validate_content(payload)?;
    if let NodePayload::InterruptedAssistant {
        failure: Some(failure),
        ..
    } = payload
    {
        crate::model_retry::validate_failure(failure)?;
    }
    if let NodePayload::InterruptedAssistant { content, .. } = payload
        && content.iter().any(|block| {
            !matches!(
                block,
                ContentBlock::Text { .. }
                    | ContentBlock::Thinking { .. }
                    | ContentBlock::TextBlob { .. }
                    | ContentBlock::Resource { .. }
            )
        })
    {
        return Err(invalid(
            "an imported interrupted response must not contain tool calls",
        ));
    }
    Ok(())
}

struct Importer<'a> {
    c: &'a Connection,
    blobs: &'a BlobStore,
    session_id: SessionId,
    key: String,
    salt: [u8; 16],
    request: SessionImportRequest<'a>,
    now: TimestampMs,
    first_event: EventSequence,
    identity: String,
    /// Checks each record against the ones before it, as inspection did.
    graph: Graph,
    branch_revision: Option<(BranchId, Revision)>,
    foreign: Vec<ForeignImportMetadata>,
}

impl Importer<'_> {
    /// Derive a fresh ID from the original. The salt is the new chat's random
    /// ID, so every import of a file gets distinct IDs without a lookup table.
    fn derive(&self, kind: &[u8], id: uuid::Uuid) -> uuid::Uuid {
        let digest = Sha256::new()
            .chain_update(b"quip:session-import:v1\0")
            .chain_update(self.salt)
            .chain_update(kind)
            .chain_update(id.as_bytes())
            .finalize();
        let mut bytes = [0u8; 16];
        bytes.copy_from_slice(&digest[..16]);
        uuid::Builder::from_custom_bytes(bytes).into_uuid()
    }

    fn node_id(&self, id: NodeId) -> NodeId {
        NodeId(self.derive(b"node", id.0))
    }

    fn branch_id(&self, id: BranchId) -> BranchId {
        BranchId(self.derive(b"branch", id.0))
    }

    fn context_revision(&mut self, branch: BranchId) -> Result<Revision> {
        if let Some((cached, revision)) = self.branch_revision
            && cached == branch
        {
            return Ok(revision);
        }
        let revision = self
            .c
            .query_row(
                "SELECT context_revision FROM branches WHERE id = ?1 AND session_id = ?2",
                params![branch.to_string(), self.key],
                |row| read_u64(row, 0),
            )
            .optional()?
            .ok_or_else(|| invalid("an imported node belongs to an undeclared branch"))?;
        self.branch_revision = Some((branch, revision));
        Ok(revision)
    }

    fn finish(self, header: &Header, sha256: &str) -> Result<Session> {
        self.graph.finish()?;
        let c = self.c;
        let chat = session(c, self.session_id)?;
        let last_event = emit(
            c,
            self.session_id,
            Event::SessionImported {
                sha256: sha256.to_owned(),
                format_version: header.format_version,
                branches: header.counts.branches,
                nodes: header.counts.nodes,
            },
            self.now,
        )?;
        let record = ImportRecord {
            original_session_id: header.session.id,
            original_name: header.session.name.clone(),
            original_cwd: header.session.cwd.clone(),
            producer: header.producer.clone(),
            exported_at: header.exported_at,
            imported_at: self.now,
            first_event: self.first_event,
            last_event,
            foreign_imports: self.foreign,
        };
        c.execute(
            "INSERT INTO session_imports(sha256, session_id, format_version, record)
             VALUES (?1, ?2, ?3, ?4)",
            params![sha256, self.key, header.format_version, json(&record)?],
        )?;
        Ok(chat)
    }
}

/// Constraint failures in imported rows describe the file, not the journal.
fn inconsistent(error: rusqlite::Error) -> StoreError {
    match error {
        rusqlite::Error::SqliteFailure(failure, message)
            if failure.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            invalid(format!(
                "the export's history is inconsistent: {}",
                message.unwrap_or_else(|| "constraint failed".into())
            ))
        }
        error => error.into(),
    }
}

impl Visitor for Importer<'_> {
    fn header(&mut self, header: &Header) -> Result<()> {
        self.graph.header(header);
        let source = &header.session;
        let chat = Session {
            id: self.session_id,
            root_id: self.session_id,
            parent_id: None,
            copied_from: None,
            cwd: self.request.cwd.to_owned(),
            name: source.name.trim().to_owned(),
            environment: Some(self.request.environment),
            active_branch: self.branch_id(source.active_branch),
            metadata_revision: 0,
            created_at: source.created_at,
            updated_at: self.now.max(source.created_at),
            archived: false,
            binding: None,
        };
        crate::first_turn::check_destination(self.c, self.session_id)?;
        self.c.execute(
            "INSERT INTO sessions(id, root_id, parent_id, active_branch, metadata_revision, updated_at, archived, record)
             VALUES (?1, ?1, NULL, ?2, 0, ?3, 0, ?4)",
            params![
                self.key,
                chat.active_branch.to_string(),
                sql_integer(chat.updated_at)?,
                json(&chat)?
            ],
        )?;
        self.c.execute(
            "INSERT INTO mailbox_cursors(session_id) VALUES (?1)",
            [&self.key],
        )?;
        emit(
            self.c,
            self.session_id,
            Event::SessionCreated(chat),
            self.now,
        )?;
        Ok(())
    }

    fn branch(&mut self, record: BranchRecord) -> Result<()> {
        self.graph.branch(&record)?;
        let branch = Branch {
            id: self.branch_id(record.id),
            session_id: self.session_id,
            head: record.head.map(|head| self.node_id(head)),
            context_revision: record.context_revision,
        };
        commands::insert_branch(self.c, &branch).map_err(|error| match error {
            StoreError::Database(error) => inconsistent(error),
            error => error,
        })?;
        emit(
            self.c,
            self.session_id,
            Event::BranchCreated(branch),
            self.now,
        )?;
        Ok(())
    }

    fn node(&mut self, record: NodeRecord) -> Result<()> {
        self.graph.node(&record)?;
        let mut payload = with_reserved_kinds(without_system_prompt(record.payload));
        match &mut payload {
            NodePayload::ContextEdit { target, .. }
            | NodePayload::ImportedMetadata(ImportedMetadata::Label { target, .. })
            | NodePayload::Compaction {
                first_kept: Some(target),
                ..
            } => *target = self.node_id(*target),
            // A copied chat can name a summary source in its original chat.
            // That reference stays opaque provenance.
            NodePayload::BranchSummary { from, .. } if self.graph.nodes.contains(&*from) => {
                *from = self.node_id(*from);
            }
            _ => {}
        }
        let branch_id = self.branch_id(record.branch);
        let node = ConversationNode {
            step_ms: None,
            id: self.node_id(record.id),
            session_id: self.session_id,
            branch_id,
            parent: record.parent.map(|parent| self.node_id(parent)),
            payload,
            created_at: record.created_at,
        };
        let context_revision = self.context_revision(branch_id)?;
        self.c
            .execute(
                "INSERT INTO nodes(id, session_id, branch_id, parent_id, record) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    node.id.to_string(),
                    self.key,
                    branch_id.to_string(),
                    node.parent.map(|id| id.to_string()),
                    json(&node)?
                ],
            )
            .map_err(inconsistent)?;
        emit(
            self.c,
            self.session_id,
            Event::NodeAppended {
                node,
                context_revision,
            },
            self.now,
        )?;
        Ok(())
    }

    fn legacy_revision(&mut self, mut revision: LegacyImportRevision) -> Result<()> {
        self.graph.legacy_revision(&revision)?;
        revision.source_identity = self.identity.clone();
        revision.session_id = self.session_id;
        revision.reopened_branch = self.branch_id(revision.reopened_branch);
        revision.reopened_head = revision.reopened_head.map(|head| self.node_id(head));
        revision.first_event = self.first_event;
        revision.last_event = last_sequence(self.c)?;
        let number = sql_integer(revision.revision)?;
        self.c
            .execute(
                &format!("INSERT INTO {SOURCES}(identity, original_session_id, session_id, latest_revision)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(identity) DO UPDATE SET latest_revision = excluded.latest_revision"),
                params![
                    self.identity,
                    revision.original_session_id,
                    self.key,
                    number
                ],
            )
            .map_err(inconsistent)?;
        self.c
            .execute(
                &format!("INSERT INTO {REVISIONS}(identity, revision, source_sha256, format_version, read_only, record)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)"),
                params![
                    self.identity,
                    number,
                    revision.source.sha256,
                    revision.format_version,
                    revision.read_only,
                    json(&revision)?
                ],
            )
            .map_err(inconsistent)?;
        Ok(())
    }

    fn legacy_entry(&mut self, entry: LegacyEntryRecord) -> Result<()> {
        self.graph.legacy_entry(&entry)?;
        let node = self.node_id(entry.node);
        self.c
            .execute(
                &format!("INSERT INTO {ENTRIES}(identity, revision, source_id, source_parent_id, source_line, source_sha256, node_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"),
                params![
                    self.identity,
                    sql_integer(entry.revision)?,
                    entry.source_id,
                    entry.source_parent_id,
                    sql_integer(entry.source_line)?,
                    entry.source_sha256,
                    node.to_string()
                ],
            )
            .map_err(inconsistent)?;
        Ok(())
    }

    fn legacy_branch(&mut self, record: LegacyBranchRecord) -> Result<()> {
        self.graph.legacy_branch(&record)?;
        let branch = self.branch_id(record.branch);
        let head = record.imported_head.map(|head| self.node_id(head));
        self.c
            .execute(
                &format!(
                    "INSERT INTO {BRANCHES}(identity, revision, branch_id, imported_head, position)
                 VALUES (?1, ?2, ?3, ?4, ?5)"
                ),
                params![
                    self.identity,
                    sql_integer(record.revision)?,
                    branch.to_string(),
                    head.map(|head| head.to_string()),
                    sql_integer(record.position)?
                ],
            )
            .map_err(inconsistent)?;
        Ok(())
    }

    fn foreign_import(&mut self, record: ForeignImportMetadata) -> Result<()> {
        if record.format == ExternalAgent::Antigravity && !self.request.export.has_antigravity {
            return Err(invalid("the import source changed after inspection"));
        }
        self.foreign.push(record);
        Ok(())
    }

    fn blob(&mut self, reference: &BlobRef, bytes: &mut dyn Read) -> Result<()> {
        let stored = self
            .blobs
            .put(bytes, &reference.media_type, reference.byte_length)?;
        if stored.sha256 != reference.sha256 || stored.byte_length != reference.byte_length {
            return Err(invalid("an attachment does not match its digest"));
        }
        Ok(())
    }
}
