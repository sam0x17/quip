//! Read-only journal checks. Keep every query on one SQLite snapshot so a
//! concurrent writer cannot create a false mismatch between two checks.

use crate::{Result, Store, StoreError, check_record, schema};
use quip_types::{
    AgentCommandResult, AgentOutcome, CommandOutcome, CommandResult, CompactionStatus,
    ImportedMetadata, MailEvent, NodeId, NodePayload, SessionId, ToolInvocation,
};
use rusqlite::{Connection, params};

/// Counts from a journal that passed the structural checks. A started tool
/// can be legitimate during execution. Immediately after recovery callers
/// should also check that `started_tools` is zero.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsistencyReport {
    pub schema_version: u32,
    pub events: u64,
    /// Number of ordinary command receipts. Other ledgers are validated separately.
    pub receipts: u64,
    pub started_tools: u64,
}

impl Store {
    /// Check an existing journal without opening it for writes or performing
    /// the startup migrations and recovery that could change the evidence.
    pub fn check_journal(path: &std::path::Path) -> Result<ConsistencyReport> {
        // SQLite's NOFOLLOW applies to every path component. Resolve
        // parent aliases such as macOS /var, never the journal itself.
        let name = path
            .file_name()
            .ok_or_else(|| StoreError::Invalid("journal inspection requires a filename".into()))?;
        let parent = path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."))
            .canonicalize()?;
        let connection = Connection::open_with_flags(
            parent.join(name),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
                | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        Self::from_connection(connection, None).check_consistency()
    }

    /// Inspect the current journal without activating any optional schema,
    /// running recovery, or including transcript data in the diagnostic.
    pub fn check_consistency(&self) -> Result<ConsistencyReport> {
        let db = self.connection.unchecked_transaction()?;
        let schema_version = schema::validate(&db, crate::SCHEMA_VERSION)?;
        // Report the same cursor invariant even when SQLite would also
        // diagnose a CHECK constraint violation.
        reject_rows(
            &db,
            "SELECT 1 FROM mailbox_cursors WHERE consumed < 0 OR consumed > delivered OR delivered > accepted",
            "mailbox cursors out of order",
        )?;
        if schema_version >= schema::AGENT_COMMS_SCHEMA_VERSION {
            reject_rows(
                &db,
                "SELECT 1 FROM mailbox_cursors WHERE read < 0 OR read > consumed",
                "mailbox read cursor exceeds consumption",
            )?;
        }
        let mut integrity = db.prepare("PRAGMA integrity_check")?;
        let mut rows = integrity.query([])?;
        if !matches!(rows.next()?, Some(row) if row.get::<_, String>(0)? == "ok")
            || rows.next()?.is_some()
        {
            return Err(StoreError::Corrupt("SQLite integrity check failed".into()));
        }
        reject_rows(&db, "PRAGMA foreign_key_check", "broken foreign key")?;

        let (events, last, allocated): (i64, i64, i64) = db.query_row(
            "SELECT count(*), coalesce(max(sequence), 0),
                    coalesce((SELECT seq FROM sqlite_sequence WHERE name = 'events'), 0)
               FROM events",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        if events != last || allocated != last {
            return Err(StoreError::Corrupt("noncontiguous journal events".into()));
        }
        reject_rows(
            &db,
            "SELECT 1 FROM events WHERE sequence < 1",
            "invalid event sequence",
        )?;
        let events =
            u64::try_from(events).map_err(|_| StoreError::Corrupt("invalid event count".into()))?;
        let receipts = check_receipts(&db, events)?;
        check_other_receipts(&db, schema_version, events)?;

        // A new fork starts at a node written on its source branch. The
        // head belongs to the session, and only later to the fork itself.
        reject_rows(
            &db,
            "SELECT 1 FROM branches b LEFT JOIN nodes n ON n.id = b.head
             WHERE b.head IS NOT json_extract(b.record, '$.head')
                OR b.context_revision IS NOT json_extract(b.record, '$.context_revision')
                OR (b.head IS NOT NULL AND (n.id IS NULL OR n.session_id != b.session_id))",
            "invalid branch head",
        )?;
        reject_rows(
            &db,
            "SELECT 1 FROM tools t LEFT JOIN nodes n
                ON n.id = json_extract(t.record, '$.result_node_id')
             WHERE t.state = 'settled' AND json_extract(t.record, '$.result_node_id') IS NOT NULL
               AND (n.id IS NULL OR n.session_id != t.session_id)",
            "missing tool result node",
        )?;
        reject_rows(
            &db,
            "SELECT 1 FROM nodes n JOIN branches b ON b.id = n.branch_id
              WHERE json_extract(n.record, '$.payload.type') = 'compaction'
                AND json_extract(n.record, '$.payload.data.source_revision') > b.context_revision",
            "compaction checkpoint is ahead of its branch",
        )?;
        if schema_version >= schema::ARCHIVE_SCHEMA_VERSION {
            reject_rows(
                &db,
                "SELECT 1 FROM sessions s JOIN runs r ON r.session_id = s.id
                  WHERE s.archived = 1 AND r.state IN ('running', 'waiting')",
                "archived chat has an executing turn",
            )?;
        }
        if schema_version >= schema::WAKE_TIMER_SCHEMA_VERSION {
            reject_rows(
                &db,
                "SELECT 1 FROM wake_timers w JOIN tools t ON t.id=w.invocation_id
                   JOIN runs r ON r.id=t.run_id JOIN sessions s ON s.id=w.session_id
                   LEFT JOIN wake_timer_receipts receipt ON receipt.invocation_id=w.invocation_id
                 WHERE s.archived=1 OR s.parent_id IS NOT NULL
                    OR r.session_id!=s.id OR r.branch_id!=w.branch_id OR receipt.invocation_id IS NULL
                    OR json_extract(t.record, '$.name') IS NOT 'wake_timer'
                    OR json_extract(t.record, '$.arguments.action') IS NOT 'schedule'
                    OR json_extract(t.record, '$.arguments.name') IS NOT w.name
                    OR json_extract(t.record, '$.arguments.prompt') IS NOT w.prompt
                    OR json_extract(t.record, '$.arguments.after_seconds') IS NOT w.after_seconds
                    OR json_extract(t.record, '$.arguments.every_seconds') IS NOT w.every_seconds",
                "wake timer does not match its scheduling call",
            )?;
        }
        let started_tools: i64 = db.query_row(
            "SELECT count(*) FROM tools WHERE state = 'started'",
            [],
            |row| row.get(0),
        )?;
        Ok(ConsistencyReport {
            schema_version,
            events,
            receipts,
            started_tools: started_tools as u64,
        })
    }
}

fn reject_rows(db: &Connection, sql: &str, detail: &str) -> Result<()> {
    if db.prepare(sql)?.exists([])? {
        return Err(StoreError::Corrupt(detail.into()));
    }
    Ok(())
}

fn has_node(
    nodes: &mut rusqlite::Statement<'_>,
    session: SessionId,
    id: Option<NodeId>,
) -> Result<bool> {
    match id {
        None => Ok(true),
        Some(id) => Ok(nodes.exists(params![id.to_string(), session.to_string()])?),
    }
}

fn has_copy_source(
    sessions: &mut rusqlite::Statement<'_>,
    nodes: &mut rusqlite::Statement<'_>,
    session: &quip_types::Session,
) -> Result<bool> {
    // A copy retains provenance in the original chat. Its own
    // nodes have new IDs, even when their content is identical.
    match &session.copied_from {
        // Empty forks have no head to establish the original chat's identity.
        Some(source) if source.head.is_none() => {
            Ok(sessions.exists([source.session_id.to_string()])?)
        }
        Some(source) => has_node(nodes, source.session_id, source.head),
        None => Ok(true),
    }
}

fn has_mail_references(
    db: &Connection,
    sender: SessionId,
    context: &quip_types::AgentMailContext,
) -> Result<bool> {
    if let Some(sent) = &context.sent_from
        && !db
            .prepare("SELECT 1 FROM runs WHERE id=?1 AND session_id=?2")?
            .exists(params![sent.answer_run.to_string(), sender.to_string()])?
    {
        return Ok(false);
    }
    if let Some(MailEvent::Reconciled { tool, .. }) = &context.event {
        return Ok(db
            .prepare("SELECT 1 FROM tools WHERE id=?1 AND session_id=?2")?
            .exists(params![tool.to_string(), sender.to_string()])?);
    }
    Ok(true)
}

fn has_payload_references(
    db: &Connection,
    nodes: &mut rusqlite::Statement<'_>,
    node: &quip_types::ConversationNode,
) -> Result<bool> {
    let session = node.session_id;
    match &node.payload {
        NodePayload::InterruptedAssistant { run_id, .. } => Ok(db
            .prepare("SELECT 1 FROM runs WHERE id=?1 AND session_id=?2 AND branch_id=?3")?
            .exists(params![
                run_id.to_string(),
                session.to_string(),
                node.branch_id.to_string()
            ])?),
        NodePayload::ContextEdit { target, .. }
        | NodePayload::BranchSummary { from: target, .. }
        | NodePayload::ImportedMetadata(ImportedMetadata::Label { target, .. }) => {
            has_node(nodes, session, Some(*target))
        }
        NodePayload::Compaction {
            first_kept,
            controller_notes,
            ..
        } => Ok(has_node(nodes, session, *first_kept)?
            && has_node(
                nodes,
                session,
                controller_notes
                    .as_ref()
                    .and_then(|notes| notes.excerpted_mail),
            )?),
        NodePayload::AgentMail { items, .. } => {
            for item in items {
                if let Some(context) = &item.context
                    && !has_mail_references(db, item.item.mail.from, context)?
                {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        _ => Ok(true),
    }
}

/// Receipts contain historical snapshots. Check identity and ownership,
/// since run and tool states legitimately change after a command commits.
fn check_receipts(db: &Connection, last: u64) -> Result<u64> {
    let mut statement = db.prepare("SELECT id, outcome FROM commands")?;
    let mut sessions = db.prepare("SELECT 1 FROM sessions WHERE id=?1")?;
    let mut run = db.prepare("SELECT 1 FROM runs WHERE id=?1 AND session_id=?2")?;
    let mut node = db.prepare("SELECT 1 FROM nodes WHERE id=?1 AND session_id=?2")?;
    let mut tool = db.prepare("SELECT 1 FROM tools WHERE id=?1 AND run_id=?2 AND session_id=?3")?;
    let mut rows = statement.query([])?;
    let mut receipts = 0;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let encoded: String = row.get(1)?;
        check_record(&encoded)?;
        let receipt: CommandOutcome = serde_json::from_str(&encoded)
            .map_err(|_| StoreError::Corrupt("invalid command receipt".into()))?;
        // Empty ranges start immediately after their end. Contiguity was
        // checked once above, so both bounds suffice for nonempty ranges.
        if receipt.command_id.to_string() != id
            || !valid_command_range(receipt.first_event, receipt.last_event, last)
        {
            return Err(StoreError::Corrupt(
                "invalid receipt identity or event range".into(),
            ));
        }
        let present = match receipt.result {
            CommandResult::Session(session) | CommandResult::EnvironmentBound { session, .. } => {
                has_copy_source(&mut sessions, &mut node, &session)?
            }
            CommandResult::Compaction(CompactionStatus::Completed(session)) => {
                has_copy_source(&mut sessions, &mut node, &session)?
            }
            CommandResult::Run(value) => {
                run.exists(params![value.id.to_string(), value.session_id.to_string()])?
                    && has_node(&mut node, value.session_id, value.final_response)?
            }
            CommandResult::Node {
                node: value,
                branch,
            } => {
                value.session_id == branch.session_id
                    && value.branch_id == branch.id
                    && has_node(&mut node, value.session_id, Some(value.id))?
                    && has_node(&mut node, value.session_id, value.parent)?
                    && has_node(&mut node, branch.session_id, branch.head)?
                    && has_payload_references(db, &mut node, &value)?
            }
            CommandResult::Branch(value) => has_node(&mut node, value.session_id, value.head)?,
            CommandResult::Tool(ToolInvocation {
                id,
                run_id,
                session_id,
                result_node_id,
                ..
            }) => {
                tool.exists(params![
                    id.to_string(),
                    run_id.to_string(),
                    session_id.to_string()
                ])? && has_node(&mut node, session_id, result_node_id)?
            }
            // Queued input IDs may have been cleared before they became nodes.
            _ => true,
        };
        if !present {
            return Err(StoreError::Corrupt(
                "receipt references a missing record".into(),
            ));
        }
        receipts += 1;
    }
    Ok(receipts)
}

fn valid_command_range(first: u64, last: u64, end: u64) -> bool {
    // A command may leave the journal unchanged. In that case the next
    // available sequence is exactly one greater than its last event.
    first > 0 && last <= end && first <= last.saturating_add(1)
}

fn check_other_receipts(db: &Connection, version: u32, end: u64) -> Result<()> {
    if version >= schema::AGENT_SCHEMA_VERSION {
        // Use the same receipt type as replay. Check durable references,
        // never the current state of a child that could have changed.
        let mut agent =
            db.prepare("SELECT 1 FROM agents WHERE id=?1 AND parent_id=?2 AND root_id=?3")?;
        let mut mail = db.prepare("SELECT 1 FROM agent_mail WHERE id=?1 AND correlation_id=?2")?;
        let mut statement = db.prepare("SELECT id, outcome FROM agent_commands")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let encoded: String = row.get(1)?;
            check_record(&encoded)?;
            let receipt: AgentOutcome = serde_json::from_str(&encoded)
                .map_err(|_| StoreError::Corrupt("invalid agent command receipt".into()))?;
            if receipt.command_id.to_string() != id
                || !valid_command_range(receipt.first_event, receipt.last_event, end)
            {
                return Err(StoreError::Corrupt(
                    "invalid agent receipt identity or event range".into(),
                ));
            }
            let present = match receipt.result {
                AgentCommandResult::Agent(child) => agent.exists(params![
                    child.id.to_string(),
                    child.parent_id.to_string(),
                    child.root_id.to_string()
                ])?,
                AgentCommandResult::Mail(envelope) => {
                    let context = envelope.context;
                    context.id == envelope.item.mail.id
                        && mail.exists(params![
                            context.id.to_string(),
                            context.correlation_id.to_string()
                        ])?
                        && has_mail_references(db, envelope.item.mail.from, &context)?
                }
            };
            if !present {
                return Err(StoreError::Corrupt(
                    "agent receipt references a missing record".into(),
                ));
            }
        }
    }
    if version >= schema::LEGACY_IMPORT_SCHEMA_VERSION {
        use crate::legacy_import::{RECEIPTS, REVISIONS, SOURCES};
        // Imported provenance can include revisions without local commands.
        // Only check the revisions to which local receipts refer.
        check_import_ranges(
            db,
            &format!(
                "SELECT v.record, s.session_id, r.identity, r.revision
                   FROM (SELECT DISTINCT identity, revision FROM {RECEIPTS}) r
                   JOIN {REVISIONS} v ON v.identity = r.identity AND v.revision = r.revision
                   JOIN {SOURCES} s ON s.identity = r.identity"
            ),
            end,
            ImportKind::Legacy,
        )?;
    }
    if version >= schema::SESSION_TRANSFER_SCHEMA_VERSION {
        check_import_ranges(
            db,
            "SELECT record FROM session_imports",
            end,
            ImportKind::Session,
        )?;
    }
    if version >= schema::INTERCHANGE_SCHEMA_VERSION {
        check_import_ranges(
            db,
            "SELECT v.record, s.session_id, v.source_id, v.revision
                FROM foreign_import_revisions v JOIN foreign_import_sources s ON s.id=v.source_id",
            end,
            ImportKind::Foreign,
        )?;
        crate::foreign_import::check_receipts(db)?;
    }
    Ok(())
}

enum ImportKind {
    Legacy,
    Session,
    Foreign,
}

fn check_import_ranges(db: &Connection, sql: &str, end: u64, kind: ImportKind) -> Result<()> {
    #[derive(serde::Deserialize)]
    struct Range {
        first_event: u64,
        last_event: u64,
    }
    let mut nodes = db.prepare("SELECT 1 FROM nodes WHERE id=?1 AND session_id=?2")?;
    let mut statement = db.prepare(sql)?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let encoded: String = row.get(0)?;
        check_record(&encoded)?;
        let invalid = || StoreError::Corrupt("invalid import revision".into());
        let range = match kind {
            // A transferred session stores only provenance about its source.
            // None of those source IDs are references in the new journal.
            ImportKind::Session => serde_json::from_str::<Range>(&encoded)
                .map_err(|_| StoreError::Corrupt("invalid import event range".into()))?,
            ImportKind::Legacy => {
                let value: crate::LegacyImportRevision =
                    serde_json::from_str(&encoded).map_err(|_| invalid())?;
                if value.session_id.to_string() != row.get::<_, String>(1)?
                    || value.source_identity != row.get::<_, String>(2)?
                    || Some(value.revision) != u64::try_from(row.get::<_, i64>(3)?).ok()
                    || !has_node(&mut nodes, value.session_id, value.reopened_head)?
                {
                    return Err(invalid());
                }
                Range {
                    first_event: value.first_event,
                    last_event: value.last_event,
                }
            }
            ImportKind::Foreign => {
                let value: crate::ForeignImportRevision =
                    serde_json::from_str(&encoded).map_err(|_| invalid())?;
                if value.session_id.to_string() != row.get::<_, String>(1)?
                    || value.source_id != row.get::<_, String>(2)?
                    || Some(value.revision) != u64::try_from(row.get::<_, i64>(3)?).ok()
                    || !has_node(&mut nodes, value.session_id, Some(value.imported_head))?
                    || !has_node(&mut nodes, value.session_id, value.checkpoint)?
                {
                    return Err(invalid());
                }
                Range {
                    first_event: value.first_event,
                    last_event: value.last_event,
                }
            }
        };
        // Every import emits at least its final import event.
        if range.first_event == 0 || range.first_event > range.last_event || range.last_event > end
        {
            return Err(StoreError::Corrupt("invalid import event range".into()));
        }
    }
    Ok(())
}
