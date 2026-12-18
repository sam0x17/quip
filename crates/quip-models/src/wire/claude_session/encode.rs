//! A request as one step's files and stdin (CT §4, §6, §7): the session
//! file, Quip's system prompt, the tools the step's MCP server lists and the
//! final user message for stdin.
//!
//! The messages are the direct path's projection
//! ([`crate::wire::anthropic::request::build`], EP §5.2.1) under the
//! `ClaudeSession` profile (CT §6), each rule doing Claude Code's own
//! normalization first so that the file holds exactly the messages Claude
//! Code sends:
//!
//! - same-role messages merged, empty text dropped, a whitespace-only user
//!   message written as `(no content)`, an assistant turn without text or a
//!   tool call dropped, tool results leading their message, call ids and
//!   history tool names the API would refuse replaced by stable hashes, and
//!   every message a block list (§6.1);
//! - Anthropic seals replayed only when bound to this transport's endpoint
//!   key **and** the request model (§6.2): any other is left out, counted
//!   in [`SealDrops`], before the build, so the turn it leaves with only
//!   thinking is dropped and its neighbours merged;
//! - a final user message with a top-level image stays in the file, and the
//!   step resumes at it with only an empty text block on stdin (§6.4):
//!   Claude Code 2.1.341 stores a typed image and adds a text block naming
//!   its path, and re-encodes a large one, but sends images in the file as
//!   they are; images in tool results go on stdin unchanged;
//! - the slash escape on stdin only (§6.5): when the final message's last
//!   text block starts with `/`, an empty text block follows it, which
//!   Claude Code removes;
//! - each number of a tool call's input as JavaScript holds it
//!   ([`super::audit::js_normalized`]): Claude Code reads the file with
//!   `JSON.parse`, so it would send an integer beyond ±2^53 rounded
//!   anyway, and the file says so.
//!
//! Each message becomes one session entry, every assistant entry stamped
//! with the request model (§6.1), and the calibrated context lines open the
//! session (§4.3). [`Encoded::request_messages`] is what Claude Code sends
//! from the file: the audit and calibration compare against it.

use super::context::lines_text;
use crate::{
    AssistantPart, CompletionRequest, ErrorKind, ModelError, RequestMessage, Result, StreamLimits,
    external::http::EndpointKey,
    wire::anthropic::{
        memory::SealMemory,
        model::{Thinking, ThinkingDisplay},
        request::{RequestPlan, build},
    },
};
use quip_external_session::claude::write::{
    AssistantBlock, AttachmentLine, Entry, Entrypoint, ImageMediaType, LineIds, RenderedSession,
    SessionHeader, SingleText, StopReason, ToolResultContent, UserBlock, render,
};
use quip_types::{SealFamily, SealKind, ToolDefinition};
use serde_json::{Value, json};
use std::{fmt, path::Path};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

/// stdin's content when the final user message stays in the file: Claude
/// Code drops the empty block and sends the file's message (CT §6.4).
pub const EMPTY_STDIN: &str = r#"[{"type":"text","text":""}]"#;

/// What a step's encoding needs beyond the request.
#[derive(Clone, Debug)]
pub struct SessionPlan<'a> {
    /// The exact wire model id, stamped on every assistant entry; seals of
    /// another model are left out.
    pub model: &'a str,
    /// Seals bound to this key are replayed; all others are left out.
    pub endpoint: &'a EndpointKey,
    /// The neutral working directory's real path, recorded on every line.
    pub cwd: &'a Path,
    /// The Claude Code version the lines record, the calibrated one.
    pub version: Option<&'a str>,
    /// The calibrated context lines that open the session (CT §4.3).
    pub pinned: &'a [AttachmentLine],
    /// Whether the model takes images.
    pub images: bool,
    /// The chat's rejected seals, never replayed.
    pub seals: Option<&'a SealMemory>,
    pub limits: &'a StreamLimits,
    /// Milliseconds after the Unix epoch; line `n` is stamped this plus `n`.
    pub started_at_ms: i64,
}

/// Anthropic seals the profile left out (CT §6.2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SealDrops {
    /// Bound to this endpoint key but another model.
    pub other_model: usize,
    /// Bound to another endpoint key: the direct path's, or another config
    /// dir's or profile's.
    pub other_endpoint: usize,
}

