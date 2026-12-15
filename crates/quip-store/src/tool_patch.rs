//! The patch an `edit` or `write` call saved, for clients that draw its diff. The
//! lookup reads a few fields of one record. Older creations can supply the
//! added lines from the saved content. Never inspect the current file.

use crate::*;
use rusqlite::types::ValueRef;
use serde::Deserialize;
use serde_json::Value;
use std::io::{BufReader, Read};

const PATCH: &str = "SELECT record ->> '$.name',
        state = 'settled' AND json_type(record, '$.outcome.is_error') = 'false'
            AND COALESCE(record ->> '$.outcome.structured_content.outcome_unknown', 0) = 0,
        json_type(record, '$.outcome.structured_content.patch'),
        record ->> '$.outcome.structured_content.patch',
        record -> '$.outcome.structured_content.details_blob',
        record ->> '$.outcome.structured_content.display_truncated',
        (SELECT value -> '$.source'
           FROM json_each(record, '$.outcome.content')
          WHERE value ->> '$.type' = 'resource'
          LIMIT 1),
        record -> '$.outcome.structured_content.display',
        CASE WHEN record ->> '$.name' = 'write'
                  AND record ->> '$.outcome.structured_content.display.created' = 1
                  AND json_type(record, '$.outcome.structured_content.patch') IS NULL
                  AND json_type(record, '$.outcome.structured_content.details_blob') IS NULL
                  AND json_type(record, '$.arguments.content') = 'text'
             THEN substr(CAST(record ->> '$.arguments.content' AS BLOB), 1, ?2 + 1) END
   FROM tools WHERE id = ?1";

/// Structured content moved to a blob larger than this is not read for its
/// patch. An edit's is its patch, at most 50 KiB, and a few small facts.
const MAX_MOVED_DETAILS_BYTES: u64 = 16 * 1024 * 1024;

// The default native tool preview limits. Read one extra byte to detect a cut.
const CREATION_BYTES: usize = 50 * 1024;
const CREATION_LINES: usize = 2_000;

/// Where a file change's displayed patch is kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PatchSource {
    /// No patch was recorded for this call.
    None,
    /// In the journal record.
    Inline(String),
    /// In the blob that holds the call's structured content, which was too
    /// large for the record.
    Moved(BlobRef),
}

/// What the journal records about a file change's patch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolPatchRecord {
    pub source: PatchSource,
    /// The edit displayed only the head of its patch. A moved patch records
    /// this beside it in the blob.
    pub truncated: bool,
    /// The artifact with the whole patch, saved when its display was cut.
    pub full: Option<BlobRef>,
    /// The edit's display facts, kept in the record even when its
    /// structured content moved.
    pub display: Option<ToolDisplay>,
}

/// A patch as sent to a client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolPatchText {
    pub patch: Option<String>,
    pub truncated: bool,
    pub blob: Option<BlobRef>,
    /// The edit's display facts, sent with its patch.
    pub display: Option<ToolDisplay>,
}

impl Store {
    /// Where the patch of the invocation `id` is kept. Only a successful
    /// file change can have one.
    pub fn tool_patch(&self, id: ToolInvocationId) -> Result<ToolPatchRecord> {
        let found = self
            .connection
            .query_row(
                PATCH,
                rusqlite::params![id.to_string(), CREATION_BYTES as i64],
                |row| {
                    let name: Option<String> = row.get(0)?;
                    let failed = !matches!(row.get_ref(1)?, ValueRef::Integer(1));
                    let kind: Option<String> = row.get(2)?;
                    let inline: Option<String> = row.get(3)?;
                    let moved: Option<String> = row.get(4)?;
                    let truncated = matches!(row.get_ref(5)?, ValueRef::Integer(1));
                    let full: Option<String> = row.get(6)?;
                    let display: Option<String> = row.get(7)?;
                    let created: Option<Vec<u8>> = row.get(8)?;
                    Ok((
                        name, failed, kind, inline, moved, truncated, full, display, created,
                    ))
                },
            )
            .optional()?;
        let Some((name, failed, kind, inline, moved, truncated, full, display, created)) = found
        else {
            return Err(StoreError::NotFound {
                kind: "tool invocation",
                id: id.to_string(),
            });
        };
        let none = ToolPatchRecord {
            source: PatchSource::None,
            truncated: false,
            full: None,
            display: None,
        };
        if !matches!(name.as_deref(), Some("edit" | "write")) || failed {
            return Ok(none);
        }
        let reference = |text: Option<String>| {
            text.and_then(|text| serde_json::from_str::<BlobRef>(&text).ok())
        };
        let display = display
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .filter(Value::is_object)
            .map(|value| ToolDisplay::from_value(&value));
        if let Some(created) = created
            && display.is_some_and(|facts| facts.created == Some(true))
        {
            let (patch, truncated) = creation_patch(&created);
            return Ok(ToolPatchRecord {
                source: PatchSource::Inline(patch),
                truncated,
                full: None,
                display,
            });
        }
        let source = match (kind.as_deref(), inline, reference(moved)) {
            (Some("text"), Some(patch), _) => PatchSource::Inline(patch),
            (_, _, Some(blob)) => PatchSource::Moved(blob),
            _ => return Ok(none),
        };
        Ok(ToolPatchRecord {
            source,
            truncated,
            full: reference(full),
            display,
        })
    }
}

