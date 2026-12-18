//! Display facts for a chat's tool calls. Each lookup reads a few small
//! fields of one record; arguments and output never leave the journal.
//! The executor's `moved_details` keeps every field read here beside the
//! blob reference when a result's structured content moves to a blob.

use crate::*;
use rusqlite::{Row, types::ValueRef};
use serde_json::Value;
use std::collections::HashSet;

const SUMMARY: &str = "SELECT id, state, record ->> '$.name',
        record ->> '$.outcome.is_error',
        record -> '$.outcome.structured_content.display',
        record ->> '$.outcome.structured_content.exit_code',
        record ->> '$.outcome.structured_content.wall_time_seconds',
        record ->> '$.outcome.structured_content.outcome_unknown',
        record ->> '$.outcome.structured_content.display_complete_lines',
        json_type(record, '$.outcome.structured_content.patch'),
        json_type(record, '$.outcome.structured_content.details_blob'),
        CASE WHEN record ->> '$.name' IN ('edit', 'write')
                  AND json_type(record, '$.outcome.structured_content.display') IS NULL
                  AND json_type(record, '$.outcome.structured_content.patch') = 'text'
             THEN record ->> '$.outcome.structured_content.patch' END,
        json_type(record, '$.outcome.structured_content.display_truncated'),
        record ->> '$.outcome.structured_content.lines_read',
        record ->> '$.outcome.structured_content.matches',
        record ->> '$.outcome.structured_content.entries',
        run_id,
        record ->> '$.outcome.structured_content.timed_out',
        record ->> '$.outcome.structured_content.output_limit',
        record ->> '$.outcome.structured_content.status',
        record ->> '$.outcome.structured_content.job',
        json_type(record, '$.arguments.content')
   FROM tools INDEXED BY tools_session_call
  WHERE session_id = ?1 AND call_id = ?2
  ORDER BY rowid DESC LIMIT 1";

/// Forks and clones copy a chat's nodes, call IDs included, but not its tool
/// invocations. A call missing from a chat is looked up in the chat it was
/// copied from, and so on, at most this many copies back.
const MAX_COPY_DEPTH: usize = 16;

impl Store {
    /// Summaries of a chat's tool calls, in the order asked. A call this chat
    /// copied from another is summarized from the chat that made it; the
    /// daemon names every call it accepts `call_<uuid>`, so an ID found there
    /// is the copied call. An ID with no invocation is left out. When the
    /// summaries reach [`MAX_TOOL_SUMMARY_BYTES`], the remaining IDs are
    /// returned unread as the second list, to be asked for again.
    pub fn tool_summaries(
        &self,
        session_id: SessionId,
        call_ids: &[String],
    ) -> Result<(Vec<ToolSummary>, Vec<String>)> {
        self.summaries_in(&self.copied_from(session_id)?, call_ids)
    }

    /// Receipts for this chat alone. A fork can display inherited calls,
    /// but cannot claim them as actions its own executor performed.
    pub fn checkpoint_tools(
        &self,
        session_id: SessionId,
        call_ids: &[String],
    ) -> Result<Vec<ToolSummary>> {
        self.summaries_in(&[session_id.to_string()], call_ids)
            .map(|(tools, _)| tools)
    }

    fn summaries_in(
        &self,
        chats: &[String],
        call_ids: &[String],
    ) -> Result<(Vec<ToolSummary>, Vec<String>)> {
        if call_ids.len() > MAX_TOOL_SUMMARY_IDS {
            return Err(StoreError::Invalid(format!(
                "tool summaries accept at most {MAX_TOOL_SUMMARY_IDS} call IDs"
            )));
        }
        let mut statement = self.connection.prepare(SUMMARY)?;
        let (mut summaries, mut more) = (Vec::new(), Vec::new());
        let mut asked = HashSet::new();
        let mut bytes = 0;
        for call_id in call_ids {
            if !asked.insert(call_id.as_str()) {
                continue;
            }
            if !more.is_empty() {
                more.push(call_id.clone());
                continue;
            }
            let mut found = None;
            for chat in chats {
                found = statement
                    .query_row(params![chat, call_id], |row| summary(row, call_id))
                    .optional()?;
                if found.is_some() {
                    break;
                }
            }
            let Some(summary) = found else {
                continue;
            };
            let summary = summary?;
            let size = serde_json::to_vec(&summary)?.len() + 1;
            if !summaries.is_empty() && bytes + size > MAX_TOOL_SUMMARY_BYTES {
                more.push(call_id.clone());
                continue;
            }
            bytes += size;
            summaries.push(summary);
        }
        Ok((summaries, more))
    }

    /// The chat, then the chats its history was copied from, nearest first.
    fn copied_from(&self, session_id: SessionId) -> Result<Vec<String>> {
        let mut source = self
            .connection
            .prepare("SELECT record ->> '$.copied_from.session_id' FROM sessions WHERE id = ?1")?;
        let mut chats = vec![session_id.to_string()];
        while chats.len() <= MAX_COPY_DEPTH {
            let Some(from) = source
                .query_row([chats.last()], |row| row.get::<_, Option<String>>(0))
                .optional()?
                .flatten()
                .filter(|from| !chats.contains(from))
            else {
                break;
            };
            chats.push(from);
        }
        Ok(chats)
    }
}