/// One step's inputs. Its `Debug` gives sizes and counts, never the
/// conversation or the system prompt.
#[derive(Clone)]
pub struct Encoded {
    /// The session file, whose last entry is the final user message.
    pub session: RenderedSession,
    /// Quip's system prompt: the request's leading system messages, joined.
    pub system_prompt: String,
    /// The request's tools as the Messages API takes them
    /// ([`crate::wire::tools::api_tool`]), with normalized descriptions, sorted by name, which
    /// the step's MCP server lists (CT §7).
    pub tools: Vec<ToolDefinition>,
    /// stdin's content, a block list: the session file's last line's, with
    /// the slash escape (CT §6.5), or [`EMPTY_STDIN`] when
    /// [`Encoded::final_in_file`].
    pub stdin: Value,
    /// Whether the step resumes at the final user message itself, which a
    /// top-level image keeps off stdin (CT §6.4).
    pub final_in_file: bool,
    /// The file's messages as `{role, content}`, in order, without the
    /// context lines: what Claude Code sends from the file.
    pub messages: Vec<Value>,
    /// The system message Claude Code builds from the context lines.
    pub pinned_text: Option<String>,
    /// Whether the history replays at least one seal.
    pub carries_seals: bool,
    /// The `seal_key` of each replayed seal.
    pub seals: Vec<u64>,
    /// The Anthropic seals the same-model and same-endpoint rule left out.
    pub drops: SealDrops,
}

impl fmt::Debug for Encoded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Encoded")
            .field("session", &self.session.file_name)
            .field("session_bytes", &self.session.bytes.len())
            .field("entries", &self.session.entry_uuids.len())
            .field("system_prompt_bytes", &self.system_prompt.len())
            .field("tools", &self.tools.len())
            .field("final_in_file", &self.final_in_file)
            .field("carries_seals", &self.carries_seals)
            .field("drops", &self.drops)
            .finish()
    }
}

impl Encoded {
    /// The messages Claude Code sends for this step, `cache_control` aside:
    /// the file's, with the context lines' system message after the first.
    /// On a one-message conversation that system message ends the request
    /// as a block list; otherwise it is a string (CT §4.3).
    pub fn request_messages(&self) -> Vec<Value> {
        let mut messages = self.messages.clone();
        if let Some(text) = &self.pinned_text {
            let content = if messages.len() > 1 {
                Value::String(text.clone())
            } else {
                json!([{"type": "text", "text": text}])
            };
            messages.insert(
                messages.len().min(1),
                json!({"role": "system", "content": content}),
            );
        }
        messages
    }
}

