use super::*;
use crate::legacy_import::{BRANCHES, ENTRIES, REVISIONS, SOURCES};
use std::collections::BTreeMap;

impl Store {
    /// Open an existing journal read-only. Each export reads one consistent
    /// snapshot while the daemon's connection keeps committing.
    pub fn open_snapshot(path: impl AsRef<Path>) -> Result<Self> {
        let connection = schema::read_only(path.as_ref())?;
        schema::validate(&connection, SCHEMA_VERSION)?;
        connection.set_limit(
            rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH,
            (MAX_RECORD_BYTES * 2) as i32,
        )?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        Ok(Self {
            connection,
            path: None,
            queue_blobs: None,
            process_exited: None,
            limits: Default::default(),
        })
    }

    /// Write every branch of a chat as a native JSONL envelope. Attachments and
    /// original session sources are embedded; environment snapshots are not.
    pub fn export_session_jsonl(
        &self,
        id: SessionId,
        blobs: &BlobStore,
        writer: impl Write,
        now: TimestampMs,
    ) -> Result<SessionExportSummary> {
        let snapshot = self.connection.unchecked_transaction()?;
        let result = write_jsonl(&snapshot, id, blobs, writer, now);
        snapshot.commit()?;
        result
    }
}

struct LegacyLedger {
    identity: String,
    revisions: u64,
    entries: u64,
    branches: u64,
}

fn count(c: &Connection, sql: &str, key: &str) -> Result<u64> {
    Ok(c.query_row(sql, [key], |row| read_u64(row, 0))?)
}

