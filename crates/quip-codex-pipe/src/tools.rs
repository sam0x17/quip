//! Quip's tools as one `quip` dynamic-tool namespace, under Codex 0.175.0's
//! naming rules (CP §4.2, §16; `validate_dynamic_tools` in Codex's
//! `app-server/src/request_processors/thread_processor.rs`).
//!
//! Every Quip tool name already fits Codex's character set and length, but
//! Codex reserves `mcp` and the `mcp__` prefix, which Quip's MCP and browser
//! tools carry (`mcp__<server>__<tool>`). On the pipe those names travel as
//! `mcp-<server>__<tool>` instead: [`encode_name`] maps them and
//! [`decode_name`] maps the model's calls back. Quip refuses a native name
//! that already starts with `mcp-`, so the mapping can't collide.

use std::borrow::Cow;
use std::collections::HashSet;

use serde::{Serialize, Serializer, ser::SerializeMap, ser::SerializeSeq};
use serde_json::Value;

/// The namespace Quip's tools live in.
pub const NAMESPACE: &str = "quip";

/// The namespace's description.
pub const NAMESPACE_DESCRIPTION: &str = "Quip tools";

/// Codex's longest dynamic tool name.
pub const MAX_NAME_CHARS: usize = 128;

const RESERVED_PREFIX: &str = "mcp__";
const PIPE_PREFIX: &str = "mcp-";

/// Responses namespaces Codex reserves.
const RESERVED_NAMESPACES: &[&str] = &[
    "api_tool",
    "browser",
    "computer",
    "container",
    "file_search",
    "functions",
    "image_gen",
    "multi_tool_use",
    "python",
    "python_user_visible",
    "submodel_delegator",
    "terminal",
    "tool_search",
    "web",
];

/// One function tool, with Quip's name.
#[derive(Clone, Debug, PartialEq)]
pub struct DynamicTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ToolNameError {
    #[error("a tool has an empty name")]
    Empty,
    #[error("tool name {0:?} has characters outside [A-Za-z0-9_-]")]
    Characters(String),
    #[error("tool name {0:?} is longer than Codex's {MAX_NAME_CHARS} characters")]
    TooLong(String),
    #[error("tool name {0:?} is reserved by Codex")]
    Reserved(String),
    #[error("tool name {0:?} appears twice")]
    Duplicate(String),
    #[error("tool name {0:?} would read as an MCP tool on the Codex pipe")]
    Unrepresentable(String),
    #[error("tool {0:?} has an input schema Codex can't use")]
    Schema(String),
}

/// A Quip tool name as the pipe sends it.
pub fn encode_name(name: &str) -> Result<Cow<'_, str>, ToolNameError> {
    if name.starts_with(PIPE_PREFIX) {
        return Err(ToolNameError::Unrepresentable(name.to_owned()));
    }
    let encoded = match name.strip_prefix(RESERVED_PREFIX) {
        Some(rest) => Cow::Owned(format!("{PIPE_PREFIX}{rest}")),
        None => Cow::Borrowed(name),
    };
    check_name(&encoded).map_err(|error| match error {
        // Report the name Quip knows.
        ToolNameError::Characters(_) => ToolNameError::Characters(name.to_owned()),
        ToolNameError::TooLong(_) => ToolNameError::TooLong(name.to_owned()),
        ToolNameError::Reserved(_) => ToolNameError::Reserved(name.to_owned()),
        other => other,
    })?;
    Ok(encoded)
}

/// The Quip name of a tool the model called on the pipe.
pub fn decode_name(name: &str) -> Cow<'_, str> {
    match name.strip_prefix(PIPE_PREFIX) {
        Some(rest) => Cow::Owned(format!("{RESERVED_PREFIX}{rest}")),
        None => Cow::Borrowed(name),
    }
}

/// Codex's rule for one function name.
fn check_name(name: &str) -> Result<(), ToolNameError> {
    if name.is_empty() {
        return Err(ToolNameError::Empty);
    }
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(ToolNameError::Characters(name.to_owned()));
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(ToolNameError::TooLong(name.to_owned()));
    }
    if name == "mcp" || name.starts_with(RESERVED_PREFIX) {
        return Err(ToolNameError::Reserved(name.to_owned()));
    }
    Ok(())
}

/// The `quip` namespace: Quip's tools with their pipe names, checked as
/// Codex checks them, in Quip's order.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolNamespace {
    tools: Vec<DynamicTool>,
}

impl ToolNamespace {
    /// Encodes each name and applies Codex's rules: names, duplicates, and an
    /// input schema that is an object whose type isn't `null`.
    pub fn new(tools: impl IntoIterator<Item = DynamicTool>) -> Result<Self, ToolNameError> {
        let mut seen = HashSet::new();
        let mut encoded = Vec::new();
        for tool in tools {
            let name = encode_name(&tool.name)?.into_owned();
            if !seen.insert(name.clone()) {
                return Err(ToolNameError::Duplicate(tool.name));
            }
            let schema_ok = tool
                .input_schema
                .as_object()
                .is_some_and(|schema| schema.get("type") != Some(&Value::from("null")));
            if !schema_ok {
                return Err(ToolNameError::Schema(tool.name));
            }
            encoded.push(DynamicTool { name, ..tool });
        }
        debug_assert!(!RESERVED_NAMESPACES.contains(&NAMESPACE));
        Ok(Self { tools: encoded })
    }

