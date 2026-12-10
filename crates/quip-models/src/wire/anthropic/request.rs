//! The Messages request a `CompletionRequest` becomes (EP §5.2.1-§5.2.3,
//! §5.4.3).
//!
//! - Leading system messages are joined into one cached `system` block; a
//!   later one becomes a `[System note]` text block at the end of the next
//!   user-role message.
//! - Assistant parts keep their order. Thinking is sent only with a seal
//!   from this endpoint, byte-exact; any other thinking is left out.
//! - Consecutive tool results become one user message of `tool_result`
//!   blocks, which always lead their message.
//! - Same-role messages merge, empty text is dropped, an assistant message
//!   with no text or tool call is dropped, and the request starts with a
//!   user message and never ends with an assistant one.
//! - Call ids and history tool names the API would refuse are replaced by
//!   stable hashes, so a `tool_use` and its `tool_result` always agree.
//! - Betas are sent only with the field that needs them. Sampling is never
//!   sent.

use super::memory::{SealMemory, seal_key};
use super::model::{Thinking, ThinkingDisplay};
use crate::{
    AssistantPart, CompletionRequest, ErrorKind, ImageSource, ModelError, RequestMessage, Result,
    StreamLimits, UserContent,
    external::http::EndpointKey,
    request::{decode_data_url, encode_bounded, validate_media_type},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use quip_external_config::claude::knobs::CacheTtl;
use quip_types::{ReasoningSeal, SealFamily, SealKind};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::borrow::Cow;

/// `anthropic-version` on every request, the version Claude Code sends.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
/// With `context_management`.
pub const CONTEXT_MANAGEMENT_BETA: &str = "context-management-2025-06-27";
/// With `thinking.block_binding`.
pub const BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";
/// With budget thinking, so thinking can follow tool results.
pub const INTERLEAVED_BETA: &str = "interleaved-thinking-2025-05-14";
/// The smallest thinking budget the API takes.
pub const MIN_BUDGET_TOKENS: u64 = 1_024;
/// The prefix that marks a failed tool's result.
pub const TOOL_ERROR_PREFIX: &str = "Tool reported an error:";
/// What a later system message's text block starts with.
pub const SYSTEM_NOTE_PREFIX: &str = "[System note]\n";
/// Text for a user message that would otherwise be empty.
pub const NO_CONTENT: &str = "(no content)";

/// Everything a request needs beyond the conversation.
#[derive(Clone, Debug)]
pub struct RequestPlan<'a> {
    /// The wire model id.
    pub model: &'a str,
    /// Seals from this endpoint are replayed; others are left out.
    pub endpoint: &'a EndpointKey,
    pub thinking: &'a Thinking,
    pub display: ThinkingDisplay,
    /// Send `thinking.block_binding` (the preserved-thinking set).
    pub block_binding: bool,
    /// Send `context_management` with `clear_thinking_20251015`.
    pub context_management: bool,
    /// The cache TTL, or `None` with prompt caching off.
    pub cache: Option<CacheTtl>,
    /// `max_tokens` (EP §5.7).
    pub max_tokens: u64,
    /// `ANTHROPIC_BETAS`, sent after Quip's.
    pub extra_betas: &'a [String],
    /// Leave every seal out (the strip-and-retry request, §5.4.3).
    pub strip_seals: bool,
    /// The chat's rejected seals, left out of every request.
    pub seals: Option<&'a SealMemory>,
    /// Whether the model takes images.
    pub images: bool,
    pub limits: &'a StreamLimits,
}

/// A built request.
#[derive(Clone, Debug)]
pub struct MessagesRequest {
    /// The JSON body with `stream: true`.
    pub body: Value,
    /// The `anthropic-beta` values, in order, without duplicates.
    pub betas: Vec<String>,
    /// Whether the body replays at least one seal.
    pub carries_seals: bool,
    /// The `seal_key` of each seal the body replays.
    pub seals: Vec<u64>,
}

impl MessagesRequest {
    /// The body for `POST /v1/messages`, within the request byte limit.
    pub fn encode(&self, limits: &StreamLimits) -> Result<Vec<u8>> {
        encode_bounded(&self.body, limits.request_bytes)
    }

    /// The body for `POST /v1/messages/count_tokens`: the same request
    /// without `max_tokens`, `stream` or the top-level `cache_control`.
    pub fn count_tokens_body(&self, limits: &StreamLimits) -> Result<Vec<u8>> {
        let mut body = self.body.clone();
        if let Some(object) = body.as_object_mut() {
            object.remove("max_tokens");
            object.remove("stream");
            object.remove("cache_control");
        }
        encode_bounded(&body, limits.request_bytes)
    }