fn legacy_ledger(c: &Connection, id: SessionId) -> Result<Option<LegacyLedger>> {
    if !legacy_import::schema_available(c)? {
        return Ok(None);
    }
    let identity: Option<String> = c
        .query_row(
            &format!("SELECT identity FROM {SOURCES} WHERE session_id = ?1"),
            [id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    let Some(identity) = identity else {
        return Ok(None);
    };
    Ok(Some(LegacyLedger {
        revisions: count(
            c,
            &format!("SELECT count(*) FROM {REVISIONS} WHERE identity = ?1"),
            &identity,
        )?,
        entries: count(
            c,
            &format!("SELECT count(*) FROM {ENTRIES} WHERE identity = ?1"),
            &identity,
        )?,
        branches: count(
            c,
            &format!("SELECT count(*) FROM {BRANCHES} WHERE identity = ?1"),
            &identity,
        )?,
        identity,
    }))
}

/// Visit every stored node of a chat in its original order, one at a time.
fn each_node(
    c: &Connection,
    id: SessionId,
    mut visit: impl FnMut(ConversationNode) -> Result<()>,
) -> Result<()> {
    let mut statement =
        c.prepare("SELECT record FROM nodes WHERE session_id = ?1 ORDER BY ordinal")?;
    let mut rows = statement.query([id.to_string()])?;
    while let Some(row) = rows.next()? {
        let record: String = row.get(0)?;
        check_record(&record)?;
        visit(serde_json::from_str(&record)?)?;
    }
    Ok(())
}

fn each_revision(
    c: &Connection,
    ledger: &LegacyLedger,
    mut visit: impl FnMut(LegacyImportRevision) -> Result<()>,
) -> Result<()> {
    let mut statement = c.prepare(&format!(
        "SELECT record FROM {REVISIONS} WHERE identity = ?1 ORDER BY revision"
    ))?;
    let mut rows = statement.query([&ledger.identity])?;
    while let Some(row) = rows.next()? {
        let record: String = row.get(0)?;
        check_record(&record)?;
        visit(serde_json::from_str(&record)?)?;
    }
    Ok(())
}

fn add_blob(blobs: &mut BTreeMap<String, BlobRef>, source: &BlobRef) -> Result<()> {
    match blobs.get(&source.sha256) {
        Some(existing) if existing.byte_length != source.byte_length => Err(StoreError::Corrupt(
            "one attachment digest is stored with two lengths".into(),
        )),
        Some(_) => Ok(()),
        None if blobs.len() as u64 >= MAX_EXPORT_BLOBS => Err(invalid(format!(
            "the chat references more than {MAX_EXPORT_BLOBS} attachments"
        ))),
        None => {
            blobs.insert(source.sha256.clone(), source.clone());
            Ok(())
        }
    }
}

fn write_jsonl(
    c: &Connection,
    id: SessionId,
    blobs: &BlobStore,
    writer: impl Write,
    now: TimestampMs,
) -> Result<SessionExportSummary> {
    let chat = session(c, id)?;
    let key = id.to_string();
    let branches = count(
        c,
        "SELECT count(*) FROM branches WHERE session_id = ?1",
        &key,
    )?;
    let nodes = count(c, "SELECT count(*) FROM nodes WHERE session_id = ?1", &key)?;
    if nodes > MAX_EXPORT_NODES {
        return Err(invalid(format!(
            "the chat has more than {MAX_EXPORT_NODES} entries to export"
        )));
    }
    if branches > MAX_EXPORT_BRANCHES {
        return Err(invalid(format!(
            "the chat has more than {MAX_EXPORT_BRANCHES} branches to export"
        )));
    }
    let ledger = legacy_ledger(c, id)?;
    let mut foreign = foreign_import::export_metadata(c, id)?;
    foreign.extend(import::copied_foreign_imports(c, id)?);
    // The first pass collects attachment references so the header can state
    // exact counts. Only digests are retained, never node contents.
    let mut references = BTreeMap::new();
    each_node(c, id, |node| {
        payload_blobs(&node.payload, |source| add_blob(&mut references, source))
    })?;
    if let Some(ledger) = &ledger {
        each_revision(c, ledger, |revision| {
            add_blob(&mut references, &revision.source)
        })?;
    }
    let blob_bytes = references
        .values()
        .try_fold(0u64, |total, source| total.checked_add(source.byte_length))
        .filter(|total| *total <= MAX_SESSION_EXPORT_BYTES)
        .ok_or_else(exceeds_limit)?;
    let counts = Counts {
        branches,
        nodes,
        legacy_revisions: ledger.as_ref().map_or(0, |ledger| ledger.revisions),
        legacy_entries: ledger.as_ref().map_or(0, |ledger| ledger.entries),
        legacy_branches: ledger.as_ref().map_or(0, |ledger| ledger.branches),
        foreign_imports: foreign.len() as u64,
        blobs: references.len() as u64,
        blob_bytes,
    };
    let mut out = Encoder::new(writer);
    out.record(&Record::QuipSession(Header {
        format_version: SESSION_EXPORT_VERSION,
        producer: concat!("quip ", env!("CARGO_PKG_VERSION")).into(),
        exported_at: now,
        session: HeaderSession {
            id,
            name: chat.name,
            cwd: chat.cwd,
            created_at: chat.created_at,
            updated_at: chat.updated_at,
            active_branch: chat.active_branch,
        },
        counts,
    }))?;
    {
        let mut statement =
            c.prepare("SELECT record FROM branches WHERE session_id = ?1 ORDER BY rowid")?;
        let mut rows = statement.query([&key])?;
        while let Some(row) = rows.next()? {
            let record: String = row.get(0)?;
            check_record(&record)?;
            let branch: Branch = serde_json::from_str(&record)?;
            out.record(&Record::Branch(BranchRecord {
                id: branch.id,
                head: branch.head,
                context_revision: branch.context_revision,
            }))?;
        }
    }
    each_node(c, id, |node| {
        out.record(&Record::Node(Box::new(NodeRecord {
            id: node.id,
            branch: node.branch_id,
            parent: node.parent,
            created_at: node.created_at,
            payload: node.payload,
        })))
    })?;
    if let Some(ledger) = &ledger {
        each_revision(c, ledger, |revision| {
            out.record(&Record::LegacyRevision(Box::new(revision)))
        })?;
        let mut statement = c.prepare(&format!(
            "SELECT revision, source_id, source_parent_id, source_line, source_sha256, node_id
             FROM {ENTRIES} WHERE identity = ?1 ORDER BY revision, rowid"
        ))?;
        let mut rows = statement.query([&ledger.identity])?;
        while let Some(row) = rows.next()? {
            out.record(&Record::LegacyEntry(LegacyEntryRecord {
                revision: read_u64(row, 0)?,
                source_id: row.get(1)?,
                source_parent_id: row.get(2)?,
                source_line: read_u64(row, 3)?,
                source_sha256: row.get(4)?,
                node: parse_id(&row.get::<_, String>(5)?)?,
            }))?;
        }
        let mut statement = c.prepare(&format!(
            "SELECT revision, position, branch_id, imported_head FROM {BRANCHES}
             WHERE identity = ?1 ORDER BY revision, position"
        ))?;
        let mut rows = statement.query([&ledger.identity])?;
        while let Some(row) = rows.next()? {
            out.record(&Record::LegacyBranch(LegacyBranchRecord {
                revision: read_u64(row, 0)?,
                position: read_u64(row, 1)?,
                branch: parse_id(&row.get::<_, String>(2)?)?,
                imported_head: row
                    .get::<_, Option<String>>(3)?
                    .as_deref()
                    .map(parse_id)
                    .transpose()?,
            }))?;
        }
    }
    for record in foreign {
        out.record(&Record::ForeignImport(Box::new(record)))?;
    }
    let mut buffer = vec![0u8; CHUNK_BYTES];
    for source in references.values() {
        out.record(&Record::Blob(source.clone()))?;
        let mut reader = match blobs.open_reader(source) {
            Err(StoreError::NotFound { .. }) => {
                return Err(StoreError::Corrupt(format!(
                    "attachment {} is missing from the blob store",
                    source.sha256
                )));
            }
            result => result?,
        };
        let mut hash = Sha256::new();
        let mut offset = 0u64;
        while offset < source.byte_length {
            let size = (source.byte_length - offset).min(CHUNK_BYTES as u64) as usize;
            reader.read_exact(&mut buffer[..size])?;
            hash.update(&buffer[..size]);
            out.record(&Record::BlobChunk(ChunkRecord {
                offset,
                base64: STANDARD.encode(&buffer[..size]),
            }))?;
            offset += size as u64;
        }
        // A verified inode can still change before it is read again.
        if reader.read(&mut buffer[..1])? != 0 || hex(&hash.finalize()) != source.sha256 {
            return Err(StoreError::Corrupt(
                "an attachment changed while it was exported".into(),
            ));
        }
    }
    let (bytes, sha256) = out.finish()?;
    Ok(SessionExportSummary {
        bytes,
        sha256,
        branches,
        nodes,
        blobs: references.len() as u64,
    })
}

fn parse_id<T: std::str::FromStr>(value: &str) -> Result<T> {
    value
        .parse()
        .map_err(|_| StoreError::Corrupt("invalid stored ID".into()))
}
