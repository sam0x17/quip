//! Tools as the hosted APIs take them.
//!
//! The Messages API refuses `oneOf`, `anyOf` and `allOf` at the top level of
//! a tool's `input_schema` with a 400 ("input_schema does not support oneOf,
//! allOf, or anyOf at the top level"), and Quip's own `read` and
//! `agent_wait` tools, the child's `git_worktree` and any MCP or extension
//! tool may have one. The Responses API's function tools take the same JSON
//! Schema subset, so a direct Responses request folds them too rather than
//! count on a backend accepting them. [`api_tool`] removes them, as Claude
//! Code 2.1.341 does for an MCP tool:
//!
//! - `oneOf` and `anyOf` go into the description as one sentence naming each
//!   alternative's required parameters, in Claude Code's words for `oneOf`
//!   ("Input constraint: Provide parameters for exactly one of: (path) or
//!   (blob)."), and a property only an alternative defines joins the
//!   top-level `properties`, as `anyOf` of the alternatives' definitions
//!   when they differ; a property every alternative requires stays required,
//!   and `additionalProperties: false` is kept when every alternative says
//!   so.
//! - `allOf` merges its schemas' properties and required lists into the
//!   top level.
//!
//! Nested combinators are left alone. The Messages API, the claude-session
//! transport and the direct Responses API use it. The claude-session
//! transport lists the same definitions to Claude Code (CT §7), which then
//! has nothing to rewrite, so its request and the audit's expectation agree.
//! The Codex pipe does not: Codex wraps each tool unchanged in its `quip`
//! namespace, which its backend accepted live with the combinator, and the
//! pipe's audit compares Codex's record with the definitions as sent. Quip
//! still validates a call's arguments against the original schema.

use quip_types::ToolDefinition;
use serde_json::{Map, Value, json};

/// The combinators the APIs refuse at the top level of a tool's schema.
pub const TOP_LEVEL_COMBINATORS: [&str; 3] = ["oneOf", "anyOf", "allOf"];

/// `tool` as the Messages and Responses APIs take it: unchanged unless its
/// schema has a top-level `oneOf`, `anyOf` or `allOf`.
pub fn api_tool(tool: &ToolDefinition) -> ToolDefinition {
    let Some(schema) = tool.parameters.as_object() else {
        return tool.clone();
    };
    if !TOP_LEVEL_COMBINATORS
        .iter()
        .any(|key| schema.contains_key(*key))
    {
        return tool.clone();
    }
    let mut schema = schema.clone();
    let mut constraints = Vec::new();
    if let Some(Value::Array(parts)) = schema.remove("allOf") {
        for part in parts.iter().filter_map(Value::as_object) {
            merge_all(&mut schema, part);
        }
    }
    for (key, words) in [("oneOf", "exactly one of"), ("anyOf", "at least one of")] {
        if let Some(Value::Array(alternatives)) = schema.remove(key) {
            let alternatives: Vec<&Map<String, Value>> =
                alternatives.iter().filter_map(Value::as_object).collect();
            merge_alternatives(&mut schema, &alternatives);
            let labels: Vec<String> = alternatives
                .iter()
                .filter_map(|alternative| label(&tool.name, alternative))
                .collect();
            if !labels.is_empty() {
                constraints.push(format!(
                    "Input constraint: Provide parameters for {words}: {}.",
                    labels.join(" or ")
                ));
            }
        }
    }
    let description = if constraints.is_empty() {
        tool.description.clone()
    } else if tool.description.is_empty() {
        constraints.join("\n\n")
    } else {
        format!("{}\n\n{}", constraints.join("\n\n"), tool.description)
    };
    ToolDefinition {
        name: tool.name.clone(),
        description,
        parameters: Value::Object(schema),
    }
}

/// `(a, b)`: the alternative's required parameters, else its properties.
fn label(tool: &str, alternative: &Map<String, Value>) -> Option<String> {
    let names: Vec<&str> = match alternative.get("required").and_then(Value::as_array) {
        Some(required) if !required.is_empty() => {
            required.iter().filter_map(Value::as_str).collect()
        }
        _ => alternative
            .get("properties")
            .and_then(Value::as_object)
            .map(|properties| properties.keys().map(String::as_str).collect())
            .unwrap_or_default(),
    };
    // A timeout is required for a timer and optional for both other
    // waits. The keys alone would rule out a child or answer timeout.
    if tool == "agent_wait"
        && let Some(kind) = alternative
            .get("properties")
            .and_then(|properties| properties["kind"]["const"].as_str())
    {
        return Some(format!("(kind={kind}, {})", names.join(", ")));
    }
    (!names.is_empty()).then(|| format!("({})", names.join(", ")))
}

