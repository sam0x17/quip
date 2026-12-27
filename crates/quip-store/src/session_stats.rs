//! Session statistics use the immutable tree, including abandoned branches and
//! pre-compaction messages. No message text or tool arguments leave the store.

mod imports;

use crate::*;
use imports::Imports;
use serde_json::Value;
use std::{
    collections::HashSet,
    io::{BufRead, BufReader, Read},
};

/// A snapshot of a chat's statistics, read over several journal jobs. Nodes
/// and import entries are append-only. Freeze both upper bounds in one
/// transaction, then release the journal between mapping and counting pages.
pub struct SessionStatsScan {
    session: SessionId,
    after: i64,
    through: i64,
    imports: Option<Box<Imports>>,
    stats: SessionStats,
}

impl SessionStatsScan {
    /// Whether another page of import mapping or node counting remains.
    pub fn has_more(&self) -> bool {
        self.after < self.through || self.imports.as_deref().is_some_and(Imports::pending)
    }

    /// Whether finishing may need blocking reads of the original files.
    /// For a fork this is conservative until the source is known.
    pub fn has_sources(&self) -> bool {
        self.imports.as_deref().is_some_and(Imports::has_sources)
    }

    /// Read up to 128 nodes from the same journal, including any nodes
    /// that contribute nothing. Limit before filtering by JSON fields so
    /// long stretches of metadata also yield to other clients.
    pub fn advance(mut self, store: &Store) -> Result<Self> {
        if let Some(imports) = self.imports.as_deref_mut().filter(|i| i.pending()) {
            imports.advance(store)?;
            return Ok(self);
        }
        if self.after == self.through {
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
    pub fn advance_interactive(mut self, store: &Store) -> Result<Self> {
        if let Some(imports) = self.imports.as_deref_mut().filter(|i| i.pending()) {
            imports.advance(store)?;
            return Ok(self);
        }
        if self.after == self.through {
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
            "SELECT ordinal, record ->> '$.payload.type',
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
                         AND record ->> '$.payload.data.type' = 'usage'))
               ORDER BY ordinal",
        )?;
        let mut rows = stmt.query(params![id, self.after, end])?;
        while let Some(row) = rows.next()? {
            if let Some(imports) = self.imports.as_deref()
                && imports.contains(row.get(0)?)
            {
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
                    let model = row.get::<_, Option<String>>(6)?;
                    let cache_apart = kind == "imported_metadata"
                        || TokenUsage::cache_apart_for(model.as_deref());
                    let completed_reply = kind == "message" && role.as_deref() == Some("assistant");
                    add_usage(
                        stats,
                        model.as_deref(),
                        &usage,
                        cache_apart,
                        completed_reply,
                    );
                }
            }
        }

        self.after = end;
        Ok(self)
    }

    /// Finish outside the journal worker when the scan needs imported blobs.
    pub fn finish(self, blobs: &BlobStore) -> Result<SessionStats> {
        self.finish_with_cancel(blobs, || false)
    }

    /// Stop between source files, verification reads and line chunks when
    /// the reader disconnects. A single filesystem call or JSON decode can
    /// still run to completion. Cancellation returns an interrupted I/O error.
    pub fn finish_with_cancel(
        mut self,
        blobs: &BlobStore,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<SessionStats> {
        if self.has_more() {
            return Err(StoreError::Invalid("incomplete session statistics".into()));
        }
        if let Some(imports) = self.imports {
            imports.finish(blobs, &mut self.stats, &mut cancelled)?;
        }
        Ok(self.stats)
    }
}