/// Encodes `request` for one step.
pub fn encode(request: &CompletionRequest, plan: &SessionPlan<'_>) -> Result<Encoded> {
    let (request, drops) = same_model_seals(request, plan);
    let built = build(
        &request,
        &RequestPlan {
            model: plan.model,
            endpoint: plan.endpoint,
            // Claude Code chooses thinking itself; only the messages, the
            // system prompt and the seals are taken from the build.
            thinking: &Thinking::Off,
            display: ThinkingDisplay::Summarized,
            block_binding: false,
            context_management: false,
            cache: None,
            max_tokens: 1,
            extra_betas: &[],
            strip_seals: false,
            seals: plan.seals,
            images: plan.images,
            limits: plan.limits,
        },
    )?;
    let system_prompt = built.body["system"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let messages = built.body["messages"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut entries: Vec<Entry> = plan.pinned.iter().cloned().map(Entry::Attachment).collect();
    for message in &messages {
        entries.push(entry(message, plan.model)?);
    }
    let header = SessionHeader {
        session_id: Uuid::new_v4(),
        cwd: plan.cwd.display().to_string(),
        version: plan.version.map(str::to_owned),
        // Written as "", as Claude Code records it outside a repository.
        git_branch: Some(String::new()),
        entrypoint: Entrypoint::SdkCli,
        single_text: SingleText::Block,
        title: None,
        started_at_ms: plan.started_at_ms,
        ids: LineIds::Random,
    };
    let session = render(&header, &entries).map_err(|error| {
        // The error names entry and block indexes only, never content.
        ModelError::new(
            ErrorKind::InvalidRequest,
            format!("Quip couldn't write this conversation as a Claude Code session: {error}"),
        )
    })?;
    let written = written_messages(&session)?;
    let mut stdin = written
        .last()
        .filter(|message| message["role"] == "user" && message["content"].is_array())
        .map(|message| message["content"].clone())
        .ok_or_else(|| unexpected("the final user message"))?;
    let final_in_file = final_in_file(&stdin);
    if final_in_file {
        stdin = serde_json::from_str(EMPTY_STDIN).map_err(|_| unexpected("stdin"))?;
    } else {
        slash_escape(&mut stdin);
    }
    // As the Messages API takes them, so Claude Code, which would rewrite a
    // top-level oneOf itself, lists them as Quip does.
    let mut tools: Vec<ToolDefinition> = request.tools.iter().map(session_tool).collect();
    tools.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(Encoded {
        session,
        system_prompt,
        tools,
        stdin,
        final_in_file,
        messages: written,
        pinned_text: lines_text(plan.pinned),
        carries_seals: built.carries_seals,
        seals: built.seals,
        drops,
    })
}

/// Claude Code applies Unicode NFKC to the MCP listing. Send normalized
/// prose to both the SDK and the audit. Never rewrite a property name,
/// pattern, enum or other input constraint to make a changed tool pass.
fn session_tool(tool: &ToolDefinition) -> ToolDefinition {
    let mut tool = crate::wire::tools::api_tool(tool);
    normalize_text(&mut tool.description);
    normalize_annotations(&mut tool.parameters);
    tool
}

fn normalize_text(text: &mut String) {
    if !text.is_ascii() {
        *text = text.nfkc().collect();
    }
}

// Follow schema positions only. In particular, a "description" field in
// an example, a default or a constant is data, not a schema annotation.
fn normalize_annotations(value: &mut Value) {
    let Value::Object(schema) = value else { return };
    for (keyword, child) in schema {
        match (keyword.as_str(), child) {
            ("description" | "title", Value::String(text)) => normalize_text(text),
            (
                "properties" | "patternProperties" | "$defs" | "definitions" | "dependentSchemas"
                | "dependencies",
                Value::Object(map),
            ) => {
                map.values_mut().for_each(normalize_annotations);
            }
            ("anyOf" | "oneOf" | "allOf" | "prefixItems" | "items", Value::Array(list)) => {
                list.iter_mut().for_each(normalize_annotations);
            }
            (
                "items"
                | "additionalItems"
                | "contains"
                | "additionalProperties"
                | "propertyNames"
                | "unevaluatedItems"
                | "unevaluatedProperties"
                | "if"
                | "then"
                | "else"
                | "not"
                | "contentSchema",
                schema,
            ) => normalize_annotations(schema),
            _ => {}
        }
    }
}

/// The request with every Anthropic seal of another endpoint key or model
/// taken off its thinking (CT §6.2), which the build then leaves out with
/// the rest of the unsealed thinking.
fn same_model_seals(
    request: &CompletionRequest,
    plan: &SessionPlan<'_>,
) -> (CompletionRequest, SealDrops) {
    let mut drops = SealDrops::default();
    let mut request = request.clone();
    for message in &mut request.messages {
        let RequestMessage::Assistant { parts } = message else {
            continue;
        };
        for part in parts {
            let AssistantPart::Thinking { seal, .. } = part else {
                continue;
            };
            let Some(sealed) = seal.as_deref() else {
                continue;
            };
            if sealed.family != SealFamily::Anthropic
                || !matches!(sealed.kind, SealKind::Signature | SealKind::Redacted)
            {
                continue;
            }
            if sealed.endpoint != plan.endpoint.as_str() {
                drops.other_endpoint += 1;
                *seal = None;
            } else if sealed.model != plan.model {
                drops.other_model += 1;
                *seal = None;
            }
        }
    }
    (request, drops)
}

/// The slash escape (CT §6.5): an empty text block after the last text
/// block when it starts with `/`, so Claude Code reads no command in it.
fn slash_escape(content: &mut Value) {
    let Some(blocks) = content.as_array_mut() else {
        return;
    };
    let last_text = blocks
        .iter()
        .rev()
        .find(|block| block["type"] == "text")
        .and_then(|block| block["text"].as_str());
    if last_text.is_some_and(|text| text.trim_start().starts_with('/')) {
        blocks.push(json!({"type": "text", "text": ""}));
    }
}

/// The written lines' messages as `{role, content}`, in order.
fn written_messages(session: &RenderedSession) -> Result<Vec<Value>> {
    let mut messages = Vec::new();
    for line in session.bytes.split(|&byte| byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let value: Value =
            serde_json::from_slice(line).map_err(|_| unexpected("a session line"))?;
        if matches!(value["type"].as_str(), Some("user" | "assistant")) {
            let message = &value["message"];
            messages.push(json!({"role": message["role"], "content": message["content"]}));
        }
    }
    Ok(messages)
}

/// Whether the final user message goes in the file rather than on stdin:
/// it has a top-level image (CT §6.4).
fn final_in_file(content: &Value) -> bool {
    content
        .as_array()
        .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "image"))
}

/// The session entry for one projected message.
fn entry(message: &Value, model: &str) -> Result<Entry> {
    let blocks = message["content"].as_array().map_or(&[][..], Vec::as_slice);
    match message["role"].as_str() {
        Some("user") => blocks
            .iter()
            .map(user_block)
            .collect::<Result<Vec<_>>>()
            .map(Entry::User),
        Some("assistant") => {
            let content = blocks
                .iter()
                .map(assistant_block)
                .collect::<Result<Vec<_>>>()?;
            let calls = content
                .iter()
                .any(|block| matches!(block, AssistantBlock::ToolUse { .. }));
            Ok(Entry::Assistant {
                message_id: None,
                model: Some(model.to_owned()),
                content,
                stop_reason: if calls {
                    StopReason::ToolUse
                } else {
                    StopReason::EndTurn
                },
                usage: None,
            })
        }
        _ => Err(unexpected("a message role")),
    }
}

fn text(block: &Value, field: &str) -> Result<String> {
    block[field]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| unexpected("a text field"))
}

/// An image block's media type and base64 data.
fn image(block: &Value) -> Result<(ImageMediaType, String)> {
    let source = &block["source"];
    let media_type = source["media_type"]
        .as_str()
        .and_then(ImageMediaType::from_mime)
        .ok_or_else(|| {
            ModelError::new(
                ErrorKind::InvalidRequest,
                "Claude Code takes PNG, JPEG, GIF and WebP images only",
            )
        })?;
    Ok((media_type, text(source, "data")?))
}