/// Adds the properties only alternatives define, keeps required what every
/// alternative requires, and `additionalProperties: false` when every
/// alternative says so.
fn merge_alternatives(schema: &mut Map<String, Value>, alternatives: &[&Map<String, Value>]) {
    if alternatives.is_empty() {
        return;
    }
    let mut added: Vec<(String, Vec<Value>)> = Vec::new();
    let top = schema
        .get("properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for alternative in alternatives {
        let Some(properties) = alternative.get("properties").and_then(Value::as_object) else {
            continue;
        };
        for (name, definition) in properties {
            if top.contains_key(name) {
                continue;
            }
            match added.iter_mut().find(|(known, _)| known == name) {
                Some((_, definitions)) => {
                    if !definitions.contains(definition) {
                        definitions.push(definition.clone());
                    }
                }
                None => added.push((name.clone(), vec![definition.clone()])),
            }
        }
    }
    if !added.is_empty() {
        let properties = schema
            .entry("properties")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(properties) = properties.as_object_mut() {
            for (name, mut definitions) in added {
                let definition = if definitions.len() == 1 {
                    definitions.remove(0)
                } else {
                    json!({ "anyOf": definitions })
                };
                properties.insert(name, definition);
            }
        }
    }
    let required_by = |alternative: &Map<String, Value>, name: &str| {
        alternative
            .get("required")
            .and_then(Value::as_array)
            .is_some_and(|required| required.iter().any(|item| item.as_str() == Some(name)))
    };
    let common: Vec<String> = alternatives[0]
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|name| alternatives.iter().all(|alt| required_by(alt, name)))
        .map(str::to_owned)
        .collect();
    add_required(schema, common);
    if !schema.contains_key("additionalProperties")
        && alternatives
            .iter()
            .all(|alternative| alternative.get("additionalProperties") == Some(&Value::Bool(false)))
    {
        schema.insert("additionalProperties".into(), Value::Bool(false));
    }
}

/// Merges one `allOf` schema: its properties where the top level has none
/// of that name, and its required list.
fn merge_all(schema: &mut Map<String, Value>, part: &Map<String, Value>) {
    if let Some(properties) = part.get("properties").and_then(Value::as_object) {
        let top = schema
            .entry("properties")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(top) = top.as_object_mut() {
            for (name, definition) in properties {
                top.entry(name.clone())
                    .or_insert_with(|| definition.clone());
            }
        }
    }
    let required = part
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    add_required(schema, required);
}

fn add_required(schema: &mut Map<String, Value>, names: Vec<String>) {
    if names.is_empty() {
        return;
    }
    let required = schema
        .entry("required")
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Some(required) = required.as_array_mut() {
        for name in names {
            if !required.iter().any(|item| item.as_str() == Some(&name)) {
                required.push(Value::String(name));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(parameters: Value) -> ToolDefinition {
        ToolDefinition {
            name: "read".into(),
            description: "Read a file.".into(),
            parameters,
        }
    }

    /// Quip's `read` comes out as Claude Code 2.1.341 sends it: the same
    /// schema without `oneOf`, and the constraint in its words.
    #[test]
    fn a_top_level_one_of_becomes_claude_codes_sentence() {
        let mut parameters = json!({"type": "object", "properties": {
            "path": {"type": "string"},
            "blob": {"type": "object", "oneOf": [{"required": ["sha256"]}]}},
            "required": [], "additionalProperties": false});
        let plain = parameters.clone();
        parameters["oneOf"] = json!([
            {"required": ["path"], "not": {"required": ["blob"]}},
            {"required": ["blob"], "not": {"required": ["path"]}}]);
        let sent = api_tool(&tool(parameters));
        assert_eq!(sent.parameters, plain, "nested oneOf stays");
        assert_eq!(
            sent.description,
            "Input constraint: Provide parameters for exactly one of: (path) or (blob).\n\n\
             Read a file."
        );
        assert_eq!(sent.name, "read");
    }

    /// The child's `git_worktree`: alternatives that are whole objects give
    /// their properties to the top level, a differing definition as
    /// `anyOf`, and what both require stays required.
    #[test]
    fn alternatives_with_properties_join_the_top_level() {
        let sent = api_tool(&tool(json!({"type": "object", "oneOf": [
            {"type": "object", "properties": {"operation": {"const": "create"},
                "directory": {"type": "string"}},
             "required": ["operation", "directory"], "additionalProperties": false},
            {"type": "object", "properties": {"operation": {"const": "remove"},
                "worktree": {"type": "string"}},
             "required": ["worktree", "operation"], "additionalProperties": false}]})));
        assert_eq!(
            sent.parameters,
            json!({"type": "object", "properties": {
                "operation": {"anyOf": [{"const": "create"}, {"const": "remove"}]},
                "directory": {"type": "string"}, "worktree": {"type": "string"}},
                "required": ["operation"], "additionalProperties": false})
        );
        assert!(sent.description.starts_with(
            "Input constraint: Provide parameters for exactly one of: \
             (operation, directory) or (worktree, operation).\n\n"
        ));
    }

    #[test]
    fn any_of_and_all_of_are_folded_in() {
        let sent = api_tool(&tool(json!({"type": "object",
            "properties": {"a": {"type": "string"}, "b": {"type": "string"}},
            "anyOf": [{"required": ["a"]}, {"required": ["b"]}],
            "allOf": [{"properties": {"c": {"type": "integer"}}, "required": ["c"]}]})));
        assert_eq!(
            sent.parameters,
            json!({"type": "object", "properties": {"a": {"type": "string"},
                "b": {"type": "string"}, "c": {"type": "integer"}}, "required": ["c"]})
        );
        assert_eq!(
            sent.description,
            "Input constraint: Provide parameters for at least one of: (a) or (b).\n\nRead a file."
        );
        for key in TOP_LEVEL_COMBINATORS {
            assert!(sent.parameters.get(key).is_none(), "{key}");
        }
    }

    #[test]
    fn a_schema_without_top_level_combinators_is_unchanged() {
        let original = tool(json!({"type": "object", "properties": {
            "x": {"anyOf": [{"type": "string"}, {"type": "null"}]}}}));
        assert_eq!(api_tool(&original), original);
        let odd = tool(json!(true));
        assert_eq!(api_tool(&odd), odd);
    }
}
