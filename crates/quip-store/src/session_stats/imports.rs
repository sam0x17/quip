//! Reconstruct original source lines without sorting an entire import or
//! materializing a recursive ancestry query on the journal worker.

use crate::{
    legacy_import::{ENTRIES, REVISIONS, SOURCES},
    *,
};
use rusqlite::types::ValueRef;
use std::collections::{BTreeMap, HashSet, btree_map::Entry};

const PAGE: usize = 128;

enum Phase {
    Parent(SessionId),
    Originals(SessionId),
    ReleaseOriginals,
    Spine(Option<String>),
    Destinations,
    Sources(usize),
    Done,
}

struct CopyPath {
    target: SessionId,
    head: NodeId,
}

pub(super) struct Imports {
    node_limit: i64,
    entry_limit: i64,
    phase: Phase,
    after: i64,
    copies: Vec<CopyPath>,
    identity: String,
    // Reconverted nodes can have different native IDs for the same source
    // entry. Point all of them to a shared slot holding its newest line.
    originals: BTreeMap<Box<[u8]>, usize>,
    lines: Vec<(Revision, u64)>,
    // Sorted by increasing node ordinal. A copied path is visited backwards,
    // then assigned to the first non-label destinations in forward order.
    mapped: Vec<(i64, usize)>,
    path: Vec<Option<usize>>,
    sources: BTreeMap<Revision, (BlobRef, HashSet<u64>)>,
}

impl Imports {
    pub(super) fn begin(c: &Connection, session: Session) -> Result<Option<Box<Self>>> {
        if !legacy_import::schema_available(c)? {
            return Ok(None);
        }
        // Imports only append entries, including when revision N+1 reuses
        // every native node. The node ordinal alone cannot fence that case.
        let entry_limit = c.query_row(
            &format!("SELECT COALESCE(MAX(rowid), 0) FROM {ENTRIES}"),
            [],
            |row| row.get(0),
        )?;
        if entry_limit == 0 {
            return Ok(None);
        }
        let mut scan = Self {
            node_limit: c.query_row("SELECT COALESCE(MAX(ordinal), 0) FROM nodes", [], |r| {
                r.get(0)
            })?,
            entry_limit,
            phase: Phase::Done,
            after: 0,
            copies: Vec::new(),
            identity: String::new(),
            originals: BTreeMap::new(),
            lines: Vec::new(),
            mapped: Vec::new(),
            path: Vec::new(),
            sources: BTreeMap::new(),
        };
        scan.find_source(c, session)?;
        Ok(scan.pending().then(|| Box::new(scan)))
    }