    /// The tools, with their pipe names.
    pub fn tools(&self) -> &[DynamicTool] {
        &self.tools
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
}

/// `dynamicTools`: one namespace holding every tool, or an empty list when
/// there are none, since Codex refuses an empty namespace.
impl Serialize for ToolNamespace {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        struct Function<'a>(&'a DynamicTool);
        impl Serialize for Function<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut map = serializer.serialize_map(Some(4))?;
                map.serialize_entry("type", "function")?;
                map.serialize_entry("name", &self.0.name)?;
                map.serialize_entry("description", &self.0.description)?;
                map.serialize_entry("inputSchema", &self.0.input_schema)?;
                map.end()
            }
        }
        struct Namespace<'a>(&'a [DynamicTool]);
        impl Serialize for Namespace<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut map = serializer.serialize_map(Some(4))?;
                map.serialize_entry("type", "namespace")?;
                map.serialize_entry("name", NAMESPACE)?;
                map.serialize_entry("description", NAMESPACE_DESCRIPTION)?;
                let tools: Vec<_> = self.0.iter().map(Function).collect();
                map.serialize_entry("tools", &tools)?;
                map.end()
            }
        }
        let mut seq = serializer.serialize_seq(Some(usize::from(!self.tools.is_empty())))?;
        if !self.tools.is_empty() {
            seq.serialize_element(&Namespace(&self.tools))?;
        }
        seq.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str) -> DynamicTool {
        DynamicTool {
            name: name.into(),
            description: format!("The {name} tool."),
            input_schema: serde_json::json!({"type": "object", "properties": {}}),
        }
    }

    #[test]
    fn mcp_names_cross_the_reserved_prefix_and_back() {
        for name in ["mcp__lightpanda__goto", "mcp___srv__t", "mcp__a-b__c_d"] {
            let encoded = encode_name(name).unwrap();
            assert!(encoded.starts_with("mcp-"), "{encoded}");
            assert!(check_name(&encoded).is_ok(), "{encoded}");
            assert_eq!(decode_name(&encoded), name);
        }
        for name in ["bash", "read", "agent_spawn", "mcp_x", "mcpserver"] {
            assert_eq!(encode_name(name).unwrap(), name);
            assert_eq!(decode_name(name), name);
        }
        assert_eq!(
            encode_name("mcp-x"),
            Err(ToolNameError::Unrepresentable("mcp-x".into()))
        );
        assert_eq!(
            encode_name("mcp"),
            Err(ToolNameError::Reserved("mcp".into()))
        );
        assert_eq!(encode_name(""), Err(ToolNameError::Empty));
        assert_eq!(
            encode_name("a.b"),
            Err(ToolNameError::Characters("a.b".into()))
        );
        let long = "x".repeat(MAX_NAME_CHARS + 1);
        assert_eq!(
            encode_name(&long),
            Err(ToolNameError::TooLong(long.clone()))
        );
        assert!(encode_name(&long[1..]).is_ok());
    }

    #[test]
    fn the_namespace_refuses_what_codex_refuses() {
        assert_eq!(
            ToolNamespace::new([tool("read"), tool("read")]),
            Err(ToolNameError::Duplicate("read".into()))
        );
        let mut null = tool("n");
        null.input_schema = serde_json::json!({"type": "null"});
        assert_eq!(
            ToolNamespace::new([null]),
            Err(ToolNameError::Schema("n".into()))
        );
        let mut not_object = tool("s");
        not_object.input_schema = serde_json::json!(true);
        assert!(ToolNamespace::new([not_object]).is_err());
        assert!(!RESERVED_NAMESPACES.contains(&NAMESPACE));
        assert!(NAMESPACE_DESCRIPTION.chars().count() <= 1024);
    }

    #[test]
    fn dynamic_tools_are_one_namespace_or_none() {
        let namespace = ToolNamespace::new([tool("read"), tool("mcp__docs__search")]).unwrap();
        assert_eq!(
            serde_json::to_value(&namespace).unwrap(),
            serde_json::json!([{
                "type": "namespace",
                "name": "quip",
                "description": "Quip tools",
                "tools": [
                    {"type": "function", "name": "read", "description": "The read tool.",
                     "inputSchema": {"type": "object", "properties": {}}},
                    {"type": "function", "name": "mcp-docs__search",
                     "description": "The mcp__docs__search tool.",
                     "inputSchema": {"type": "object", "properties": {}}},
                ],
            }])
        );
        let empty = ToolNamespace::new([]).unwrap();
        assert_eq!(serde_json::to_value(&empty).unwrap(), serde_json::json!([]));
    }
}
