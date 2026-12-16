//! Session statistics use the immutable tree, including abandoned branches and
//! pre-compaction messages. No message text or tool arguments leave the store.

use crate::{
    legacy_import::{ENTRIES, SOURCES},
    *,
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::{BufRead, BufReader, Read},
};

/// A snapshot of a chat's statistics, read over several journal jobs. Nodes
/// never change or disappear. Freeze the last ordinal and the mapping to
/// imported sources in one transaction, then release the journal between pages.
pub struct SessionStatsScan {
    session: SessionId,
    after: i64,
    through: i64,
    imported: HashSet<String>,
    sources: Vec<(BlobRef, HashSet<u64>)>,
    stats: SessionStats,
}

impl SessionStatsScan {
    /// Whether another page of nodes remains to be counted.
    pub fn has_more(&self) -> bool {
        self.after < self.through
    }

    /// Whether finishing the count needs blocking reads of the original files.
    pub fn has_sources(&self) -> bool {
        !self.sources.is_empty()
    }

    /// Read up to 128 nodes from the same journal, including any nodes
    /// that contribute nothing. Limit before filtering by JSON fields so
    /// long stretches of metadata also yield to other clients.
    pub fn advance(self, store: &Store) -> Result<Self> {
        if !self.has_more() {
            return Ok(self);
        }
        let id = self.session.to_string();
        let end = store
            .connection
            .prepare_cached(
                "SELECT ordinal FROM nodes WHERE session_id = ?1 AND ordinal > ?2
             AND ordinal <= ?3 ORDER BY ordinal LIMIT 1 OFFSET 127",
            )?
            .query_row(params![id, self.after, self.through], |r| {
                r.get::<_, i64>(0)
            })
            .optional()?
            .unwrap_or(self.through);
        self.count_through(store, &id, end)
    }

    /// A count sharing the foreground journal must yield for large
    /// messages too. Bound the JSON work to one maximum-size record's
    /// worth of bytes per job, still visiting at most 128 nodes. SQLite
    /// reads octet_length from the column size without parsing the JSON.
    pub fn advance_interactive(self, store: &Store) -> Result<Self> {
        if !self.has_more() {
            return Ok(self);
        }
        let id = self.session.to_string();
        let mut stmt = store.connection.prepare_cached(
            "SELECT ordinal, octet_length(record) FROM nodes
              WHERE session_id = ?1 AND ordinal > ?2 AND ordinal <= ?3
              ORDER BY ordinal LIMIT 128",
        )?;
        let mut rows = stmt.query(params![id, self.after, self.through])?;
        let mut end = self.after;
        let mut remaining = MAX_RECORD_BYTES as u64;
        while let Some(row) = rows.next()? {
            let size = read_u64(row, 1)?;
            if size > remaining {
                break;
            }
            end = row.get(0)?;
            remaining -= size;
        }
        if end == self.after {
            return Err(StoreError::Invalid(
                "missing or oversized statistics page".into(),
            ));
        }
        self.count_through(store, &id, end)
    }

    fn count_through(mut self, store: &Store, id: &str, end: i64) -> Result<Self> {
        let stats = &mut self.stats;
        let mut stmt = store.connection.prepare_cached(
            "SELECT id, record ->> '$.payload.type',
                    CASE record ->> '$.payload.data.role' WHEN 'tool' THEN 'toolResult'
                         ELSE record ->> '$.payload.data.role' END,
                    CASE WHEN record ->> '$.payload.type' = 'imported_metadata'
                         THEN record -> '$.payload.data.data'
                         ELSE record -> '$.payload.data.usage' END,
                    (SELECT COUNT(*) FROM json_each(record, '$.payload.data.content') AS blocks
                     WHERE blocks.value ->> '$.type' = 'tool_call'),
                    COALESCE(json_array_length(record, '$.payload.data.partial_response.tool_calls'), 0),
                    record ->> '$.payload.data.model'
               FROM nodes WHERE session_id = ?1 AND ordinal > ?2 AND ordinal <= ?3 AND
                    (record ->> '$.payload.type' IN ('message','user_shell')
                     OR (record ->> '$.payload.type' = 'interrupted_assistant'
                         AND record ->> '$.payload.data.partial_response.kind' IS NOT 'tool_uncertainty')
                     OR (record ->> '$.payload.type' = 'imported_metadata'
                         AND record ->> '$.payload.data.type' = 'usage'))",
        )?;
        let mut rows = stmt.query(params![id, self.after, end])?;
        while let Some(row) = rows.next()? {
            if !self.imported.is_empty() && self.imported.contains(&row.get::<_, String>(0)?) {
                continue;
            }
            let kind: String = row.get(1)?;
            let role = row.get::<_, Option<String>>(2)?;
            let usage = match kind.as_str() {
                "message" => count_message(stats, role.as_deref(), read_u64(row, 4)?),
                "interrupted_assistant" => {
                    let calls = read_u64(row, 4)?.saturating_add(read_u64(row, 5)?);
                    count_message(stats, Some("assistant"), calls)
                }
                "user_shell" => count_message(stats, None, 0),
                // A separate session-format usage entry can also be appended as native metadata.
                _ => true,
            };
            if usage && let Some(json) = row.get::<_, Option<String>>(3)? {
                let usage: Option<TokenUsage> = serde_json::from_str(&json)?;
                if let Some(usage) = usage {
                    // Imported entries and Claude and Codex replies keep the
                    // cache apart from their input.
                    let cache_apart = kind == "imported_metadata"
                        || TokenUsage::cache_apart_for(row.get::<_, Option<String>>(6)?.as_deref());
                    add_usage(&mut stats.usage, usage, cache_apart);
                }
            }
        }

        self.after = end;
        Ok(self)
    }