/// Facts missing from an invocation recorded before display facts are
/// derived from its other fields; a fact that cannot be derived is `None`.
fn summary(row: &Row<'_>, call_id: &str) -> rusqlite::Result<Result<ToolSummary>> {
    let id: String = row.get(0)?;
    let state: String = row.get(1)?;
    let name: Option<String> = row.get(2)?;
    let display: Option<String> = row.get(4)?;
    let patch_type: Option<String> = row.get(9)?;
    let blob_type: Option<String> = row.get(10)?;
    let patch: Option<String> = row.get(11)?;
    let Ok(tool_id) = id.parse() else {
        return Ok(Err(StoreError::Corrupt(
            "invalid tool invocation ID".into(),
        )));
    };
    let run_id: String = row.get(16)?;
    let Ok(run_id) = run_id.parse() else {
        return Ok(Err(StoreError::Corrupt("invalid run ID".into())));
    };
    let state = match state.as_str() {
        "prepared" => ToolState::Prepared,
        "started" => ToolState::Started,
        "settled" => ToolState::Settled,
        "outcome_unknown" => ToolState::OutcomeUnknown,
        _ => return Ok(Err(StoreError::Corrupt("invalid tool state".into()))),
    };
    let name = name.unwrap_or_default();
    let is_error = integer(row, 3)?.map(|value| value != 0);
    let uncertain = state == ToolState::OutcomeUnknown || integer(row, 7)? == Some(1);
    let older_lines = match display {
        Some(_) => None,
        None => older_lines(&name, row)?,
    };
    let display = display
        .filter(|text| text.len() <= MAX_TOOL_DISPLAY_BYTES)
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .map(|value| ToolDisplay::from_value(&value))
        .unwrap_or_default();
    let wall_ms = real(row, 6)?
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .map(|seconds| (seconds * 1000.0).round() as u64);
    // Before writes saved patches, a creation still saved every added line
    // in the call. An overwrite has no previous text to compare against.
    let created_preview = name == "write"
        && display.created == Some(true)
        && patch_type.is_none()
        && blob_type.is_none()
        && text(row, 21)? == Some("text");
    Ok(Ok(ToolSummary {
        call_id: call_id.to_owned(),
        tool_id,
        run_id: Some(run_id),
        state,
        is_error,
        uncertain,
        // A command Quip stopped at its timeout or output limit exits by
        // Quip's signal, not on its own, so it has no exit to report.
        exit_code: if integer(row, 17)? == Some(1) || integer(row, 18)? == Some(1) {
            None
        } else {
            integer(row, 5)?.and_then(|code| i32::try_from(code).ok())
        },
        wall_ms,
        lines: display.lines.or(older_lines),
        diff: display
            .diff()
            .or_else(|| patch.as_deref().map(DiffStat::of_patch)),
        created: display.created,
        has_patch: matches!(name.as_str(), "edit" | "write")
            && state == ToolState::Settled
            && is_error == Some(false)
            && !uncertain
            && (created_preview
                || patch_type.as_deref() == Some("text")
                || (blob_type.as_deref() == Some("object")
                    && (name == "edit" || display.diff().is_some()))),
        // A command that detached into a background job is still running:
        // its result is provisional, and its exit arrives later as mail.
        job: (name == "bash" && text(row, 19)? == Some("detached"))
            .then(|| text(row, 20))
            .transpose()?
            .flatten()
            .and_then(|job| job.parse().ok()),
        name,
    }))
}

/// [`ToolDisplay::lines`] of a native tool's result recorded without display
/// facts, from a field that counted the same lines. `display_complete_lines`
/// counts the lines of the text the model was shown, notices included: what a
/// read by lines counts, and all of a command's output only when none was cut.
/// Searches counted their results in `matches` and `entries`. Other tools
/// recorded no count with this meaning.
fn older_lines(name: &str, row: &Row<'_>) -> rusqlite::Result<Option<u64>> {
    let count = |index| -> rusqlite::Result<Option<u64>> {
        Ok(integer(row, index)?.and_then(|count| u64::try_from(count).ok()))
    };
    let truncated = match row.get_ref(12)? {
        ValueRef::Text(b"true") => Some(true),
        ValueRef::Text(b"false") => Some(false),
        _ => None,
    };
    Ok(match name {
        // The lines the model received; a cut display ends at its last
        // complete line. `lines_read` marks a read by lines, not bytes.
        "read" => match (count(13)?, truncated) {
            (Some(_), Some(true)) => count(8)?,
            (Some(read), Some(false)) => Some(read),
            _ => None,
        },
        "bash" if truncated == Some(false) => count(8)?,
        "grep" | "find" => count(14)?,
        "ls" => count(15)?,
        _ => None,
    })
}

/// A JSON integer (or boolean) field; any other type is treated as absent.
fn integer(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<i64>> {
    Ok(match row.get_ref(index)? {
        ValueRef::Integer(value) => Some(value),
        _ => None,
    })
}

/// A JSON string field; any other type is treated as absent.
fn text<'a>(row: &'a Row<'_>, index: usize) -> rusqlite::Result<Option<&'a str>> {
    Ok(match row.get_ref(index)? {
        ValueRef::Text(text) => std::str::from_utf8(text).ok(),
        _ => None,
    })
}

fn real(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<f64>> {
    Ok(match row.get_ref(index)? {
        ValueRef::Integer(value) => Some(value as f64),
        ValueRef::Real(value) => Some(value),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_lookup_searches_the_session_call_index_without_sorting() {
        let store = Store::in_memory().unwrap();
        let plan = store
            .connection
            .prepare(&format!("EXPLAIN QUERY PLAN {SUMMARY}"))
            .unwrap()
            .query_map(params!["", ""], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|step| step.contains("USING INDEX tools_session_call")),
            "{plan:?}"
        );
        assert!(
            plan.iter().all(|step| !step.contains("TEMP B-TREE")),
            "{plan:?}"
        );
    }
}