    /// The `anthropic-beta` header value, `None` without betas.
    pub fn beta_header(&self) -> Option<String> {
        (!self.betas.is_empty()).then(|| self.betas.join(","))
    }
}

/// Builds the Messages request for `request`.
pub fn build(request: &CompletionRequest, plan: &RequestPlan<'_>) -> Result<MessagesRequest> {
    let cache_control = plan.cache.map(cache_control);
    let mut betas: Vec<String> = Vec::new();
    let mut body = Map::new();
    body.insert("model".into(), json!(plan.model));
    body.insert("max_tokens".into(), json!(plan.max_tokens));
    body.insert("stream".into(), json!(true));

    let leading = request
        .messages
        .iter()
        .take_while(|message| matches!(message, RequestMessage::System { .. }))
        .count();
    let system = request.messages[..leading]
        .iter()
        .filter_map(|message| match message {
            RequestMessage::System { content } => Some(content.as_str()),
            _ => None,
        })
        .filter(|content| !content.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    if !system.is_empty() {
        let mut block = json!({"type": "text", "text": system});
        if let Some(cache) = &cache_control {
            block["cache_control"] = cache.clone();
        }
        body.insert("system".into(), json!([block]));
    }

    if !request.tools.is_empty() {
        let count = request.tools.len();
        let tools = request
            .tools
            .iter()
            .enumerate()
            .map(|(index, tool)| {
                let mut value = json!({
                    "name": tool.name,
                    "description": tool.description,
                    "input_schema": tool.parameters,
                });
                if index + 1 == count
                    && let Some(cache) = &cache_control
                {
                    value["cache_control"] = cache.clone();
                }
                value
            })
            .collect::<Vec<_>>();
        body.insert("tools".into(), Value::Array(tools));
    }

    match plan.thinking {
        Thinking::Off => {}
        Thinking::Adaptive { effort } => {
            let mut thinking = json!({"type": "adaptive", "display": plan.display.as_str()});
            if plan.block_binding {
                thinking["block_binding"] = json!({"prefix_mismatch_behavior": "drop_block"});
                betas.push(BINDING_BETA.into());
            }
            body.insert("thinking".into(), thinking);
            if let Some(effort) = effort {
                body.insert("output_config".into(), json!({"effort": effort}));
            }
        }
        Thinking::Budget { budget_tokens } => {
            let budget = (*budget_tokens).min(plan.max_tokens.saturating_sub(1));
            if budget >= MIN_BUDGET_TOKENS {
                let mut thinking = json!({"type": "enabled", "budget_tokens": budget});
                if plan.block_binding {
                    thinking["block_binding"] = json!({"prefix_mismatch_behavior": "drop_block"});
                    betas.push(BINDING_BETA.into());
                }
                body.insert("thinking".into(), thinking);
                betas.push(INTERLEAVED_BETA.into());
            }
        }
    }
    if plan.context_management && body.contains_key("thinking") {
        body.insert(
            "context_management".into(),
            json!({"edits": [{"type": "clear_thinking_20251015", "keep": "all"}]}),
        );
        betas.insert(0, CONTEXT_MANAGEMENT_BETA.into());
    }
    if let Some(cache) = &cache_control {
        body.insert("cache_control".into(), cache.clone());
    }

    let mut builder = Messages::new(plan);
    for message in &request.messages[leading..] {
        builder.push(message)?;
    }
    let (messages, carries_seals, seals) = builder.finish();
    body.insert("messages".into(), Value::Array(messages));

    for beta in plan.extra_betas {
        let beta = beta.trim();
        if !beta.is_empty() && !betas.iter().any(|known| known == beta) {
            betas.push(beta.to_owned());
        }
    }
    Ok(MessagesRequest {
        body: Value::Object(body),
        betas,
        carries_seals,
        seals,
    })
}

fn cache_control(ttl: CacheTtl) -> Value {
    match ttl {
        CacheTtl::FiveMinutes => json!({"type": "ephemeral"}),
        CacheTtl::OneHour => json!({"type": "ephemeral", "ttl": "1h"}),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    User,
    Assistant,
}

/// The wire messages, merged by role as they are built.
struct Messages<'a> {
    plan: &'a RequestPlan<'a>,
    messages: Vec<(Role, Vec<Value>)>,
    /// Later system messages waiting for the next user-role message.
    notes: Vec<String>,
    carries_seals: bool,
    seals: Vec<u64>,
    images: usize,
}

impl<'a> Messages<'a> {
    fn new(plan: &'a RequestPlan<'a>) -> Self {
        Self {
            plan,
            messages: Vec::new(),
            notes: Vec::new(),
            carries_seals: false,
            seals: Vec::new(),
            images: 0,
        }
    }

    fn push(&mut self, message: &RequestMessage) -> Result<()> {
        match message {
            RequestMessage::System { content } => {
                if !content.trim().is_empty() {
                    self.notes.push(content.clone());
                }
            }
            RequestMessage::User { content } => {
                let mut blocks = Vec::with_capacity(content.len());
                for part in content {
                    match part {
                        UserContent::Text(text) => {
                            if !text.trim().is_empty() {
                                blocks.push(json!({"type": "text", "text": text}));
                            }
                        }
                        UserContent::Image(image) => blocks.push(self.image(image)?),
                    }
                }
                if blocks.is_empty() {
                    blocks.push(json!({"type": "text", "text": NO_CONTENT}));
                }
                self.user(blocks);
            }
            RequestMessage::Assistant { parts } => {
                let mut blocks = Vec::with_capacity(parts.len());
                let mut answer = false;
                for part in parts {
                    match part {
                        AssistantPart::Thinking { text, seal } => {
                            if let Some(block) = self.thinking(text, seal.as_deref()) {
                                blocks.push(block);
                            }
                        }
                        AssistantPart::Text(text) => {
                            if !text.trim().is_empty() {
                                blocks.push(json!({"type": "text", "text": text}));
                                answer = true;
                            }
                        }
                        AssistantPart::ToolCall(call) => {
                            let input = if call.arguments.is_object() {
                                call.arguments.clone()
                            } else {
                                json!({})
                            };
                            blocks.push(json!({
                                "type": "tool_use",
                                "id": wire_call_id(&call.id),
                                "name": wire_tool_name(&call.name),
                                "input": input,
                            }));
                            answer = true;
                        }
                    }
                }
                // Thinking alone is no answer: the API wants text or a tool
                // call to close an assistant turn.
                if answer {
                    self.append(Role::Assistant, blocks);
                }
            }
            RequestMessage::Tool {
                call_id,
                content,
                images,
            } => {
                let mut result = Vec::with_capacity(images.len() + 1);
                if !content.trim().is_empty() {
                    result.push(json!({"type": "text", "text": content}));
                }
                for image in images {
                    result.push(self.image(image)?);
                }
                let mut block = json!({
                    "type": "tool_result",
                    "tool_use_id": wire_call_id(call_id),
                });
                if !result.is_empty() {
                    block["content"] = Value::Array(result);
                }
                if content.trim_start().starts_with(TOOL_ERROR_PREFIX) {
                    block["is_error"] = json!(true);
                }
                self.user(vec![block]);
            }
        }
        Ok(())
    }

    /// A user-role message, with any waiting system notes after its blocks.
    fn user(&mut self, mut blocks: Vec<Value>) {
        for note in self.notes.drain(..) {
            blocks.push(json!({"type": "text", "text": format!("{SYSTEM_NOTE_PREFIX}{note}")}));
        }
        self.append(Role::User, blocks);
    }

    fn append(&mut self, role: Role, blocks: Vec<Value>) {
        match self.messages.last_mut() {
            Some((last, content)) if *last == role => content.extend(blocks),
            _ => self.messages.push((role, blocks)),
        }
    }

    /// A sealed thinking block from this endpoint, byte-exact; `None` for
    /// any other thinking.
    fn thinking(&mut self, text: &str, seal: Option<&ReasoningSeal>) -> Option<Value> {
        let seal = seal?;
        if self.plan.strip_seals
            || self
                .plan
                .seals
                .is_some_and(|seals| seals.is_stale(&seal.payload))
            || seal.family != SealFamily::Anthropic
            || seal.endpoint != self.plan.endpoint.as_str()
            || seal.payload.is_empty()
        {
            return None;
        }
        let block = match seal.kind {
            SealKind::Signature => {
                json!({"type": "thinking", "thinking": text, "signature": seal.payload})
            }
            SealKind::Redacted => json!({"type": "redacted_thinking", "data": seal.payload}),
            SealKind::Encrypted | SealKind::Unknown => return None,
        };
        self.carries_seals = true;
        self.seals.push(seal_key(&seal.payload));
        Some(block)
    }

    fn image(&mut self, image: &ImageSource) -> Result<Value> {
        if !self.plan.images {
            return Err(ModelError::new(
                ErrorKind::InvalidRequest,
                "this model doesn't take images",
            ));
        }
        if self.images >= self.plan.limits.images {
            return Err(ModelError::new(
                ErrorKind::LimitExceeded,
                "too many images in one request",
            ));
        }
        self.images += 1;
        let (media_type, data): (Cow<'_, str>, String) = match image {
            ImageSource::Inline { media_type, bytes } => {
                validate_media_type(media_type)?;
                if bytes.is_empty() || bytes.len() > self.plan.limits.image_bytes {
                    return Err(ModelError::new(
                        ErrorKind::LimitExceeded,
                        "image exceeds the configured byte limit or is empty",
                    ));
                }
                (Cow::Borrowed(media_type), STANDARD.encode(bytes))
            }
            ImageSource::DataUrl(url) => {
                decode_data_url(url, self.plan.limits)?;
                let (header, data) = url
                    .strip_prefix("data:")
                    .and_then(|rest| rest.split_once(','))
                    .unwrap_or_default();
                let media_type = header.strip_suffix(";base64").unwrap_or(header);
                (Cow::Owned(media_type.to_owned()), data.to_owned())
            }
        };
        Ok(json!({
            "type": "image",
            "source": {"type": "base64", "media_type": media_type, "data": data},
        }))
    }

    fn finish(mut self) -> (Vec<Value>, bool, Vec<u64>) {
        if !self.notes.is_empty() {
            self.user(Vec::new());
        }
        // Prefill is a 400: a trailing assistant message is left out.
        while self
            .messages
            .last()
            .is_some_and(|(role, _)| *role == Role::Assistant)
        {
            self.messages.pop();
        }
        if self
            .messages
            .first()
            .is_none_or(|(role, _)| *role == Role::Assistant)
        {
            self.messages.insert(
                0,
                (
                    Role::User,
                    vec![json!({"type": "text", "text": NO_CONTENT})],
                ),
            );
        }
        let carries_seals = self.carries_seals
            && self.messages.iter().any(|(role, blocks)| {
                *role == Role::Assistant
                    && blocks.iter().any(|block| {
                        matches!(
                            block["type"].as_str(),
                            Some("thinking" | "redacted_thinking")
                        )
                    })
            });
        let messages = self
            .messages
            .into_iter()
            .map(|(role, mut blocks)| {
                if role == Role::User {
                    // Tool results lead their message.
                    blocks.sort_by_key(|block| block["type"] != "tool_result");
                }
                let role = match role {
                    Role::User => "user",
                    Role::Assistant => "assistant",
                };
                json!({"role": role, "content": blocks})
            })
            .collect();
        (messages, carries_seals, self.seals)
    }
}

/// Whether the Messages API takes `value` as a `tool_use` id.
pub fn valid_wire_call_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// The call id on the wire: the id itself when the API takes it, else `q_`
/// and the first 26 characters of the base32 SHA-256 of the id (§5.4.3).
pub fn wire_call_id(id: &str) -> Cow<'_, str> {
    if valid_wire_call_id(id) {
        return Cow::Borrowed(id);
    }
    let digest = Sha256::digest(id.as_bytes());
    let mut encoded = base32(&digest);
    encoded.truncate(26);
    Cow::Owned(format!("q_{encoded}"))
}

/// A history tool name on the wire: the name itself when the API takes it,
/// else `t_` and the first 16 hex characters of its SHA-256.
pub fn wire_tool_name(name: &str) -> Cow<'_, str> {
    if valid_wire_call_id(name) {
        return Cow::Borrowed(name);
    }
    let digest = Sha256::digest(name.as_bytes());
    let mut hex = String::with_capacity(18);
    hex.push_str("t_");
    for byte in &digest[..8] {
        hex.push_str(&format!("{byte:02x}"));
    }
    Cow::Owned(hex)
}

/// RFC 4648 base32, upper case, without padding.
fn base32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut out = String::with_capacity(bytes.len().div_ceil(5) * 8);
    let mut buffer = 0u32;
    let mut bits = 0;
    for byte in bytes {
        buffer = (buffer << 8) | u32::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[((buffer >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(ALPHABET[((buffer << (5 - bits)) & 31) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests;
