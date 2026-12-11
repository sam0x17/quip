//! Facts for drawing a tool call without its arguments or output. Native
//! tools record them and the journal summarizes them for clients.

use crate::{JobId, RunId, ToolInvocationId, ToolState};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The most call IDs one `GetToolSummaries` request may name.
pub const MAX_TOOL_SUMMARY_IDS: usize = 256;
/// Summaries past this serialized size are returned in `more` instead.
pub const MAX_TOOL_SUMMARY_BYTES: usize = 64 * 1024;
/// A larger `display` object is dropped when structured content moves to a blob.
pub const MAX_TOOL_DISPLAY_BYTES: usize = 512;
/// The most patch bytes one `GetToolPatch` request may ask for.
pub const MAX_TOOL_PATCH_BYTES: u32 = 1024 * 1024;

/// Facts a native tool records under `structured_content.display`. Each is
/// counted over the whole result, not over the part shown to the model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDisplay {
    /// Lines of output (`bash`), written (`write`) or read (`read`); result
    /// rows for searches: `grep` and `find` matches, `ls` entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<u64>,
    /// Lines an `edit` added.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<u32>,
    /// Lines an `edit` removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed: Option<u32>,
    /// Hunks in an `edit`'s patch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hunks: Option<u32>,
    /// Whether a `write` created its file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<bool>,
    /// Lines in an `edit`'s file after the edit, counted as [`str::lines`]
    /// counts them. With [`ToolDisplay::final_newline`] and the added and
    /// removed lines, a client numbers the patch as Pi numbers its diff and
    /// knows whether lines follow the last hunk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_lines: Option<u64>,
    /// Whether an `edit`'s file ends with a line break after the edit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_newline: Option<bool>,
}

impl ToolDisplay {
    /// Read the facts one by one, so a malformed field loses only itself.
    pub fn from_value(value: &Value) -> Self {
        let count = |key: &str| value.get(key).and_then(Value::as_u64);
        let small = |key: &str| count(key).and_then(|count| u32::try_from(count).ok());
        Self {
            lines: count("lines"),
            added: small("added"),
            removed: small("removed"),
            hunks: small("hunks"),
            created: value.get("created").and_then(Value::as_bool),
            file_lines: count("file_lines"),
            final_newline: value.get("final_newline").and_then(Value::as_bool),
        }
    }

    /// The diff statistic, when all three edit counts are present.
    pub fn diff(&self) -> Option<DiffStat> {
        Some(DiffStat {
            added: self.added?,
            removed: self.removed?,
            hunks: self.hunks?,
        })
    }
}

/// Added and removed lines and hunks of a unified diff.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffStat {
    pub added: u32,
    pub removed: u32,
    pub hunks: u32,
}

impl DiffStat {
    /// Count a complete single-file unified diff.
    pub fn of_patch(patch: &str) -> Self {
        let mut counter = DiffCounter::default();
        counter.push(patch.as_bytes());
        counter.stat()
    }
}

/// Counts a single-file unified diff as it is written, in pieces of any size.
/// File headers before the first `@@` line are not counted.
#[derive(Clone, Debug)]
pub struct DiffCounter {
    stat: DiffStat,
    line_start: bool,
    in_hunks: bool,
}

impl Default for DiffCounter {
    fn default() -> Self {
        Self {
            stat: DiffStat::default(),
            line_start: true,
            in_hunks: false,
        }
    }
}

impl DiffCounter {
    pub fn push(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if self.line_start {
                self.line_start = false;
                let count = match byte {
                    b'@' => {
                        self.in_hunks = true;
                        &mut self.stat.hunks
                    }
                    b'+' if self.in_hunks => &mut self.stat.added,
                    b'-' if self.in_hunks => &mut self.stat.removed,
                    _ => continue,
                };
                *count = count.saturating_add(1);
            }
            self.line_start = byte == b'\n';
        }
    }

    pub fn stat(&self) -> DiffStat {
        self.stat
    }
}

/// What a client needs to draw one tool call, without its arguments or output.
/// A fact the journal does not have is `None`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSummary {
    pub call_id: String,
    pub tool_id: ToolInvocationId,
    /// The run that made the call, which settling an unknown outcome names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    pub name: String,
    pub state: ToolState,
    /// Absent until the call has an outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    /// The state is `OutcomeUnknown`, or the outcome reports `outcome_unknown`.
    #[serde(default)]
    pub uncertain: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Wall time of a shell command, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_ms: Option<u64>,
    /// [`ToolDisplay::lines`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<DiffStat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<bool>,
    /// The journal keeps this edit's patch, inline or in a blob.
    #[serde(default)]
    pub has_patch: bool,
    /// The background job a `bash` call's command moved into while it was
    /// still running. The call's result is then provisional, with no exit
    /// code, and the command's exit reaches the chat later as mail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<JobId>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn diff_counts_ignore_file_headers_and_survive_any_split() {
        let patch = "--- a/x\n+++ b/x\n@@ -1,3 +1,3 @@\n keep\n-old\n+new\n+++plus line\n@@ -9 +9,0 @@\n---minus line\n\\ No newline at end of file\n";
        let expected = DiffStat {
            added: 2,
            removed: 2,
            hunks: 2,
        };
        assert_eq!(DiffStat::of_patch(patch), expected);
        for size in 1..patch.len() {
            let mut counter = DiffCounter::default();
            for piece in patch.as_bytes().chunks(size) {
                counter.push(piece);
            }
            assert_eq!(counter.stat(), expected, "pieces of {size} bytes");
        }
        assert_eq!(DiffStat::of_patch(""), DiffStat::default());
    }

    #[test]
    fn display_facts_are_read_field_by_field() {
        let display = ToolDisplay::from_value(
            &json!({"lines": 61, "added": 6, "removed": "4", "hunks": 2, "created": true}),
        );
        assert_eq!(display.lines, Some(61));
        assert_eq!(display.removed, None);
        assert_eq!(display.diff(), None);
        assert_eq!(display.created, Some(true));
        let edit = ToolDisplay::from_value(
            &json!({"added": 6, "removed": 4, "hunks": 2, "file_lines": 61, "final_newline": false}),
        );
        assert_eq!(edit.file_lines, Some(61));
        assert_eq!(edit.final_newline, Some(false));
        assert_eq!(
            edit.diff(),
            Some(DiffStat {
                added: 6,
                removed: 4,
                hunks: 2
            })
        );
        assert_eq!(
            ToolDisplay::from_value(&json!({"added": u64::MAX})).added,
            None
        );
        assert_eq!(
            ToolDisplay::from_value(&json!(null)),
            ToolDisplay::default()
        );
    }

    #[test]
    fn summaries_leave_out_facts_they_do_not_have() {
        let summary = ToolSummary {
            call_id: "call".into(),
            tool_id: ToolInvocationId::new(),
            run_id: None,
            name: "read".into(),
            state: ToolState::Started,
            is_error: None,
            uncertain: false,
            exit_code: None,
            wall_ms: None,
            lines: None,
            diff: None,
            created: None,
            has_patch: false,
            job: None,
        };
        let encoded = serde_json::to_value(&summary).unwrap();
        assert_eq!(
            encoded.as_object().unwrap().keys().collect::<Vec<_>>(),
            [
                "call_id",
                "tool_id",
                "name",
                "state",
                "uncertain",
                "has_patch"
            ]
        );
        assert_eq!(
            serde_json::from_value::<ToolSummary>(encoded).unwrap(),
            summary
        );
    }
}