fn user_block(block: &Value) -> Result<UserBlock> {
    match block["type"].as_str() {
        Some("text") => Ok(UserBlock::Text(text(block, "text")?)),
        Some("image") => {
            let (media_type, base64) = image(block)?;
            Ok(UserBlock::Image { media_type, base64 })
        }
        Some("tool_result") => {
            let parts = block["content"].as_array().map_or(&[][..], Vec::as_slice);
            let content = parts
                .iter()
                .map(|part| match part["type"].as_str() {
                    Some("text") => Ok(ToolResultContent::Text(text(part, "text")?)),
                    Some("image") => {
                        let (media_type, base64) = image(part)?;
                        Ok(ToolResultContent::Image { media_type, base64 })
                    }
                    _ => Err(unexpected("a tool result part")),
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(UserBlock::ToolResult {
                tool_use_id: text(block, "tool_use_id")?,
                content,
                is_error: block["is_error"] == true,
            })
        }
        _ => Err(unexpected("a user block")),
    }
}

fn assistant_block(block: &Value) -> Result<AssistantBlock> {
    match block["type"].as_str() {
        Some("text") => Ok(AssistantBlock::Text(text(block, "text")?)),
        Some("thinking") => Ok(AssistantBlock::Thinking {
            thinking: text(block, "thinking")?,
            signature: text(block, "signature")?,
        }),
        Some("redacted_thinking") => Ok(AssistantBlock::RedactedThinking {
            data: text(block, "data")?,
        }),
        Some("tool_use") => Ok(AssistantBlock::ToolUse {
            id: text(block, "id")?,
            name: text(block, "name")?,
            input: super::audit::js_normalized(&block["input"]),
        }),
        _ => Err(unexpected("an assistant block")),
    }
}

/// A projection this module doesn't know how to write: a bug, not input.
fn unexpected(what: &str) -> ModelError {
    ModelError::new(
        ErrorKind::Protocol,
        format!("the claude-session encoder met {what} it can't write"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ImageSource, ToolCall, UserContent};
    use quip_types::{ReasoningSeal, SealFamily, SealKind};
    use serde_json::json;

    const MODEL: &str = "claude-opus-5-5";

    fn endpoint() -> EndpointKey {
        EndpointKey::claude_session(Path::new("/home/u/.claude"), "user-config", None)
    }

    fn plan<'a>(
        endpoint: &'a EndpointKey,
        pinned: &'a [AttachmentLine],
        limits: &'a StreamLimits,
    ) -> SessionPlan<'a> {
        SessionPlan {
            model: MODEL,
            endpoint,
            cwd: Path::new("/state/claude-session/cwd"),
            version: Some("2.1.340"),
            pinned,
            images: true,
            seals: None,
            limits,
            started_at_ms: 1_765_000_000_000,
        }
    }

    #[test]
    fn session_normalizes_tool_prose_without_changing_inputs() {
        let tool = ToolDefinition {
            name: "mcp__example__extract".into(),
            description: "Extract [{…}] → one row per ﬁle.".into(),
            parameters: json!({
                "type":"object", "title":"Table ①",
                "properties": {
                    "Ｆoo": {"type":"string", "enum":["…"], "description":"A value…"},
                    "description": {"type":"array","items":{"anyOf":[{"description":"ﬂag"}]}}
                },
                "dependencies": {
                    "Ｆoo": {"description":"Hint…"},
                    "description":["Ｆoo"]
                },
                "required":["Ｆoo"],
                "const":{"description":"…"},
                "default":{"description":"…"},
                "examples":[{"description":"…"}]
            }),
        };
        let actual = session_tool(&tool);
        let mut expected = tool.clone();
        expected.description = "Extract [{...}] → one row per file.".into();
        expected.parameters["title"] = json!("Table 1");
        expected.parameters["dependencies"]["Ｆoo"]["description"] = json!("Hint...");
        expected.parameters["properties"]["Ｆoo"]["description"] = json!("A value...");
        expected.parameters["properties"]["description"]["items"]["anyOf"][0]["description"] =
            json!("flag");
        assert_eq!(actual, expected);
        assert_eq!(session_tool(&actual), actual);
        assert_eq!(crate::wire::tools::api_tool(&tool), tool);
    }

    fn pinned() -> Vec<AttachmentLine> {
        vec![
            AttachmentLine::reminder(json!({"type": "environment"}), "Conversation host: Quip."),
            AttachmentLine::reminder(json!({"type": "model"}), "Model: claude-opus-5-5"),
            AttachmentLine::reminder(json!({"type": "date", "date": "2026-12-11"}), "Started."),
        ]
    }

    fn seal(kind: SealKind, payload: &str, endpoint: &EndpointKey) -> Option<Box<ReasoningSeal>> {
        Some(Box::new(ReasoningSeal {
            family: SealFamily::Anthropic,
            model: MODEL.into(),
            endpoint: endpoint.as_str().into(),
            kind,
            payload: payload.into(),
            item_id: None,
            summary: Vec::new(),
        }))
    }

    fn lines(session: &RenderedSession) -> Vec<Value> {
        String::from_utf8(session.bytes.clone())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// A second round with signed thinking, parallel calls and mixed
    /// `is_error` results: every message is a block list, each assistant
    /// line carries the request model, the context lines lead, and stdin
    /// holds exactly the file's last line.
    #[test]
    fn a_tool_round_becomes_the_session_and_stdin() {
        let key = endpoint();
        let limits = StreamLimits::default();
        let pinned = pinned();
        let request = CompletionRequest {
            messages: vec![
                RequestMessage::system("You are Quip."),
                RequestMessage::user("What time is it in Tokyo and Paris?"),
                RequestMessage::Assistant {
                    parts: vec![
                        AssistantPart::Thinking {
                            text: "Two lookups.".into(),
                            seal: seal(SealKind::Signature, "SIG-1", &key),
                        },
                        AssistantPart::tool_call(ToolCall {
                            id: "toolu_01".into(),
                            name: "get_time".into(),
                            arguments: json!({"tz": "Asia/Tokyo"}),
                        }),
                        AssistantPart::tool_call(ToolCall {
                            id: "toolu_02".into(),
                            name: "get_time".into(),
                            arguments: json!({"tz": "Europe/Paris"}),
                        }),
                    ],
                },
                RequestMessage::Tool {
                    call_id: "toolu_01".into(),
                    content: "14:02 JST".into(),
                    images: Vec::new(),
                    image_frame: None,
                },
                RequestMessage::Tool {
                    call_id: "toolu_02".into(),
                    content: "Tool reported an error: no such zone".into(),
                    images: Vec::new(),
                    image_frame: None,
                },
            ],
            tools: vec![
                ToolDefinition {
                    name: "read_file".into(),
                    description: "Read a file.".into(),
                    parameters: json!({"type": "object"}),
                },
                ToolDefinition {
                    name: "get_time".into(),
                    description: "The time in a zone.".into(),
                    parameters: json!({"type": "object"}),
                },
            ],
            ..CompletionRequest::default()
        };
        let encoded = encode(&request, &plan(&key, &pinned, &limits)).unwrap();
        assert_eq!(encoded.system_prompt, "You are Quip.");
        assert_eq!(
            encoded
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            ["get_time", "read_file"]
        );
        assert!(encoded.carries_seals);
        let lines = lines(&encoded.session);
        assert_eq!(lines.len(), 6);
        assert_eq!(encoded.session.entry_uuids.len(), 6);
        for line in &lines[..3] {
            assert_eq!(line["type"], "attachment");
        }
        assert_eq!(
            lines[3]["message"]["content"],
            json!([{"type": "text", "text": "What time is it in Tokyo and Paris?"}])
        );
        let assistant = &lines[4]["message"];
        assert_eq!(assistant["model"], MODEL);
        assert_eq!(assistant["stop_reason"], "tool_use");
        assert_eq!(
            assistant["content"],
            json!([
                {"type": "thinking", "thinking": "Two lookups.", "signature": "SIG-1"},
                {"type": "tool_use", "id": "toolu_01", "name": "get_time", "input": {"tz": "Asia/Tokyo"}},
                {"type": "tool_use", "id": "toolu_02", "name": "get_time", "input": {"tz": "Europe/Paris"}},
            ])
        );
        let results = json!([
            {"type": "tool_result", "tool_use_id": "toolu_01",
             "content": [{"type": "text", "text": "14:02 JST"}], "is_error": false},
            {"type": "tool_result", "tool_use_id": "toolu_02",
             "content": [{"type": "text", "text": "Tool reported an error: no such zone"}],
             "is_error": true},
        ]);
        assert_eq!(lines[5]["message"]["content"], results);
        assert_eq!(encoded.stdin, results);
        for line in &lines {
            assert_eq!(line["entrypoint"], "sdk-cli");
            assert_eq!(line["version"], "2.1.340");
            assert_eq!(line["gitBranch"], "");
            assert_eq!(line["cwd"], "/state/claude-session/cwd");
        }
    }

    /// A seal bound to another endpoint, a direct one, is left out, and the
    /// assistant turn it leaves with only thinking is dropped and its
    /// neighbours merged, as the writer requires.
    #[test]
    fn a_seal_from_another_endpoint_is_left_out() {
        let key = endpoint();
        let direct = EndpointKey::claude_session(Path::new("/elsewhere"), "isolated", None);
        let limits = StreamLimits::default();
        let pinned = pinned();
        let request = CompletionRequest {
            messages: vec![
                RequestMessage::user("one"),
                RequestMessage::Assistant {
                    parts: vec![
                        AssistantPart::Thinking {
                            text: "hm".into(),
                            seal: seal(SealKind::Signature, "SIG-ELSEWHERE", &direct),
                        },
                        AssistantPart::text("Two."),
                    ],
                },
                RequestMessage::user("three"),
            ],
            ..CompletionRequest::default()
        };
        let encoded = encode(&request, &plan(&key, &pinned, &limits)).unwrap();
        assert!(!encoded.carries_seals);
        let lines = lines(&encoded.session);
        assert_eq!(
            lines[4]["message"]["content"],
            json!([{"type": "text", "text": "Two."}])
        );
        assert!(!String::from_utf8_lossy(&encoded.session.bytes).contains("SIG-ELSEWHERE"));
    }

    /// Images in a user message and in a tool result are written as the
    /// direct path sends them; the final user message goes on stdin with
    /// them.
    #[test]
    fn images_are_written_in_both_places() {
        let key = endpoint();
        let limits = StreamLimits::default();
        let pinned = pinned();
        let png = ImageSource::Inline {
            media_type: "image/png".into(),
            bytes: vec![0x89, b'P', b'N', b'G'],
        };
        let request = CompletionRequest {
            messages: vec![
                RequestMessage::User {
                    content: vec![
                        UserContent::Text("look".into()),
                        UserContent::Image(png.clone()),
                    ],
                },
                RequestMessage::Assistant {
                    parts: vec![AssistantPart::tool_call(ToolCall {
                        id: "toolu_09".into(),
                        name: "screenshot".into(),
                        arguments: json!({}),
                    })],
                },
                RequestMessage::Tool {
                    call_id: "toolu_09".into(),
                    content: String::new(),
                    images: vec![png],
                    image_frame: None,
                },
            ],
            ..CompletionRequest::default()
        };
        let encoded = encode(&request, &plan(&key, &pinned, &limits)).unwrap();
        let lines = lines(&encoded.session);
        let image = json!({"type": "image",
            "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw=="}});
        assert_eq!(
            lines[3]["message"]["content"],
            json!([{"type": "text", "text": "look"}, image])
        );
        assert_eq!(
            encoded.stdin,
            json!([{"type": "tool_result", "tool_use_id": "toolu_09", "content": [image],
                    "is_error": false}])
        );
    }

    /// Without context lines, a one-message conversation has no line to
    /// resume at: the step refuses it before it starts (`NoResumePoint`).
    /// With them, the first user message is the fourth line.
    #[test]
    fn the_context_lines_lead_a_one_message_conversation() {
        let key = endpoint();
        let limits = StreamLimits::default();
        let request = CompletionRequest {
            messages: vec![RequestMessage::user("hi")],
            ..CompletionRequest::default()
        };
        let bare = encode(&request, &plan(&key, &[], &limits)).unwrap();
        assert_eq!(bare.session.entry_uuids.len(), 1);
        let pinned = pinned();
        let encoded = encode(&request, &plan(&key, &pinned, &limits)).unwrap();
        assert_eq!(encoded.session.entry_uuids.len(), 4);
        assert_eq!(encoded.stdin, json!([{"type": "text", "text": "hi"}]));
        assert_eq!(encoded.system_prompt, "");
    }

    /// A seal of this endpoint key but another model is left out like one
    /// of another endpoint key, and each is counted (CT §6.2).
    #[test]
    fn only_seals_of_this_endpoint_and_model_are_replayed() {
        let key = endpoint();
        let direct = EndpointKey::claude_session(Path::new("/elsewhere"), "isolated", None);
        let limits = StreamLimits::default();
        let pinned = pinned();
        let other_model = |payload: &str| {
            let mut sealed = seal(SealKind::Signature, payload, &key);
            sealed.as_mut().unwrap().model = "claude-sonnet-5".into();
            sealed
        };
        let request = CompletionRequest {
            messages: vec![
                RequestMessage::user("one"),
                RequestMessage::Assistant {
                    parts: vec![
                        AssistantPart::Thinking {
                            text: "same".into(),
                            seal: seal(SealKind::Signature, "SIG-SAME", &key),
                        },
                        AssistantPart::text("Two."),
                    ],
                },
                RequestMessage::user("three"),
                RequestMessage::Assistant {
                    parts: vec![
                        AssistantPart::Thinking {
                            text: "other model".into(),
                            seal: other_model("SIG-OTHER-MODEL"),
                        },
                        AssistantPart::Thinking {
                            text: String::new(),
                            seal: seal(SealKind::Redacted, "REDACTED-ELSEWHERE", &direct),
                        },
                        AssistantPart::text("Four."),
                    ],
                },
                RequestMessage::user("five"),
            ],
            ..CompletionRequest::default()
        };
        let encoded = encode(&request, &plan(&key, &pinned, &limits)).unwrap();
        assert_eq!(
            encoded.drops,
            SealDrops {
                other_model: 1,
                other_endpoint: 1
            }
        );
        let written = String::from_utf8_lossy(&encoded.session.bytes).into_owned();
        assert!(written.contains("SIG-SAME"));
        assert!(!written.contains("SIG-OTHER-MODEL"));
        assert!(!written.contains("REDACTED-ELSEWHERE"));
        assert_eq!(encoded.seals.len(), 1);
    }

    /// The last text block starting with `/` gets an empty block after it
    /// on stdin only; the file keeps the message as the request sends it.
    #[test]
    fn the_slash_escape_is_on_stdin_only() {
        let key = endpoint();
        let limits = StreamLimits::default();
        let pinned = pinned();
        for (text, escaped) in [
            ("/clear now", true),
            ("  /compact", true),
            ("x /clear", false),
        ] {
            let request = CompletionRequest {
                messages: vec![RequestMessage::user(text)],
                ..CompletionRequest::default()
            };
            let encoded = encode(&request, &plan(&key, &pinned, &limits)).unwrap();
            let file = json!([{"type": "text", "text": text}]);
            assert_eq!(encoded.messages.last().unwrap()["content"], file);
            let mut stdin = file.clone();
            if escaped {
                stdin
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"type": "text", "text": ""}));
            }
            assert_eq!(encoded.stdin, stdin, "{text}");
        }
    }

    /// A final user message with a top-level image stays in the file,
    /// byte for byte, and stdin carries only an empty text block, with no
    /// slash escape; a final message whose image is in a tool result goes
    /// on stdin.
    #[test]
    fn a_final_message_with_an_image_stays_in_the_file() {
        let key = endpoint();
        let limits = StreamLimits::default();
        let pinned = pinned();
        let png = ImageSource::Inline {
            media_type: "image/png".into(),
            bytes: vec![0x89, b'P', b'N', b'G'],
        };
        let image = json!({"type": "image",
            "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw=="}});
        let request = CompletionRequest {
            messages: vec![
                RequestMessage::user("hi"),
                RequestMessage::assistant("Hello.", None, Vec::new()),
                RequestMessage::User {
                    content: vec![
                        UserContent::Text("/clear what is this?".into()),
                        UserContent::Image(png.clone()),
                    ],
                },
            ],
            ..CompletionRequest::default()
        };
        let encoded = encode(&request, &plan(&key, &pinned, &limits)).unwrap();
        assert!(encoded.final_in_file);
        assert_eq!(encoded.stdin, json!([{"type": "text", "text": ""}]));
        assert_eq!(
            encoded.stdin,
            serde_json::from_str::<Value>(EMPTY_STDIN).unwrap()
        );
        assert_eq!(
            lines(&encoded.session).last().unwrap()["message"]["content"],
            json!([{"type": "text", "text": "/clear what is this?"}, image])
        );
        assert_eq!(
            encoded.request_messages().last().unwrap()["content"],
            json!([{"type": "text", "text": "/clear what is this?"}, image])
        );

        let mut tool_round = request.clone();
        tool_round.messages.truncate(2);
        tool_round.messages[1] = RequestMessage::Assistant {
            parts: vec![AssistantPart::tool_call(ToolCall {
                id: "toolu_1".into(),
                name: "screenshot".into(),
                arguments: json!({}),
            })],
        };
        tool_round.messages.push(RequestMessage::Tool {
            call_id: "toolu_1".into(),
            content: String::new(),
            images: vec![png],
            image_frame: None,
        });
        let encoded = encode(&tool_round, &plan(&key, &pinned, &limits)).unwrap();
        assert!(!encoded.final_in_file);
        assert_eq!(encoded.stdin[0]["content"], json!([image]));
    }

    /// The context lines' system message follows the first message: a
    /// block list ending a one-message request, a string otherwise.
    #[test]
    fn the_pinned_message_follows_the_first() {
        let key = endpoint();
        let limits = StreamLimits::default();
        let pinned = pinned();
        let one = encode(
            &CompletionRequest {
                messages: vec![RequestMessage::user("hi")],
                ..CompletionRequest::default()
            },
            &plan(&key, &pinned, &limits),
        )
        .unwrap();
        let text = "Conversation host: Quip.\n\nModel: claude-opus-5-5\n\nStarted.";
        assert_eq!(one.pinned_text.as_deref(), Some(text));
        assert_eq!(
            one.request_messages(),
            [
                json!({"role": "user", "content": [{"type": "text", "text": "hi"}]}),
                json!({"role": "system", "content": [{"type": "text", "text": text}]}),
            ]
        );
        let three = encode(
            &CompletionRequest {
                messages: vec![
                    RequestMessage::user("hi"),
                    RequestMessage::Assistant {
                        parts: vec![AssistantPart::text("hello")],
                    },
                    RequestMessage::user("again"),
                ],
                ..CompletionRequest::default()
            },
            &plan(&key, &pinned, &limits),
        )
        .unwrap();
        let messages = three.request_messages();
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[1], json!({"role": "system", "content": text}));
        assert_eq!(messages[2]["role"], "assistant");
        let bare = encode(
            &CompletionRequest {
                messages: vec![RequestMessage::user("hi"), RequestMessage::user("again")],
                ..CompletionRequest::default()
            },
            &plan(&key, &[], &limits),
        )
        .unwrap();
        assert_eq!(bare.request_messages(), bare.messages);
    }

    /// A tool call's numbers go in the file as Claude Code's `JSON.parse`
    /// holds them, so the request it sends and digests is the file's: an
    /// integer beyond 2^53 rounded, an integral float without its fraction.
    #[test]
    fn tool_call_numbers_are_written_as_javascript_holds_them() {
        let key = endpoint();
        let limits = StreamLimits::default();
        let pinned = pinned();
        let request = CompletionRequest {
            messages: vec![
                RequestMessage::user("What changed since then?"),
                RequestMessage::Assistant {
                    parts: vec![AssistantPart::tool_call(ToolCall {
                        id: "toolu_01".into(),
                        name: "changes".into(),
                        arguments: json!({"since_ns": 1_765_400_000_000_000_001_u64,
                            "scale": 1.0, "ratio": 0.25, "limit": 20}),
                    })],
                },
                RequestMessage::Tool {
                    call_id: "toolu_01".into(),
                    content: "none".into(),
                    images: Vec::new(),
                    image_frame: None,
                },
            ],
            ..CompletionRequest::default()
        };
        let encoded = encode(&request, &plan(&key, &pinned, &limits)).unwrap();
        let held = json!({"since_ns": 1_765_400_000_000_000_000_u64, "scale": 1,
            "ratio": 0.25, "limit": 20});
        assert_eq!(
            lines(&encoded.session)[4]["message"]["content"][0]["input"],
            held
        );
        assert_eq!(encoded.messages[1]["content"][0]["input"], held);
        let text = String::from_utf8(encoded.session.bytes.clone()).unwrap();
        assert!(text.contains(r#""since_ns":1765400000000000000"#), "{text}");
    }

    /// The projection goldens (CT §6): for each canary round (an image in
    /// the first message; signed and redacted thinking with parallel calls
    /// and mixed `is_error`; another model's turn with a mapped call id, an
    /// image tool result, a later system note and a slash command), the
    /// session file's messages with the context lines' system message are
    /// byte for byte the request messages Claude Code 2.1.341 sent for
    /// them, `cache_control` aside, as the opt-in real-binary calibration
    /// test confirms. `QUIP_BLESS_GOLDENS=1` rewrites them.
    #[test]
    fn projection_goldens_are_what_claude_code_sends() {
        let key = endpoint();
        let limits = StreamLimits::default();
        let templates = super::super::context::Templates::from_attachments(&[
            json!({"type": "environment", "snapshot": {"workingDirectory": "/state/claude-session/cwd",
                "isWorktree": false, "isGitRepo": false, "additionalWorkingDirectories": [],
                "platform": "darwin", "shell": "zsh", "osVersion": "Darwin 27.2.0"}}),
            json!({"type": "model", "identity": {"modelId": MODEL, "marketingName": "Opus 5.5",
                "knowledgeCutoff": "June 2026"}, "text": "You are powered by the model named Opus 5.5."}),
            json!({"type": "date", "date": "2026-12-11"}),
        ]);
        let pinned =
            super::super::context::pinned_lines(&templates, MODEL, "1970-01-01", "2026-12-11")
                .unwrap();
        let directory =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("src/wire/claude_session/goldens");
        let bless = std::env::var_os("QUIP_BLESS_GOLDENS").is_some();
        for (index, request) in super::super::calibrate::canary_requests(MODEL, &key)
            .into_iter()
            .enumerate()
        {
            let encoded = encode(&request, &plan(&key, &pinned, &limits)).unwrap();
            let file_messages: Vec<Value> = lines(&encoded.session)
                .iter()
                .filter(|line| line["type"] != "attachment")
                .map(|line| json!({"role": line["message"]["role"], "content": line["message"]["content"]}))
                .collect();
            assert_eq!(file_messages, encoded.messages);
            let bytes = serde_json::to_string(&encoded.request_messages()).unwrap() + "\n";
            let path = directory.join(format!("round{}.json", index + 1));
            if bless {
                std::fs::create_dir_all(&directory).unwrap();
                std::fs::write(&path, &bytes).unwrap();
            }
            let golden = std::fs::read_to_string(&path).unwrap();
            assert!(
                golden == bytes,
                "round {} differs from {}",
                index + 1,
                path.display()
            );
        }
    }

    /// The `Debug` of a step's inputs shows sizes, never the conversation
    /// or the system prompt.
    #[test]
    fn debug_shows_no_conversation() {
        let key = endpoint();
        let limits = StreamLimits::default();
        let pinned = pinned();
        let request = CompletionRequest {
            messages: vec![
                RequestMessage::system("PRIVATE-PROMPT"),
                RequestMessage::user("PRIVATE-CONVERSATION"),
            ],
            ..CompletionRequest::default()
        };
        let encoded = encode(&request, &plan(&key, &pinned, &limits)).unwrap();
        let shown = format!("{encoded:?}");
        assert!(!shown.contains("PRIVATE"), "{shown}");
    }
}