/// A single addition hunk from a historical creation. The transcript already
/// has the title, so the projection needs neither a filename nor a path lookup.
fn creation_patch(bytes: &[u8]) -> (String, bool) {
    let prefix = &bytes[..bytes.len().min(CREATION_BYTES)];
    let text = std::str::from_utf8(prefix)
        .unwrap_or_else(|error| std::str::from_utf8(&prefix[..error.valid_up_to()]).unwrap());
    let lines = text.lines().take(CREATION_LINES).count();
    let cut = bytes.len() > text.len() || text.lines().nth(CREATION_LINES).is_some();
    let mut patch = format!("@@ -0,0 +1,{lines} @@\n");
    for line in text.lines().take(lines) {
        patch.push('+');
        patch.push_str(line);
        patch.push('\n');
    }
    (patch, cut)
}

impl ToolPatchRecord {
    /// The patch, read from its blob when it was moved, and cut to at most
    /// `max_bytes` at the end of a line. Only a line longer than `max_bytes`
    /// is cut inside, at a character boundary.
    pub fn read(self, blobs: &BlobStore, max_bytes: usize) -> Result<ToolPatchText> {
        let (patch, truncated) = match self.source {
            PatchSource::None => (None, false),
            PatchSource::Inline(patch) => (Some(patch), self.truncated),
            PatchSource::Moved(reference) => moved_patch(blobs, &reference)?,
        };
        let (patch, cut) = match patch {
            Some(patch) => {
                let (patch, cut) = cut_patch(patch, max_bytes);
                (Some(patch), cut)
            }
            None => (None, false),
        };
        Ok(ToolPatchText {
            truncated: patch.is_some() && (truncated || cut),
            blob: patch.as_ref().and(self.full),
            display: patch.as_ref().and(self.display),
            patch,
        })
    }
}

#[derive(Deserialize)]
struct Moved {
    #[serde(default)]
    patch: Option<Value>,
    #[serde(default)]
    display_truncated: Option<Value>,
}

/// The patch kept in moved structured content. Only its two fields are
/// held; the rest is parsed and dropped as it is read.
fn moved_patch(blobs: &BlobStore, reference: &BlobRef) -> Result<(Option<String>, bool)> {
    if reference.byte_length > MAX_MOVED_DETAILS_BYTES {
        return Ok((None, false));
    }
    let reader = BufReader::new(blobs.open_reader(reference)?.take(MAX_MOVED_DETAILS_BYTES));
    let Ok(moved) = serde_json::from_reader::<_, Moved>(reader) else {
        return Ok((None, false));
    };
    let patch = match moved.patch {
        Some(Value::String(patch)) => Some(patch),
        _ => None,
    };
    Ok((patch, moved.display_truncated == Some(Value::Bool(true))))
}

fn cut_patch(mut patch: String, max_bytes: usize) -> (String, bool) {
    if patch.len() <= max_bytes {
        return (patch, false);
    }
    let mut end = match patch.as_bytes()[..max_bytes]
        .iter()
        .rposition(|&byte| byte == b'\n')
    {
        Some(newline) => newline + 1,
        None => max_bytes,
    };
    while !patch.is_char_boundary(end) {
        end -= 1;
    }
    patch.truncate(end);
    (patch, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_patch_is_cut_after_its_last_whole_line() {
        assert_eq!(cut_patch("ab\ncd\n".into(), 6), ("ab\ncd\n".into(), false));
        assert_eq!(cut_patch("ab\ncd\n".into(), 5), ("ab\n".into(), true));
        assert_eq!(cut_patch("abcdef".into(), 4), ("abcd".into(), true));
        assert_eq!(cut_patch("aéb".into(), 2), ("a".into(), true));
    }

    #[test]
    fn a_historical_creation_is_bounded_by_lines_and_whole_characters() {
        let mut bytes = vec![b'x'; CREATION_BYTES - 1];
        bytes.extend("ß".as_bytes());
        let (patch, cut) = creation_patch(&bytes);
        assert!(cut);
        assert!(patch.ends_with("xx\n") && !patch.contains('�'));
        let (patch, cut) = creation_patch("a\n".repeat(CREATION_LINES + 1).as_bytes());
        assert!(cut);
        assert_eq!(patch.lines().count(), CREATION_LINES + 1);
    }

    #[test]
    fn each_lookup_reads_one_record_by_its_key() {
        let store = Store::in_memory().unwrap();
        let plan = store
            .connection
            .prepare(&format!("EXPLAIN QUERY PLAN {PATCH}"))
            .unwrap()
            .query_map(rusqlite::params!["", CREATION_BYTES as i64], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            plan.iter().any(|step| step.contains("USING INDEX")
                || step.contains("USING PRIMARY KEY")
                || step.contains("USING INTEGER PRIMARY KEY")),
            "{plan:?}"
        );
        assert!(
            plan.iter().all(|step| !step.starts_with("SCAN tools")),
            "{plan:?}"
        );
    }
}
