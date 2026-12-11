//! A request as one step's files and stdin (CT §4, §6, §7): the session
//! file, Quip's system prompt, the tools the step's MCP server lists and the
//! final user message for stdin.
//!
//! The messages are the direct path's projection
//! ([`crate::wire::anthropic::request::build`], EP §5.2.1): same-role
//! messages merged, empty text dropped, an assistant turn without text or a
//! tool call dropped, tool results leading their message, call ids and
//! history tool names the API would refuse replaced by stable hashes, and
//! only seals bound to this transport's endpoint key replayed. Each message
//! becomes one session entry, every assistant entry stamped with the
//! request model (CT §6.1), and the calibrated context lines open the
//! session (CT §4.3). The final user message goes on stdin exactly as the
//! file holds it, so the request Claude Code sends from stdin this step and
//! from the file the next step is the same.
//!
//! What this leaves to the `ClaudeSession` projection profile of milestone
//! T2: the same-model seal rule (CT §6.2), the stdin image profile (§6.4)
//! and the slash escape (§6.5).

use crate::{
    CompletionRequest, ErrorKind, ModelError, Result, StreamLimits,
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
use quip_types::ToolDefinition;
use serde_json::Value;
use std::{fmt, path::Path};
use uuid::Uuid;

/// What a step's encoding needs beyond the request.
#[derive(Clone, Debug)]
pub struct SessionPlan<'a> {
    /// The exact wire model id, stamped on every assistant entry.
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

/// One step's inputs. Its `Debug` gives sizes and counts, never the
/// conversation or the system prompt.
#[derive(Clone)]
pub struct Encoded {
    /// The session file, whose last entry is the final user message.
    pub session: RenderedSession,
    /// Quip's system prompt: the request's leading system messages, joined.
    pub system_prompt: String,
    /// The request's tools, sorted by name, which the step's MCP server
    /// lists (CT §7).
    pub tools: Vec<ToolDefinition>,
    /// The final user message's content, a block list, exactly as the
    /// session file's last line holds it.
    pub stdin: Value,
    /// Whether the history replays at least one seal.
    pub carries_seals: bool,
    /// The `seal_key` of each replayed seal.
    pub seals: Vec<u64>,
}

impl fmt::Debug for Encoded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Encoded")
            .field("session", &self.session.file_name)
            .field("session_bytes", &self.session.bytes.len())
            .field("entries", &self.session.entry_uuids.len())
            .field("system_prompt_bytes", &self.system_prompt.len())
            .field("tools", &self.tools.len())
            .field("carries_seals", &self.carries_seals)
            .finish()
    }
}

/// Encodes `request` for one step.
pub fn encode(request: &CompletionRequest, plan: &SessionPlan<'_>) -> Result<Encoded> {
    let built = build(
        request,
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
    let stdin = last_content(&session)?;
    let mut tools = request.tools.clone();
    tools.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(Encoded {
        session,
        system_prompt,
        tools,
        stdin,
        carries_seals: built.carries_seals,
        seals: built.seals,
    })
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
            input: block["input"].clone(),
        }),
        _ => Err(unexpected("an assistant block")),
    }
}

/// The content of the session's last line, the final user message.
fn last_content(session: &RenderedSession) -> Result<Value> {
    let line = session
        .bytes
        .split(|&byte| byte == b'\n')
        .rfind(|line| !line.is_empty())
        .ok_or_else(|| unexpected("the session's last line"))?;
    let value: Value =
        serde_json::from_slice(line).map_err(|_| unexpected("the session's last line"))?;
    if value["type"] != "user" || !value["message"]["content"].is_array() {
        return Err(unexpected("the final user message"));
    }
    Ok(value["message"]["content"].clone())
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
    use crate::{AssistantPart, ImageSource, RequestMessage, ToolCall, UserContent};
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
                },
                RequestMessage::Tool {
                    call_id: "toolu_02".into(),
                    content: "Tool reported an error: no such zone".into(),
                    images: Vec::new(),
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
