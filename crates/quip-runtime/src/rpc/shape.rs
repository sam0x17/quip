//! Quip's chats in the upstream 1.8 shapes: the `AgentMessage` values of
//! `get_messages`, the session entries of `get_entries` and `get_tree`, the
//! `Model` object, and usage.
//!
//! The upstream keys keep the upstream names. Where Quip has no value upstream requires, the shape
//! says so plainly: costs are zero and compaction token counts are null.
//! Stored blobs are inline, as upstream stores everything, unless a request asks
//! for references, which carry a `blob` reference that `read_blob` reads in
//! place of the bytes. Records upstream has no entry for, such as agent mail, are
//! `custom` entries whose `customType` starts with `quip.`.

use quip_types::{
    AttemptFailure, BlobRef, ChatModel, CheckpointNotes, ContentBlock, ConversationNode,
    ImportedMetadata, Message, NodePayload, ReasoningLevel, Role, SectionText, SystemPatch,
    TextBlobKind, ThinkingLevel, TimestampMs, TokenUsage, UserShellResult, rpc::RpcBlobRef,
};
use serde_json::{Map, Value, json};
use std::collections::HashMap;

/// The upstream `api` for every model Quip routes, all of which speak an
/// OpenAI-compatible chat completions API.
pub(crate) const RPC_MODEL_API: &str = "openai-completions";

/// The text that starts an erring tool's result: a block of its own in the
/// journal's form, with or without a line break, or the start of the
/// result's text in an imported chat.
const TOOL_ERROR_MARKER: &str = "Tool reported an error:";

/// The upstream `Model` object for a model the daemon routes. Quip records no
/// prices, so costs are zero, and no endpoint, so there is no `baseUrl`.
pub(crate) fn model(model: &ChatModel) -> Value {
    let input: &[&str] = if model.images {
        &["text", "image"]
    } else {
        &["text"]
    };
    json!({
        "id": model.id,
        "name": model.name,
        "api": RPC_MODEL_API,
        "provider": model.provider,
        "reasoning": model.thinking_levels.iter().any(|level| *level != ReasoningLevel::Off),
        "input": input,
        "contextWindow": model.context_tokens,
        "maxTokens": model.output_tokens,
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
    })
}

/// The upstream thinking levels a model offers: `["off"]` for one without levels,
/// as upstream reports a model without reasoning.
pub(crate) fn thinking_levels(model: Option<&ChatModel>) -> Vec<&'static str> {
    let levels: Vec<_> = model
        .map(|model| model.thinking_levels.as_slice())
        .unwrap_or_default()
        .iter()
        .map(|level| ThinkingLevel::from(*level).as_str())
        .collect();
    if levels.is_empty() {
        vec![ThinkingLevel::Off.as_str()]
    } else {
        levels
    }
}

/// Split a prompt into whole and uncached counts. The model on the
/// reply determines whether its input already includes the cached tokens.
fn prompt(usage: &TokenUsage, cache_apart: bool) -> (u64, u64) {
    let whole = usage.prompt(cache_apart);
    let uncached = if cache_apart {
        usage.input
    } else {
        whole
            .saturating_sub(usage.cache_read)
            .saturating_sub(usage.cache_write)
    };
    (whole, uncached)
}

/// The upstream `Usage`, with zero costs.
pub(crate) fn usage(usage: &TokenUsage, cache_apart: bool) -> Value {
    let (prompt, uncached) = prompt(usage, cache_apart);
    json!({
        "input": uncached,
        "output": usage.output,
        "cacheRead": usage.cache_read,
        "cacheWrite": usage.cache_write,
        "totalTokens": prompt.saturating_add(usage.output),
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0},
    })
}

/// `get_session_stats`' `tokens`.
pub(crate) fn tokens(usage: &TokenUsage) -> Value {
    // Session totals always include the cached part of every prompt.
    let (prompt, uncached) = prompt(usage, false);
    json!({
        "input": uncached,
        "output": usage.output,
        "cacheRead": usage.cache_read,
        "cacheWrite": usage.cache_write,
        "total": prompt.saturating_add(usage.output),
    })
}

/// A Unix time in milliseconds as upstream writes entry timestamps:
/// `2024-12-03T14:00:00.000Z`.
pub(crate) fn iso_time(ms: TimestampMs) -> String {
    let seconds = ms / 1000;
    let (days, rest) = ((seconds / 86_400) as i64, seconds % 86_400);
    // Days to a civil date, after Howard Hinnant's `civil_from_days`.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60,
        ms % 1000
    )
}

