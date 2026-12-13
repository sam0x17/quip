//! Read-only journal checks. Keep every query on one SQLite snapshot so a
//! concurrent writer cannot create a false mismatch between two checks.

use crate::{Result, Store, StoreError, check_record, schema};
use quip_types::{CommandOutcome, CommandResult, ToolInvocation};
use rusqlite::{Connection, params};

/// Counts from a journal that passed the structural checks. A started tool
/// can be legitimate during execution. Immediately after recovery callers
/// should also check that `started_tools` is zero.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsistencyReport {
    pub schema_version: u32,
    pub events: u64,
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
        Self {
            connection,
            path: None,
            limits: crate::MailLimits::default(),
        }
        .check_consistency()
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

/// Receipts contain historical snapshots. Check identity and ownership,
/// since run and tool states legitimately change after a command commits.
fn check_receipts(db: &Connection, last: u64) -> Result<u64> {
    let mut statement = db.prepare("SELECT id, outcome FROM commands")?;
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
            || receipt.first_event == 0
            || receipt.last_event > last
            || receipt.first_event > receipt.last_event + 1
        {
            return Err(StoreError::Corrupt(
                "invalid receipt identity or event range".into(),
            ));
        }
        let present = match receipt.result {
            CommandResult::Run(value) => {
                run.exists(params![value.id.to_string(), value.session_id.to_string()])?
            }
            CommandResult::Node { node: value, .. } => {
                node.exists(params![value.id.to_string(), value.session_id.to_string()])?
            }
            CommandResult::Branch(value) => match value.head {
                Some(head) => {
                    node.exists(params![head.to_string(), value.session_id.to_string()])?
                }
                None => true,
            },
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
                ])? && match result_node_id {
                    Some(result) => {
                        node.exists(params![result.to_string(), session_id.to_string()])?
                    }
                    None => true,
                }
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