impl Store {
    /// Check the window used to extend whole-chat totals. A new node on
    /// another branch does not advance the visible head. Keep the ordinary
    /// metadata poll bounded even after a long disconnect or a large import.
    pub fn session_activity(
        &self,
        id: SessionId,
        branch: BranchId,
        after: Option<UsageCursor>,
    ) -> Result<(Session, UsageCursor, bool)> {
        let tx = self.connection.unchecked_transaction()?;
        let session = self.get_session(id)?;
        let key = id.to_string();
        let through = tx
            .prepare_cached("SELECT COALESCE(MAX(ordinal), 0) FROM nodes WHERE session_id = ?1")?
            .query_row([&key], |r| read_u64(r, 0))?;
        // A later import can reuse every node and move its original
        // line. Copies may have arbitrarily deep ancestry. For those,
        // invalidate conservatively on any new import mapping instead
        // of following the full chain on the interactive connection.
        let imports = if !legacy_import::schema_available(&tx)? {
            0
        } else if session.copied_from.is_some() {
            tx.prepare_cached(&format!(
                "SELECT COALESCE(MAX(rowid), 0) FROM {}",
                legacy_import::ENTRIES
            ))?
            .query_row([], |r| read_u64(r, 0))?
        } else {
            tx.prepare_cached(&format!(
                "SELECT latest_revision FROM {} WHERE session_id = ?1",
                legacy_import::SOURCES
            ))?
            .query_row([&key], |r| read_u64(r, 0))
            .optional()?
            .unwrap_or(0)
        };
        let cursor = UsageCursor { through, imports };
        let recount = if let Some(previous) = after {
            if branch != session.active_branch
                || previous.imports != imports
                || previous.through > through
            {
                true
            } else if previous.through == through {
                false
            } else {
                // Read no payloads. The index seeks to the first append
                // in this session, even when other sessions interleave.
                tx.prepare_cached(
                    "SELECT count(*) > 128 OR COALESCE(MAX(branch_id != ?3), 0)
                       FROM (SELECT branch_id FROM nodes
                             WHERE session_id = ?1 AND ordinal > ?2
                             ORDER BY ordinal LIMIT 129)",
                )?
                .query_row(
                    params![key, sql_integer(previous.through)?, branch.to_string()],
                    |r| r.get(0),
                )?
            }
        } else {
            false
        };
        tx.commit()?;
        Ok((session, cursor, recount))
    }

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
        let imports = Imports::begin(&snapshot, session)?;
        snapshot.commit()?;
        Ok(SessionStatsScan {
            session: id,
            after: 0,
            through,
            imports,
            stats: SessionStats::default(),
        })
    }
}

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

/// Keep each scan and its reply bounded even for imported chats. Match
/// existing rows after reaching the limit and combine only new keys.
const MAX_MODELS: usize = 64;

fn model_row<'a>(
    rows: &'a mut Vec<ModelUsage>,
    model: Option<&str>,
    sample: Option<&GenerationSample>,
) -> &'a mut ModelUsage {
    // Never identify a model by a truncated prefix. Old records and unsafe
    // imported labels contribute to the totals with unknown dimensions.
    let label = |value: &str, max: usize| {
        !value.is_empty()
            && value.len() <= max
            && !value.contains("://")
            && !value.starts_with('/')
            && !value.contains(['@', '\\'])
            && !value.chars().any(char::is_control)
    };
    let model = model.filter(|name| label(name, 128));
    let backend = sample
        .map(|s| s.backend.as_str())
        .filter(|name| label(name, 32));
    let effort = sample
        .and_then(|s| s.effort.as_deref())
        .filter(|name| label(name, 32));
    let hardware = sample.and_then(|s| s.hardware);
    let context_tokens = sample.map(|s| s.context_tokens).filter(|&n| n > 0);
    // Typically one or two rows. Allocate the labels just once per key.
    if let Some(i) = rows.iter().position(|row| {
        !row.other
            && row.model.as_deref() == model
            && row.backend.as_deref() == backend
            && row.hardware == hardware
            && row.effort.as_deref() == effort
            && row.context_tokens == context_tokens
    }) {
        return &mut rows[i];
    }
    if rows.len() < MAX_MODELS {
        rows.push(ModelUsage {
            model: model.map(str::to_owned),
            backend: backend.map(str::to_owned),
            hardware,
            effort: effort.map(str::to_owned),
            context_tokens,
            ..Default::default()
        });
    } else if rows.len() == MAX_MODELS {
        rows.push(ModelUsage {
            other: true,
            ..Default::default()
        });
    }
    rows.last_mut().expect("model or overflow row")
}