/// The stored blobs a block shows inline when bodies are inline. Resources
/// stay references.
pub(crate) fn inline_blobs(block: &ContentBlock) -> Option<&BlobRef> {
    match block {
        ContentBlock::TextBlob { source, .. }
        | ContentBlock::Image { source }
        | ContentBlock::Skill { source, .. } => Some(source),
        _ => None,
    }
}

/// The system sections stored as blobs that a node shows: a system patch's
/// and a compaction checkpoint's. They are shown inline when bodies are.
pub(crate) fn section_blobs(payload: &NodePayload) -> impl Iterator<Item = &BlobRef> {
    let patch = match payload {
        NodePayload::SystemPatch(patch) => Some(patch),
        NodePayload::Compaction {
            system_checkpoint, ..
        } => Some(system_checkpoint),
        _ => None,
    };
    patch
        .into_iter()
        .flat_map(|patch| &patch.sections)
        .filter_map(|(_, text)| text.as_ref()?.blob())
}

/// The content blocks a node shows.
pub(crate) fn node_blocks(payload: &NodePayload) -> &[ContentBlock] {
    match payload {
        NodePayload::Message(message) => &message.content,
        NodePayload::InterruptedAssistant { content, .. }
        | NodePayload::CustomMessage { content, .. }
        | NodePayload::ContextEdit {
            replacement: Some(content),
            ..
        } => content,
        _ => &[],
    }
}

/// The blob bodies a shaped record shows inline.
#[derive(Default)]
pub(crate) struct Bodies {
    inline: bool,
    bytes: HashMap<String, Vec<u8>>,
}

impl Bodies {
    /// Every blob as a reference.
    pub fn references() -> Self {
        Self::default()
    }

    /// The given blob bodies inline, keyed by SHA-256.
    pub fn inline(bytes: HashMap<String, Vec<u8>>) -> Self {
        Self {
            inline: true,
            bytes,
        }
    }

    fn get(&self, source: &BlobRef) -> Option<&[u8]> {
        self.inline
            .then(|| self.bytes.get(&source.sha256).map(Vec::as_slice))
            .flatten()
    }
}

/// Builds upstream shapes, remembering each tool call's name for the results that
/// follow it, which Quip's tool results do not repeat.
pub(crate) struct Shaper<'a> {
    models: &'a [ChatModel],
    bodies: &'a Bodies,
    tools: HashMap<String, String>,
}

impl<'a> Shaper<'a> {
    pub fn new(models: &'a [ChatModel], bodies: &'a Bodies) -> Self {
        Self {
            models,
            bodies,
            tools: HashMap::new(),
        }
    }

    /// Starts from tool names by call ID that an earlier shaper learned, as
    /// the event stream shapes a turn's records one event at a time.
    pub fn with_tools(mut self, tools: HashMap<String, String>) -> Self {
        self.tools = tools;
        self
    }

    /// The tool names by call ID learned so far.
    pub fn into_tools(self) -> HashMap<String, String> {
        self.tools
    }

    /// Content blocks, as a tool result's `content`.
    pub fn content(&self, blocks: &[ContentBlock]) -> Value {
        self.blocks(blocks)
    }

    /// The assistant message a stream starts with: no content yet, zero
    /// usage and `stopReason` `pending`.
    pub fn pending(&mut self, model: Option<&str>, timestamp: TimestampMs) -> Value {
        self.assistant(&[], model, None, "pending", timestamp)
            .into()
    }

    /// The assistant message of a reply cut short: `stopReason` `aborted`, or
    /// `error` when a model failure ended it, with the reason as
    /// `errorMessage`.
    pub fn interrupted(
        &mut self,
        content: &[ContentBlock],
        model: Option<&str>,
        usage: Option<&TokenUsage>,
        reason: &str,
        failure: Option<&AttemptFailure>,
        timestamp: TimestampMs,
    ) -> Value {
        let stop = if failure.is_some() {
            "error"
        } else {
            "aborted"
        };
        let mut message = self.assistant(content, model, usage, stop, timestamp);
        let error = failure.map_or(reason, |failure| &failure.message);
        message.insert("errorMessage".into(), error.into());
        message.into()
    }

    /// A system section: its text, also when a blob holds it and bodies
    /// are inline, or else `{"blob": ...}` with the reference.
    fn section(&self, text: &SectionText) -> Value {
        match text {
            SectionText::Inline(text) => text.as_str().into(),
            SectionText::Blob { blob } => match self.bodies.get(blob) {
                Some(body) => String::from_utf8_lossy(body).into(),
                None => json!({
                    "blob": serde_json::to_value(RpcBlobRef::from(blob.clone()))
                        .expect("blob references serialize"),
                }),
            },
        }
    }