    /// Finish outside the journal worker when the scan needs imported blobs.
    pub fn finish(mut self, blobs: &BlobStore) -> Result<SessionStats> {
        if self.has_more() {
            return Err(StoreError::Invalid("incomplete session statistics".into()));
        }
        for (source, lines) in self.sources {
            read_legacy_stats(blobs, &source, lines, &mut self.stats)?;
        }
        Ok(self.stats)
    }
}

impl Store {
    pub fn session_stats(&self, id: SessionId, blobs: &BlobStore) -> Result<SessionStats> {
        let mut scan = self.begin_session_stats(id)?;
        while scan.has_more() {
            scan = scan.advance(self)?;
        }
        scan.finish(blobs)
    }

    /// Capture one consistent boundary for session statistics. Subsequent
    /// edits, branch changes and imports belong to the next reading.
    pub fn begin_session_stats(&self, id: SessionId) -> Result<SessionStatsScan> {
        let snapshot = self.connection.unchecked_transaction()?;
        let session = self.get_session(id)?;
        let through = snapshot.query_row(
            "SELECT COALESCE(MAX(ordinal), 0) FROM nodes WHERE session_id = ?1",
            [id.to_string()],
            |row| row.get(0),
        )?;
        let (source, imported) = self.imported_stats_lines(session)?;
        let mut sources = Vec::new();
        if let Some(identity) = source {
            let mut revisions: BTreeMap<Revision, HashSet<u64>> = BTreeMap::new();
            for &(rev, line) in imported.values() {
                revisions.entry(rev).or_default().insert(line);
            }
            for (revision, lines) in revisions {
                let source = self.get_legacy_import(&identity, revision)?.source;
                sources.push((source, lines));
            }
        }
        snapshot.commit()?;
        Ok(SessionStatsScan {
            session: id,
            after: 0,
            through,
            imported: imported.into_keys().collect(),
            sources,
            stats: SessionStats::default(),
        })
    }