/// Every recorded usage contributes exactly once to each total. Normalize
/// cache accounting before adding it and keep per-reply samples out of sums.
fn add_usage(
    stats: &mut SessionStats,
    model: Option<&str>,
    usage: &TokenUsage,
    cache_apart: bool,
    completed_reply: bool,
) {
    let input = usage.prompt(cache_apart);
    let add = |totals: &mut TokenUsage| {
        totals.input = totals.input.saturating_add(input);
        totals.output = totals.output.saturating_add(usage.output);
        totals.cache_read = totals.cache_read.saturating_add(usage.cache_read);
        totals.cache_write = totals.cache_write.saturating_add(usage.cache_write);
    };
    add(&mut stats.usage);
    let row = model_row(&mut stats.by_model, model, usage.generation.as_deref());
    row.requests = row.requests.saturating_add(1);
    add(&mut row.usage);
    if completed_reply {
        row.speed.record(usage);
    }
}

fn read_legacy_stats(
    blobs: &BlobStore,
    source: &BlobRef,
    mut selected: HashSet<u64>,
    stats: &mut SessionStats,
    cancelled: &mut impl FnMut() -> bool,
) -> Result<()> {
    const MAX_ENTRY_BYTES: usize = 8 * 1024 * 1024;
    const CHUNK: usize = 64 * 1024;
    let mut reader = BufReader::new(blobs.open_reader_with_cancel(source, cancelled)?);
    let mut bytes = Vec::new();
    for line in 1.. {
        let keep = selected.remove(&line);
        bytes.clear();
        loop {
            // A skipped line can span the whole blob. Bound even those
            // reads and discard each skipped chunk before the next.
            blobs::check_cancelled(cancelled)?;
            let limit = CHUNK.min(MAX_ENTRY_BYTES + 3 - bytes.len());
            let read = reader
                .by_ref()
                .take(limit as u64)
                .read_until(b'\n', &mut bytes)?;
            if read == 0 && bytes.is_empty() {
                return Err(StoreError::Corrupt("missing session source line".into()));
            }
            if bytes.ends_with(b"\n") || read < CHUNK {
                break;
            }
            if !keep {
                bytes.clear();
            }
        }
        if !keep {
            continue;
        }
        // Match the importer's line byte limit, including support for CRLF.
        let body = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
        let body = body.strip_suffix(b"\r").unwrap_or(body);
        if body.len() > MAX_ENTRY_BYTES {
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
    let source = match entry["type"].as_str() {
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
            message
        }
        Some("usage" | "compaction" | "branch_summary") => entry,
        _ => return,
    };
    let usage = &source["usage"];
    if let Some(cost) = usage["cost"]["total"]
        .as_f64()
        .filter(|c| c.is_finite() && *c >= 0.0)
    {
        stats.cost_usd = (stats.cost_usd + cost).min(f64::MAX);
    }
    // A message or a charge without token counters is not a usage record.
    if !["input", "output", "cacheRead", "cacheWrite"]
        .iter()
        .any(|&key| usage[key].is_u64())
    {
        return;
    }
    let tokens = |name: &str| usage[name].as_u64().unwrap_or(0);
    add_usage(
        stats,
        source["model"]
            .as_str()
            .or_else(|| source["modelId"].as_str()),
        &TokenUsage {
            input: tokens("input"),
            output: tokens("output"),
            cache_read: tokens("cacheRead"),
            cache_write: tokens("cacheWrite"),
            generation: None,
        },
        true,
        false,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::ErrorKind, os::unix::fs::PermissionsExt};

    fn interrupted<T>(result: Result<T>) {
        assert!(matches!(result, Err(StoreError::Io(e)) if e.kind() == ErrorKind::Interrupted));
    }

    #[test]
    fn speed_rows_distinguish_split_and_single_workers_and_older_history() {
        let mut stats = SessionStats::default();
        let one = quip_types::GenerationHardware::rtx_4090(1);
        let two = quip_types::GenerationHardware::rtx_4090(2);
        for (hardware, output) in [(one, 41), (two, 21), (None, 11), (one, 61)] {
            let usage = TokenUsage {
                generation: Some(Box::new(GenerationSample {
                    backend: "llama.cpp".into(),
                    hardware,
                    decode_us: Some(1_000_000),
                    ..Default::default()
                })),
                output,
                ..Default::default()
            };
            add_usage(&mut stats, Some("same"), &usage, false, true);
        }
        let rows: Vec<_> = stats
            .by_model
            .iter()
            .map(|r| (r.hardware, r.speed.average()))
            .collect();
        assert_eq!(
            rows,
            [(one, Some(50.0)), (two, Some(20.0)), (None, Some(10.0))]
        );
        assert_eq!(stats.usage.output, 134);
    }

    #[test]
    fn overflow_preserves_old_keys_and_all_usage() {
        let mut stats = SessionStats::default();
        let usage = TokenUsage {
            output: 3,
            ..Default::default()
        };
        for i in 0..MAX_MODELS + 2 {
            add_usage(&mut stats, Some(&format!("model-{i}")), &usage, false, true);
        }
        add_usage(&mut stats, Some("model-0"), &usage, false, true);
        assert_eq!(stats.by_model.len(), MAX_MODELS + 1);
        assert_eq!(stats.by_model[0].requests, 2);
        let last = stats.by_model.last().unwrap();
        assert!(last.other && last.model.is_none());
        assert_eq!((last.requests, last.usage.output), (2, 6));
        assert_eq!(
            stats.usage.output,
            stats
                .by_model
                .iter()
                .map(|row| row.usage.output)
                .sum::<u64>()
        );
    }

    #[test]
    fn original_entries_use_only_the_model_on_the_usage_record() {
        let mut stats = SessionStats::default();
        for entry in [
            serde_json::json!({"type":"message","message":{"role":"assistant","model":"original","usage":{"input":4,"cacheRead":2}}}),
            serde_json::json!({"type":"compaction","model":"original","usage":{"output":5}}),
            serde_json::json!({"type":"message","message":{"role":"assistant","model":"unused"}}),
            serde_json::json!({"type":"usage","model":"x".repeat(256),"usage":{"output":9}}),
            serde_json::json!({"type":"branch_summary","model":"hidden\nlabel","usage":{"input":2}}),
        ] {
            add_legacy_entry(&mut stats, &entry);
        }
        let [original, unknown] = stats.by_model.as_slice() else {
            panic!("expected two groups")
        };
        assert_eq!(original.model.as_deref(), Some("original"));
        assert_eq!(
            (
                original.requests,
                original.usage.input,
                original.usage.output
            ),
            (2, 6, 5)
        );
        assert_eq!(original.speed.samples, 0);
        assert_eq!(unknown.model, None);
        assert_eq!(
            (unknown.requests, unknown.usage.input, unknown.usage.output),
            (2, 2, 9)
        );
    }

    #[test]
    fn verification_stops_between_digest_reads() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let blobs = BlobStore::open(root.path().join("blobs")).unwrap();
        let source = blobs
            .put(
                std::io::repeat(0).take(256 * 1024),
                "application/x-ndjson",
                u64::MAX,
            )
            .unwrap();
        let mut checks = 0;
        interrupted(blobs.open_reader_with_cancel(&source, &mut || {
            checks += 1;
            checks == 3
        }));
        assert!(blobs.open_reader(&source).is_ok());
    }

    #[test]
    fn long_selected_and_skipped_lines_stop_between_chunks() {
        let blobs = BlobStore::in_memory();
        let mut body = br#"{"type":"message","message":{"role":"assistant"}}"#.to_vec();
        body.resize(4 * 64 * 1024, b' ');
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(br#"{"type":"message","message":{"role":"user"}}"#);
        // The last line has no newline and ends exactly at a chunk boundary.
        body.resize(5 * 64 * 1024 + 2, b' ');
        let source = blobs
            .put(body.as_slice(), "application/x-ndjson", u64::MAX)
            .unwrap();
        for line in [1, 2] {
            let mut checks = 0;
            let mut stats = SessionStats::default();
            interrupted(read_legacy_stats(
                &blobs,
                &source,
                HashSet::from([line]),
                &mut stats,
                &mut || {
                    checks += 1;
                    checks == 4
                },
            ));
            assert_eq!(stats, SessionStats::default());
        }
        let mut stats = SessionStats::default();
        read_legacy_stats(
            &blobs,
            &source,
            HashSet::from([1, 2]),
            &mut stats,
            &mut || false,
        )
        .unwrap();
        assert_eq!((stats.user_messages, stats.assistant_messages), (1, 1));
    }

    #[test]
    fn transferred_revision_metadata_yields_at_the_byte_budget() {
        let mut source = Store::in_memory().unwrap();
        let blobs = BlobStore::in_memory();
        let mut id = None;
        // Each revision contributes one distinct source and two long
        // provenance fields. Together they fit one row page but exceed 1 MiB.
        for revision in 1..=36 {
            let node = NodeId::new();
            let body = format!(
                "{{\"type\":\"session\"}}\n{{\"type\":\"usage\",\"usage\":{{\"output\":{revision}}}}}\n"
            );
            let input = PreparedImport {
                source_identity: "transfer-test".into(),
                source: blobs
                    .put(body.as_bytes(), "application/x-ndjson", 1024)
                    .unwrap(),
                format_version: 3,
                converter_version: 1,
                original_session_id: "original".into(),
                name: Some("a".repeat(16_384)),
                source_cwd: Some("b".repeat(16_384)),
                parent_session: None,
                created_at: Some(1),
                entries: vec![PreparedImportEntry {
                    source_id: revision.to_string(),
                    source_parent_id: None,
                    source_line: 2,
                    source_sha256: "ab".repeat(32),
                    id: node,
                    parent: None,
                    created_at: revision,
                    payload: NodePayload::Message(Message::text(Role::User, "native")),
                }],
                reopened_head: Some(node),
                heads: vec![node],
                issue_counts: Default::default(),
                read_only: false,
            };
            let request = LegacyImportRequest {
                command_id: CommandId::new(),
                expected_revision: (revision > 1).then_some(revision - 1),
                cwd_override: (revision == 1).then(|| "/test".into()),
            };
            id = Some(
                source
                    .import_legacy(&request, input, revision)
                    .unwrap()
                    .revision
                    .session_id,
            );
        }
        let mut bytes = Vec::new();
        source
            .export_session_jsonl(id.unwrap(), &blobs, &mut bytes, 40)
            .unwrap();
        let mut target = Store::in_memory().unwrap();
        let inspected = inspect_session_export(bytes.as_slice()).unwrap();
        let (chat, _) = target
            .import_session_export(
                bytes.as_slice(),
                &blobs,
                SessionImportRequest {
                    export: &inspected,
                    cwd: "/target",
                    environment: EnvironmentId::new(),
                },
                41,
            )
            .unwrap();
        let mut scan = target.begin_session_stats(chat.id).unwrap();
        let mut pages = 0;
        while scan.has_more() {
            let before = record_bytes_read();
            scan = scan.advance_interactive(&target).unwrap();
            let read = record_bytes_read().wrapping_sub(before);
            assert!(read <= MAX_RECORD_BYTES as u64);
            if read >= 32 * 1024 {
                pages += 1;
            }
        }
        assert_eq!(pages, 2);
        let stats = scan.finish(&blobs).unwrap();
        assert_eq!(stats.usage.output, (1..=36).sum::<u64>());
        assert_eq!(stats.user_messages, 0);

        let mut retry = target.begin_session_stats(chat.id).unwrap();
        while retry.has_more() {
            retry = retry.advance_interactive(&target).unwrap();
        }
        let mut checks = 0;
        interrupted(retry.finish_with_cancel(&blobs, || {
            checks += 1;
            // Each in-memory source takes one open and two line reads.
            checks == 4
        }));
    }
}