    fn block(&self, block: &ContentBlock) -> Value {
        let blob = |source: &BlobRef| {
            serde_json::to_value(RpcBlobRef::from(source.clone()))
                .expect("blob references serialize")
        };
        match block {
            ContentBlock::Text { text, .. } => json!({"type": "text", "text": text}),
            ContentBlock::Thinking { text, .. } => json!({"type": "thinking", "thinking": text}),
            ContentBlock::TextBlob {
                source,
                preview,
                kind,
                ..
            } => {
                let (kind, key) = match kind {
                    TextBlobKind::Text => ("text", "text"),
                    TextBlobKind::Thinking => ("thinking", "thinking"),
                };
                let mut shape = Map::new();
                shape.insert("type".into(), kind.into());
                match self.bodies.get(source) {
                    Some(body) => {
                        shape.insert(key.into(), String::from_utf8_lossy(body).into());
                    }
                    None => {
                        shape.insert(key.into(), preview.clone().into());
                        shape.insert("blob".into(), blob(source));
                    }
                }
                shape.into()
            }
            ContentBlock::Image { source } => match self.bodies.get(source) {
                Some(body) => json!({
                    "type": "image",
                    "data": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, body),
                    "mimeType": source.media_type,
                }),
                None => {
                    json!({"type": "image", "mimeType": source.media_type, "blob": blob(source)})
                }
            },
            ContentBlock::ToolCall {
                call_id,
                name,
                arguments,
                ..
            } => json!({"type": "toolCall", "id": call_id, "name": name, "arguments": arguments}),
            ContentBlock::Resource {
                source,
                description,
            } => json!({"type": "text", "text": description, "blob": blob(source)}),
            ContentBlock::Skill {
                name,
                source_path,
                source,
            } => {
                let header = format!(
                    "Loaded skill: {name}\nSource: {source_path}\nRevision: {}\n\n",
                    source.sha256
                );
                match self.bodies.get(source) {
                    Some(body) => {
                        json!({"type": "text", "text": header + &String::from_utf8_lossy(body)})
                    }
                    None => json!({"type": "text", "text": header, "blob": blob(source)}),
                }
            }
        }
    }

    fn blocks(&self, blocks: &[ContentBlock]) -> Value {
        blocks.iter().map(|block| self.block(block)).collect()
    }

    fn learn(&mut self, blocks: &[ContentBlock]) {
        for block in blocks {
            if let ContentBlock::ToolCall { call_id, name, .. } = block {
                self.tools.insert(call_id.clone(), name.clone());
            }
        }
    }

    fn provider(&self, model: Option<&str>) -> &str {
        model
            .and_then(|model| self.models.iter().find(|candidate| candidate.id == model))
            .map_or("quip", |model| &model.provider)
    }

    fn assistant(
        &mut self,
        content: &[ContentBlock],
        model: Option<&str>,
        tokens: Option<&TokenUsage>,
        stop: &str,
        timestamp: TimestampMs,
    ) -> Map<String, Value> {
        self.learn(content);
        let mut shape = Map::new();
        shape.insert("role".into(), "assistant".into());
        shape.insert("content".into(), self.blocks(content));
        shape.insert("api".into(), RPC_MODEL_API.into());
        shape.insert("provider".into(), self.provider(model).into());
        shape.insert("model".into(), model.unwrap_or_default().into());
        shape.insert(
            "usage".into(),
            usage(
                tokens.unwrap_or(&TokenUsage::default()),
                TokenUsage::cache_apart_for(model),
            ),
        );
        shape.insert("stopReason".into(), stop.into());
        shape.insert("timestamp".into(), timestamp.into());
        shape
    }

    /// The upstream `AgentMessage` for a message of the model's context.
    pub fn message(&mut self, message: &Message, timestamp: TimestampMs) -> Value {
        match message.role {
            Role::User => json!({
                "role": "user",
                "content": self.blocks(&message.content),
                "timestamp": timestamp,
            }),
            Role::System => json!({
                "role": "system",
                "content": self.blocks(&message.content),
                "timestamp": timestamp,
            }),
            Role::Assistant => {
                let calls = message
                    .content
                    .iter()
                    .any(|block| matches!(block, ContentBlock::ToolCall { .. }));
                self.assistant(
                    &message.content,
                    message.model.as_deref(),
                    message.usage.as_ref(),
                    if calls { "toolUse" } else { "stop" },
                    timestamp,
                )
                .into()
            }
            Role::Tool => {
                // The upstream flag replaces the marker; what follows it, after one
                // line break, stays as the first block.
                let (first, rest, error) = match message.content.split_first() {
                    Some((ContentBlock::Text { text, .. }, rest)) => {
                        match text.strip_prefix(TOOL_ERROR_MARKER) {
                            Some(after) => {
                                let after = after.strip_prefix('\n').unwrap_or(after);
                                (Some(after).filter(|after| !after.is_empty()), rest, true)
                            }
                            None => (None, &message.content[..], false),
                        }
                    }
                    _ => (None, &message.content[..], false),
                };
                let mut content: Vec<Value> = first
                    .map(|text| json!({"type": "text", "text": text}))
                    .into_iter()
                    .collect();
                content.extend(rest.iter().map(|block| self.block(block)));
                let call = message.tool_call_id.as_deref().unwrap_or_default();
                json!({
                    "role": "toolResult",
                    "toolCallId": call,
                    "toolName": self.tools.get(call).map_or("", String::as_str),
                    "content": content,
                    "isError": error,
                    "timestamp": timestamp,
                })
            }
        }
    }

    fn system(&self, patch: &SystemPatch, timestamp: TimestampMs) -> Value {
        let sections: Map<String, Value> = patch
            .sections
            .iter()
            .map(|(name, text)| {
                (
                    name.clone(),
                    text.as_ref().map_or(Value::Null, |text| self.section(text)),
                )
            })
            .collect();
        let mut shape = Map::new();
        shape.insert("role".into(), "system".into());
        shape.insert(
            "content".into(),
            patch.text.clone().unwrap_or_default().into(),
        );
        if !sections.is_empty() {
            shape.insert("sections".into(), sections.into());
        }
        if !patch.tools_added.is_empty() {
            shape.insert(
                "toolsAdded".into(),
                patch
                    .tools_added
                    .iter()
                    .map(|tool| {
                        json!({
                            "name": tool.name,
                            "description": tool.description,
                            "parameters": tool.parameters,
                        })
                    })
                    .collect(),
            );
        }
        if !patch.tools_removed.is_empty() {
            shape.insert(
                "toolsRemoved".into(),
                patch
                    .tools_removed
                    .iter()
                    .map(|name| json!({"name": name}))
                    .collect(),
            );
        }
        shape.insert("timestamp".into(), timestamp.into());
        shape.into()
    }

    /// The upstream session entry for a node.
    pub fn entry(&mut self, node: &ConversationNode) -> Value {
        let at = node.created_at;
        let mut entry = Map::new();
        let mut put = |key: &str, value: Value| {
            entry.insert(key.into(), value);
        };
        let (kind, fields): (&str, Vec<(&str, Value)>) = match &node.payload {
            NodePayload::Message(message) => {
                ("message", vec![("message", self.message(message, at))])
            }
            NodePayload::InterruptedAssistant {
                content,
                model,
                usage,
                reason,
                failure,
                ..
            } => {
                let message = self.interrupted(
                    content,
                    model.as_deref(),
                    usage.as_ref(),
                    reason,
                    failure.as_ref(),
                    at,
                );
                ("message", vec![("message", message)])
            }
            NodePayload::UserShell(shell) => {
                ("message", vec![("message", bash_execution(shell, at))])
            }
            NodePayload::SystemPatch(patch) => {
                ("message", vec![("message", self.system(patch, at))])
            }
            NodePayload::ContextEdit {
                target,
                replacement,
            } => (
                "context_edit",
                vec![
                    ("targetId", target.to_string().into()),
                    (
                        "replacement",
                        replacement
                            .as_deref()
                            .map_or(Value::Null, |content| self.blocks(content)),
                    ),
                ],
            ),
            NodePayload::Compaction {
                summary,
                first_kept,
                system_checkpoint,
                controller_notes,
                ..
            } => {
                let mut fields = vec![
                    ("summary", summary.clone().into()),
                    // Upstream names the compaction itself when it keeps nothing.
                    (
                        "firstKeptEntryId",
                        first_kept.unwrap_or(node.id).to_string().into(),
                    ),
                    ("tokensBefore", Value::Null),
                    ("systemMessage", self.system(system_checkpoint, at)),
                ];
                if let Some(notes) = controller_notes {
                    fields.push(("details", checkpoint_notes(notes)));
                }
                ("compaction", fields)
            }
            NodePayload::BranchSummary { from, summary } => (
                "branch_summary",
                vec![
                    ("fromId", from.to_string().into()),
                    ("summary", summary.clone().into()),
                ],
            ),
            NodePayload::CustomMessage {
                kind,
                content,
                display,
            } => (
                "custom_message",
                vec![
                    ("customType", kind.clone().into()),
                    ("content", self.blocks(content)),
                    ("display", (*display).into()),
                ],
            ),
            NodePayload::AgentMail { .. } => {
                let data = serde_json::to_value(&node.payload)
                    .ok()
                    .and_then(|mut value| value.get_mut("data").map(Value::take))
                    .unwrap_or_default();
                custom("quip.agent_mail", Some(data))
            }
            NodePayload::ImportedMetadata(metadata) => imported(metadata),
            NodePayload::ImportedOpaque {
                source_format,
                original,
            } => custom(
                "quip.imported",
                Some(json!({"sourceFormat": source_format, "original": original})),
            ),
        };
        put("type", kind.into());
        put("id", node.id.to_string().into());
        put(
            "parentId",
            node.parent
                .map_or(Value::Null, |parent| parent.to_string().into()),
        );
        put("timestamp", iso_time(at).into());
        for (key, value) in fields {
            put(key, value);
        }
        entry.into()
    }
}