    // Follow one immutable fork link per job, even for deeply nested copies.
    fn find_source(&mut self, c: &Connection, session: Session) -> Result<()> {
        if let Some(from) = session.copied_from {
            // A fork before the first user message inherited no nodes.
            // Later native messages in it or its copies still count.
            let Some(head) = from.head else {
                self.copies = Vec::new();
                self.phase = Phase::Done;
                return Ok(());
            };
            self.copies.push(CopyPath {
                target: session.id,
                head,
            });
            self.phase = Phase::Parent(from.session_id);
        } else {
            let identity: Option<String> = c
                .query_row(
                    &format!("SELECT identity FROM {SOURCES} WHERE session_id = ?1"),
                    [session.id.to_string()],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(identity) = identity {
                self.identity = identity;
                self.phase = Phase::Originals(session.id);
            } else {
                self.copies = Vec::new();
                self.phase = Phase::Done;
            }
        }
        Ok(())
    }

    pub(super) fn pending(&self) -> bool {
        !matches!(self.phase, Phase::Done)
    }

    pub(super) fn has_sources(&self) -> bool {
        self.pending() || !self.sources.is_empty()
    }

    pub(super) fn contains(&self, ordinal: i64) -> bool {
        self.slot(ordinal).is_some()
    }

    fn slot(&self, ordinal: i64) -> Option<usize> {
        let i = self
            .mapped
            .binary_search_by_key(&ordinal, |&(n, _)| n)
            .ok()?;
        Some(self.mapped[i].1)
    }

    pub(super) fn advance(&mut self, store: &Store) -> Result<()> {
        let c = &store.connection;
        match self.phase {
            Phase::Parent(parent) => self.find_source(c, store.get_session(parent)?),
            Phase::Originals(root) => self.originals(c, root),
            Phase::ReleaseOriginals => {
                // Free the per-entry allocations in pages too. Later phases
                // only need slot numbers, even for a chain of copies.
                for _ in 0..PAGE.min(self.originals.len()) {
                    let _ = self.originals.pop_first();
                }
                if self.originals.is_empty() {
                    self.next_copy();
                }
                Ok(())
            }
            Phase::Spine(_) => self.spine(c),
            Phase::Destinations => self.destinations(c),
            Phase::Sources(start) => self.sources(store, start),
            Phase::Done => Ok(()),
        }
    }

    fn originals(&mut self, c: &Connection, root: SessionId) -> Result<()> {
        // Keep native nodes in the page budget. The node_id index is ordered
        // by rowid within each ID, so seeking backwards skips later imports.
        let mut stmt = c.prepare_cached(&format!(
            "SELECT n.ordinal, e.source_id, unhex(e.source_sha256), e.revision, e.source_line
             FROM nodes n LEFT JOIN {ENTRIES} e ON e.rowid = (
                 SELECT rowid FROM {ENTRIES} WHERE node_id = n.id AND rowid <= ?4
                 ORDER BY rowid DESC LIMIT 1
             ) WHERE n.session_id = ?1 AND n.ordinal > ?2 AND n.ordinal <= ?3
             ORDER BY n.ordinal LIMIT ?5"
        ))?;
        let mut rows = stmt.query(params![
            root.to_string(),
            self.after,
            self.node_limit,
            self.entry_limit,
            PAGE as i64
        ])?;
        for _ in 0..PAGE {
            let Some(row) = rows.next()? else {
                self.phase = Phase::ReleaseOriginals;
                break;
            };
            self.after = row.get(0)?;
            // Both import paths require 64 lowercase hex digits. A fixed
            // 32-byte prefix plus the full ID preserves exact equality in
            // one allocation, including IDs up to 1024 UTF-8 bytes.
            let key = match (row.get_ref(1)?, row.get_ref(2)?) {
                (ValueRef::Null, ValueRef::Null) => continue,
                (ValueRef::Text(id), ValueRef::Blob(digest)) if digest.len() == 32 => {
                    [digest, id].concat().into_boxed_slice()
                }
                _ => return Err(StoreError::Corrupt("invalid import entry key".into())),
            };
            let line = (read_u64(row, 3)?, read_u64(row, 4)?);
            let slot = *self.originals.entry(key).or_insert_with(|| {
                self.lines.push(line);
                self.lines.len() - 1
            });
            if self.lines[slot].0 < line.0 {
                self.lines[slot] = line;
            }
            self.mapped.push((self.after, slot));
        }
        Ok(())
    }

    fn next_copy(&mut self) {
        self.after = 0;
        if !self.mapped.is_empty()
            && let Some(copy) = self.copies.last()
        {
            self.phase = Phase::Spine(Some(copy.head.to_string()));
            return;
        }
        self.path = Vec::new();
        self.copies = Vec::new();
        if self.mapped.is_empty() {
            self.lines = Vec::new();
            self.mapped = Vec::new();
            self.phase = Phase::Done;
        } else {
            self.phase = Phase::Sources(0);
        }
    }

    fn spine(&mut self, c: &Connection) -> Result<()> {
        // Match copy_path. A native ancestor consumes a destination too,
        // whereas a label is regenerated only after the ancestry is copied.
        let mut stmt = c.prepare_cached(
            "SELECT ordinal, parent_id, octet_length(record),
                    CASE WHEN octet_length(record) <= ?2 THEN
                        COALESCE(record ->> '$.payload.type' = 'imported_metadata'
                         AND record ->> '$.payload.data.type' = 'label', false) END
             FROM nodes WHERE id = ?1 AND ordinal <= ?3",
        )?;
        let mut remaining = MAX_RECORD_BYTES as i64;
        for _ in 0..PAGE {
            let Phase::Spine(Some(head)) = &self.phase else {
                // Reuse the ordinal buffer for a clone, but don't carry
                // an entire import's allocation into a small fork.
                if self.path.len() < self.mapped.capacity() / 2 {
                    self.mapped = Vec::new();
                } else {
                    self.mapped.clear();
                }
                self.phase = Phase::Destinations;
                break;
            };
            let (ordinal, parent, size, label): (i64, Option<String>, i64, Option<bool>) = stmt
                .query_row(params![head, remaining, self.node_limit], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?;
            let Some(label) = label else {
                if remaining == MAX_RECORD_BYTES as i64 {
                    return Err(StoreError::Corrupt("oversized copied node".into()));
                }
                break;
            };
            remaining -= size;
            if !label {
                let slot = self.slot(ordinal);
                self.path.push(slot);
            }
            self.phase = Phase::Spine(parent);
        }
        Ok(())
    }

    fn destinations(&mut self, c: &Connection) -> Result<()> {
        let target = self.copies.last().unwrap().target;
        let mut stmt = c.prepare_cached(
            "SELECT ordinal FROM nodes WHERE session_id = ?1 AND ordinal > ?2
                AND ordinal <= ?3 ORDER BY ordinal LIMIT ?4",
        )?;
        let mut rows = stmt.query(params![
            target.to_string(),
            self.after,
            self.node_limit,
            PAGE as i64
        ])?;
        for _ in 0..PAGE {
            let Some(slot) = self.path.pop() else {
                let _ = self.copies.pop();
                self.next_copy();
                break;
            };
            self.after = rows
                .next()?
                .ok_or_else(|| StoreError::Corrupt("missing copied node".into()))?
                .get(0)?;
            if let Some(slot) = slot {
                self.mapped.push((self.after, slot));
            }
        }
        Ok(())
    }

    fn sources(&mut self, store: &Store, start: usize) -> Result<()> {
        // Transferred revision metadata can fill an entire record. Leave
        // the first record that does not fit for the next journal job.
        let mut stmt = store.connection.prepare_cached(&format!(
            "SELECT CASE WHEN octet_length(record) <= ?3 THEN record END
             FROM {REVISIONS} WHERE identity = ?1 AND revision = ?2"
        ))?;
        let mut remaining = MAX_RECORD_BYTES;
        let mut end = start;
        for &(_, slot) in self.mapped[start..].iter().take(PAGE) {
            let (revision, line) = self.lines[slot];
            let lines = match self.sources.entry(revision) {
                Entry::Occupied(entry) => &mut entry.into_mut().1,
                Entry::Vacant(entry) => {
                    let record: Option<String> = stmt.query_row(
                        params![self.identity, sql_integer(revision)?, remaining as i64],
                        |r| r.get(0),
                    )?;
                    let Some(record) = record else {
                        if remaining == MAX_RECORD_BYTES {
                            return Err(StoreError::Corrupt("oversized import revision".into()));
                        }
                        break;
                    };
                    check_record(&record)?;
                    remaining -= record.len();
                    let source = serde_json::from_str::<LegacyImportRevision>(&record)?.source;
                    &mut entry.insert((source, HashSet::new())).1
                }
            };
            lines.insert(line);
            end += 1;
        }
        self.phase = if end == self.mapped.len() {
            self.lines = Vec::new();
            Phase::Done
        } else {
            Phase::Sources(end)
        };
        Ok(())
    }

    pub(super) fn finish(
        self,
        blobs: &BlobStore,
        stats: &mut SessionStats,
        cancelled: &mut impl FnMut() -> bool,
    ) -> Result<()> {
        drop(self.mapped);
        for (source, lines) in self.sources.into_values() {
            super::read_legacy_stats(blobs, &source, lines, stats, cancelled)?;
        }
        Ok(())
    }
}
