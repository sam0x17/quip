//! The system state every synthetic session starts with.

use quip_types::{SystemPatch, ToolDefinition};
use serde_json::json;

const BASE_PROMPT: &str = "You are a coding agent working in the user's project directory. \
Read files before you change them, keep edits small and exact, and run the project's tests \
after a change. Use the tools for every file and shell operation; never invent their output. \
Report what you changed and what you could not finish.\n\n\
Tool results are bounded. Long outputs keep their full bytes in a blob that `read` can open by \
reference. Paths are relative to the working directory unless they are absolute.\n\n\
When a request is ambiguous, state the assumption you made. When a command fails, read its \
output before trying again, and do not repeat a failing command unchanged.";

/// A synthetic copy of the native tool list: the same names and parameter
/// shapes, with fixed descriptions, so a change to Quip's own tool text does
/// not change generated fixtures.
fn tools() -> Vec<ToolDefinition> {
    let object = |properties: serde_json::Value, required: &[&str]| {
        json!({"type": "object", "properties": properties, "required": required,
               "additionalProperties": false})
    };
    let tool = |name: &str, description: &str, parameters| ToolDefinition {
        name: name.into(),
        description: description.into(),
        parameters,
    };
    vec![
        tool(
            "read",
            "Read a file. Offset is a 1-based line number.",
            object(
                json!({"path": {"type": "string"}, "offset": {"type": "integer", "minimum": 1},
                       "limit": {"type": "integer", "minimum": 1}}),
                &["path"],
            ),
        ),
        tool(
            "write",
            "Write UTF-8 text to a file.",
            object(
                json!({"path": {"type": "string"}, "content": {"type": "string"}}),
                &["path", "content"],
            ),
        ),
        tool(
            "edit",
            "Apply exact replacements to a file.",
            object(
                json!({"path": {"type": "string"}, "edits": {"type": "array", "minItems": 1,
                       "items": {"type": "object", "properties": {"oldText": {"type": "string"},
                       "newText": {"type": "string"}}, "required": ["oldText", "newText"]}}}),
                &["path", "edits"],
            ),
        ),
        tool(
            "bash",
            "Run a shell command. Timeout is in seconds.",
            object(
                json!({"command": {"type": "string"},
                       "timeout": {"type": "number", "exclusiveMinimum": 0}}),
                &["command"],
            ),
        ),
        tool(
            "grep",
            "Search file contents.",
            object(
                json!({"pattern": {"type": "string"}, "path": {"type": "string"}}),
                &["pattern"],
            ),
        ),
        tool(
            "find",
            "Find files by glob.",
            object(
                json!({"pattern": {"type": "string"}, "path": {"type": "string"}}),
                &["pattern"],
            ),
        ),
        tool(
            "ls",
            "List directory entries.",
            object(json!({"path": {"type": "string"}}), &[]),
        ),
    ]
}

/// The first node of every generated session, and the system checkpoint of
/// every generated compaction.
pub fn initial_patch() -> SystemPatch {
    SystemPatch {
        sections: vec![(
            "permissions".into(),
            Some("Full permission: file edits and shell commands run without asking.".into()),
        )],
        text: Some(BASE_PROMPT.into()),
        tools_added: tools(),
        tools_removed: Vec::new(),
    }
}