fn bash_execution(shell: &UserShellResult, timestamp: TimestampMs) -> Value {
    let mut message = json!({
        "role": "bashExecution",
        "command": shell.command,
        "output": shell.output,
        "exitCode": shell.exit_code,
        "cancelled": shell.cancelled,
        "truncated": shell.truncated,
        "timestamp": timestamp,
    });
    if shell.exclude_from_context {
        message["excludeFromContext"] = true.into();
    }
    message
}

fn checkpoint_notes(notes: &CheckpointNotes) -> Value {
    let mut details = Map::new();
    if !notes.text.is_empty() {
        details.insert("controllerNotes".into(), notes.text.clone().into());
    }
    if let Some(node) = notes.excerpted_mail {
        details.insert("excerptedMail".into(), node.to_string().into());
    }
    details.into()
}

fn custom(kind: &str, data: Option<Value>) -> (&'static str, Vec<(&'static str, Value)>) {
    let mut fields = vec![("customType", kind.to_owned().into())];
    if let Some(data) = data {
        fields.push(("data", data));
    }
    ("custom", fields)
}

fn imported(metadata: &ImportedMetadata) -> (&'static str, Vec<(&'static str, Value)>) {
    match metadata {
        ImportedMetadata::Model { provider, model } => (
            "model_change",
            vec![
                ("provider", provider.clone().into()),
                ("modelId", model.clone().into()),
            ],
        ),
        ImportedMetadata::Reasoning { level } => (
            "thinking_level_change",
            vec![("thinkingLevel", level.clone().into())],
        ),
        ImportedMetadata::Name { name } => ("session_info", vec![("name", name.clone().into())]),
        ImportedMetadata::Label { target, label } => (
            "label",
            vec![
                ("targetId", target.to_string().into()),
                ("label", label.clone().into()),
            ],
        ),
        ImportedMetadata::Usage(tokens) => (
            "usage",
            vec![("kind", "imported".into()), ("usage", usage(tokens, true))],
        ),
        ImportedMetadata::Custom { kind } => custom(kind, None),
        ImportedMetadata::ExcludedShell => custom("quip.excluded_shell", None),
        ImportedMetadata::EmptyBranchSummary => custom("quip.empty_branch_summary", None),
    }
}

/// Answered messages remain visible until the tool group closes. Exclude
/// them from editable pending lists in both snapshots and notifications.
pub(crate) fn queue(inputs: Vec<quip_types::QueuedInputPreview>) -> Value {
    let mut steering = vec![];
    let mut later = vec![];
    let mut dialogue = vec![];
    for input in inputs {
        if let Some(reply) = input.reply_during_tool {
            dialogue.push(json!({"id": input.id, "preview": input.preview, "reply": reply}));
        } else if input.kind == quip_types::QueuedInputKind::Steering {
            steering.push(input.preview);
        } else {
            later.push(input.preview);
        }
    }
    let mut queue = json!({"steering": steering, "followUp": later});
    if !dialogue.is_empty() {
        queue["toolDialogue"] = Value::Array(dialogue);
    }
    queue
}

#[cfg(test)]
#[path = "shape_tests.rs"]
mod tests;