    /// Imported session messages can be converted into a differently classified native node
    /// (e.g. a shell execution), and summary usage lives only in the source.
    /// Reconverted nodes can have new native IDs for the same original record.
    fn imported_stats_lines(&self, mut session: Session) -> Result<(Option<String>, SourceLines)> {
        let c = &self.connection;
        if !legacy_import::schema_available(c)? {
            return Ok((None, HashMap::new()));
        }
        let mut copies = Vec::new();
        while let Some(from) = session.copied_from {
            copies.push((session.id, from.head));
            session = self.get_session(from.session_id)?;
        }
        let identity: Option<String> = c
            .query_row(
                &format!("SELECT identity FROM {SOURCES} WHERE session_id = ?1"),
                [session.id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        let Some(identity) = identity else {
            return Ok((None, HashMap::new()));
        };
        let mut stmt = c.prepare(
            &format!("SELECT n.id, first_value(e.revision) OVER original, first_value(e.source_line) OVER original
             FROM nodes n
             JOIN {ENTRIES} e ON e.rowid = (
                 SELECT rowid FROM {ENTRIES} WHERE node_id = n.id ORDER BY rowid DESC LIMIT 1
             ) WHERE n.session_id = ?1
             WINDOW original AS (PARTITION BY e.source_id, e.source_sha256 ORDER BY e.revision DESC)"),
        )?;
        let mut lines: SourceLines = stmt
            .query_map([session.id.to_string()], |row| {
                Ok((row.get(0)?, (read_u64(row, 1)?, read_u64(row, 2)?)))
            })?
            .collect::<rusqlite::Result<_>>()?;

        // Forks allocate new IDs. copy_path appends the non-label ancestors of
        // the recorded source head in order, followed by labels and later edits.
        for (target, head) in copies.into_iter().rev() {
            if lines.is_empty() || head.is_none() {
                return Ok((None, HashMap::new()));
            }
            let mut ancestors = c.prepare(
                "WITH RECURSIVE spine(id, parent_id) AS (
                    SELECT id, parent_id FROM nodes WHERE id = ?1
                    UNION ALL SELECT n.id, n.parent_id FROM nodes n JOIN spine ON n.id = spine.parent_id
                 )
                 SELECT n.id FROM spine JOIN nodes n USING (id)
                 WHERE NOT COALESCE(n.record ->> '$.payload.type' = 'imported_metadata'
                    AND n.record ->> '$.payload.data.type' = 'label', false)
                 ORDER BY n.ordinal",
            )?;
            let mut copied =
                c.prepare("SELECT id FROM nodes WHERE session_id = ?1 ORDER BY ordinal")?;
            let mut originals = ancestors.query([head.map(|id| id.to_string())])?;
            let mut destinations = copied.query([target.to_string()])?;
            let mut retained = HashMap::new();
            while let Some(row) = originals.next()? {
                let dest = destinations
                    .next()?
                    .ok_or_else(|| StoreError::Corrupt("missing copied node".into()))?;
                if let Some(line) = lines.remove(&row.get::<_, String>(0)?) {
                    retained.insert(dest.get(0)?, line);
                }
            }
            lines = retained;
        }
        Ok((Some(identity), lines))
    }
}

type SourceLines = HashMap<String, (Revision, u64)>;

/// Session statistics include system, shell, and other message roles in the total, and gives
/// only assistant and tool-result messages a usage contribution.
fn count_message(stats: &mut SessionStats, role: Option<&str>, calls: u64) -> bool {
    stats.total_messages = stats.total_messages.saturating_add(1);
    match role {
        Some("user") => stats.user_messages = stats.user_messages.saturating_add(1),
        Some("assistant") => {
            stats.assistant_messages = stats.assistant_messages.saturating_add(1);
            stats.tool_calls = stats.tool_calls.saturating_add(calls);
            return true;
        }
        Some("toolResult") => {
            stats.tool_results = stats.tool_results.saturating_add(1);
            return true;
        }
        _ => {}
    }
    false
}

/// Adds `usage` to `totals`, whose input counts the whole prompt. Session
/// files, imported entries and Claude and Codex replies store disjoint prompt
/// buckets (`cache_apart`); Quip's native OpenAI prompt_tokens already
/// includes the cache and must be added exactly once.
fn add_usage(totals: &mut TokenUsage, usage: TokenUsage, cache_apart: bool) {
    totals.input = totals.input.saturating_add(usage.prompt(cache_apart));
    totals.output = totals.output.saturating_add(usage.output);
    totals.cache_read = totals.cache_read.saturating_add(usage.cache_read);
    totals.cache_write = totals.cache_write.saturating_add(usage.cache_write);
}

fn read_legacy_stats(
    blobs: &BlobStore,
    source: &BlobRef,
    mut selected: HashSet<u64>,
    stats: &mut SessionStats,
) -> Result<()> {
    const MAX_ENTRY_BYTES: u64 = 8 * 1024 * 1024;
    let mut reader = BufReader::new(blobs.open_reader(source)?);
    let mut bytes = Vec::new();
    for line in 1.. {
        if !selected.remove(&line) {
            if reader.skip_until(b'\n')? == 0 {
                return Err(StoreError::Corrupt("missing session source line".into()));
            }
            continue;
        }
        bytes.clear();
        let read = reader
            .by_ref()
            .take(MAX_ENTRY_BYTES + 3)
            .read_until(b'\n', &mut bytes)?;
        if read == 0 {
            return Err(StoreError::Corrupt("missing session source line".into()));
        }
        // Match the importer's line byte limit, including support for CRLF.
        let body = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
        let body = body.strip_suffix(b"\r").unwrap_or(body);
        if body.len() as u64 > MAX_ENTRY_BYTES {
            return Err(StoreError::Corrupt(
                "session entry exceeds the import limit".into(),
            ));
        }
        let entry: Value = serde_json::from_slice(body)?;
        add_legacy_entry(stats, &entry);
        if selected.is_empty() {
            break;
        }
    }
    Ok(())
}

fn add_legacy_entry(stats: &mut SessionStats, entry: &Value) {
    let usage = match entry["type"].as_str() {
        Some("message") => {
            let message = &entry["message"];
            let role = message["role"].as_str();
            let calls = message["content"].as_array().map_or(0, |content| {
                content
                    .iter()
                    .filter(|block| block["type"] == "toolCall")
                    .count() as u64
            });
            if !count_message(stats, role, calls) {
                return;
            }
            &message["usage"]
        }
        Some("usage" | "compaction" | "branch_summary") => &entry["usage"],
        _ => return,
    };
    if let Some(cost) = usage["cost"]["total"]
        .as_f64()
        .filter(|c| c.is_finite() && *c >= 0.0)
    {
        stats.cost_usd = (stats.cost_usd + cost).min(f64::MAX);
    }
    let tokens = |name: &str| usage[name].as_u64().unwrap_or(0);
    add_usage(
        &mut stats.usage,
        TokenUsage {
            input: tokens("input"),
            output: tokens("output"),
            cache_read: tokens("cacheRead"),
            cache_write: tokens("cacheWrite"),
        },
        true,
    );
}
