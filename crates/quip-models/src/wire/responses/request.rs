//! The Responses request a `CompletionRequest` becomes (EP §5.3.1, §5.4.3).
//!
//! - Leading system messages are joined into `instructions`; a later one
//!   becomes a `developer` message at its place.
//! - Assistant parts keep their order as input items: replayable reasoning,
//!   then `message` and `function_call` items as the model produced them.
//!   Reasoning is replayed only with an `encrypted` seal from this endpoint
//!   and this model, byte-exact with its item id and summary parts, and
//!   only before a message or call of the same turn, as the API returned
//!   it; any other thinking is left out.
//! - A message keeps the `phase` its item had (`commentary` for a preamble,
//!   `final_answer`), as Codex sends it back: without it the model
//!   can take an earlier preamble for a final answer. A message's or call's
//!   own item id goes back, with `status: "completed"`, only when the
//!   reasoning item that led to it in the same turn is replayed: the API
//!   pairs the ids, so an id whose reasoning is left out stays out too.
//! - A tool result is a `function_call_output` whose `output` is the text,
//!   or, with images, a list of `input_text` and `input_image` parts.
//! - `store` is always false and the encrypted reasoning is always asked
//!   for, so a later request can replay it. Sampling and an output limit are
//!   never sent, as Codex sends none.
//! - Call ids and history tool names the API would refuse become stable
//!   hashes ([`crate::wire::ids`]).
//! - A tool's top-level `oneOf`, `anyOf` or `allOf` is folded into its
//!   schema and description, as for the Messages API ([`crate::wire::tools`]).
//!   Quip still validates a call's arguments against the original schema.

use crate::{
    AssistantPart, CompletionRequest, ErrorKind, ImageSource, ModelError, RequestMessage, Result,
    StreamLimits, UserContent,
    external::http::EndpointKey,
    request::{decode_data_url, encode_bounded, validate_media_type},
    wire::{
        ids::{wire_call_id, wire_tool_name},
        seals::{SealMemory, seal_key},
        tools::api_tool,
    },
};
use base64::{Engine, engine::general_purpose::STANDARD};
use quip_types::{ItemTag, ReasoningSeal, SealFamily, SealKind};
use serde_json::{Map, Value, json};

/// The most input items the Responses API takes in one request.
pub const MAX_INPUT_ITEMS: usize = 16_384;
/// The item count at which a Responses chat compacts (EP §7.4).
pub const COMPACT_AT_ITEMS: usize = 12_000;
/// The `include` value that returns reasoning for replay.
pub const ENCRYPTED_REASONING: &str = "reasoning.encrypted_content";
/// Text for a user message that would otherwise be empty.
pub const NO_CONTENT: &str = "(no content)";
/// The longest output item id replayed; a longer or odd one is left out of
/// the item.
const MAX_ITEM_ID_CHARS: usize = 256;
/// The longest message phase kept.
const MAX_PHASE_CHARS: usize = 32;

/// Everything a request needs beyond the conversation.
#[derive(Clone, Debug)]
pub struct RequestPlan<'a> {
    /// The wire model id.
    pub model: &'a str,
    /// Seals from this endpoint and model are replayed; others are left out.
    pub endpoint: &'a EndpointKey,
    /// `reasoning.effort`, such as `medium`; none is sent when `None`.
    pub effort: Option<&'a str>,
    /// `reasoning.summary`, such as `auto`; none is sent when `None`.
    pub summary: Option<&'a str>,
    /// `text.verbosity`, such as `low`; none is sent when `None`.
    pub verbosity: Option<&'a str>,
    /// `prompt_cache_key`: the chat's session id.
    pub prompt_cache_key: Option<&'a str>,
    /// Leave every seal out (the strip-and-retry request, EP §5.4.3).
    pub strip_seals: bool,
    /// The chat's rejected seals, left out of every request.
    pub seals: Option<&'a SealMemory>,
    /// Whether the model takes images.
    pub images: bool,
    pub limits: &'a StreamLimits,
}

/// A built request.
#[derive(Clone, Debug)]
pub struct ResponsesRequest {
    /// The JSON body with `stream: true`.
    pub body: Value,
    /// How many `input` items the body holds.
    pub items: usize,
    /// Whether the body replays at least one reasoning item.
    pub carries_seals: bool,
    /// The `seal_key` of each seal the body replays.
    pub seals: Vec<u64>,
}

impl ResponsesRequest {
    /// The body for `POST <base>/responses`, within the request byte limit.
    pub fn encode(&self, limits: &StreamLimits) -> Result<Vec<u8>> {
        encode_bounded(&self.body, limits.request_bytes)
    }
}

/// The reasoning seal a request replays for `seal`: an `encrypted` seal of
/// the Responses family from this endpoint and model, not stripped or
/// rejected before. Codex 0.175 replays reasoning with its encrypted
/// content to every provider (`core/src/client.rs:1314-1323` clears it only
/// from other items), so the provider's name plays no part.
pub fn replayable<'s>(
    seal: Option<&'s ReasoningSeal>,
    plan: &RequestPlan<'_>,
) -> Option<&'s ReasoningSeal> {
    let seal = seal?;
    let fresh = !plan
        .seals
        .is_some_and(|seals| seals.is_stale(&seal.payload));
    (!plan.strip_seals
        && fresh
        && seal.family == SealFamily::OpenAiResponses
        && seal.kind == SealKind::Encrypted
        && seal.endpoint == plan.endpoint.as_str()
        && seal.model == plan.model
        && !seal.payload.is_empty())
    .then_some(seal)
}

/// How many `input` items [`build`] makes of `request`, without encoding
/// anything: for the item trigger of compaction (EP §7.4).
pub fn count_items(request: &CompletionRequest, plan: &RequestPlan<'_>) -> usize {
    let leading = leading_system(request);
    request.messages[leading..]
        .iter()
        .map(|message| match message {
            RequestMessage::System { content } => usize::from(!content.trim().is_empty()),
            RequestMessage::User { .. } | RequestMessage::Tool { .. } => 1,
            RequestMessage::Assistant { parts } => {
                let (mut items, mut reasoning) = (0, 0);
                for part in parts {
                    match part {
                        AssistantPart::Thinking { seal, .. } => {
                            reasoning += usize::from(replayable(seal.as_deref(), plan).is_some());
                        }
                        AssistantPart::Text { text, .. } if text.trim().is_empty() => {}
                        AssistantPart::Text { .. } | AssistantPart::ToolCall { .. } => {
                            items += reasoning + 1;
                            reasoning = 0;
                        }
                    }
                }
                items
            }
        })
        .sum()
}

fn leading_system(request: &CompletionRequest) -> usize {
    request
        .messages
        .iter()
        .take_while(|message| matches!(message, RequestMessage::System { .. }))
        .count()
}

/// Builds the Responses request for `request`.
pub fn build(request: &CompletionRequest, plan: &RequestPlan<'_>) -> Result<ResponsesRequest> {
    if request.ignore_eos {
        return Err(ModelError::new(
            ErrorKind::InvalidRequest,
            "only llama.cpp can generate past the end-of-sequence token",
        ));
    }
    let leading = leading_system(request);
    let instructions = request.messages[..leading]
        .iter()
        .filter_map(|message| match message {
            RequestMessage::System { content } => Some(content.as_str()),
            _ => None,
        })
        .filter(|content| !content.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");

    let mut builder = Items::new(plan);
    for message in &request.messages[leading..] {
        builder.push(message)?;
    }
    let Items {
        items,
        carries_seals,
        seals,
        ..
    } = builder;

    let mut body = Map::new();
    body.insert("model".into(), json!(plan.model));
    if !instructions.is_empty() {
        body.insert("instructions".into(), json!(instructions));
    }
    let count = items.len();
    body.insert("input".into(), Value::Array(items));
    if !request.tools.is_empty() {
        let tools = request
            .tools
            .iter()
            .map(|tool| {
                let tool = api_tool(tool);
                json!({
                    "type": "function",
                    "name": tool.name,
                    "description": tool.description,
                    "strict": false,
                    "parameters": tool.parameters,
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
        body.insert("tool_choice".into(), json!("auto"));
        body.insert("parallel_tool_calls".into(), json!(true));
    }
    if plan.effort.is_some() || plan.summary.is_some() {
        let mut reasoning = Map::new();
        if let Some(effort) = plan.effort {
            reasoning.insert("effort".into(), json!(effort));
        }
        if let Some(summary) = plan.summary {
            reasoning.insert("summary".into(), json!(summary));
        }
        body.insert("reasoning".into(), Value::Object(reasoning));
    }
    body.insert("store".into(), json!(false));
    body.insert("stream".into(), json!(true));
    body.insert("include".into(), json!([ENCRYPTED_REASONING]));
    if let Some(key) = plan.prompt_cache_key {
        body.insert("prompt_cache_key".into(), json!(key));
    }
    if let Some(verbosity) = plan.verbosity {
        body.insert("text".into(), json!({"verbosity": verbosity}));
    }
    Ok(ResponsesRequest {
        body: Value::Object(body),
        items: count,
        carries_seals,
        seals,
    })
}

/// The input items, built in order.
struct Items<'a> {
    plan: &'a RequestPlan<'a>,
    items: Vec<Value>,
    carries_seals: bool,
    seals: Vec<u64>,
    images: usize,
}

impl<'a> Items<'a> {
    fn new(plan: &'a RequestPlan<'a>) -> Self {
        Self {
            plan,
            items: Vec::new(),
            carries_seals: false,
            seals: Vec::new(),
            images: 0,
        }
    }

    fn push(&mut self, message: &RequestMessage) -> Result<()> {
        match message {
            RequestMessage::System { content } => {
                if !content.trim().is_empty() {
                    self.items.push(json!({
                        "type": "message",
                        "role": "developer",
                        "content": [{"type": "input_text", "text": content}],
                    }));
                }
            }
            RequestMessage::User { content } => {
                let mut parts = Vec::with_capacity(content.len());
                for part in content {
                    match part {
                        UserContent::Text(text) => {
                            if !text.trim().is_empty() {
                                parts.push(json!({"type": "input_text", "text": text}));
                            }
                        }
                        UserContent::Image(image) => parts.push(self.image(image)?),
                    }
                }
                if parts.is_empty() {
                    parts.push(json!({"type": "input_text", "text": NO_CONTENT}));
                }
                self.items.push(json!({
                    "type": "message",
                    "role": "user",
                    "content": parts,
                }));
            }
            RequestMessage::Assistant { parts } => {
                // Reasoning waits for the item it led to: one followed by
                // nothing is left out (see [`count_items`]).
                let mut reasoning = Vec::new();
                // Whether the reasoning that led to the next items is
                // replayed, which their ids go back with.
                let mut paired = false;
                for part in parts {
                    let item = match part {
                        AssistantPart::Thinking { seal, .. } => {
                            let seal = replayable(seal.as_deref(), self.plan);
                            paired = seal.is_some();
                            reasoning.extend(seal);
                            continue;
                        }
                        AssistantPart::Text { text, item } => {
                            if text.trim().is_empty() {
                                continue;
                            }
                            let mut message = output_item("message", item.as_deref(), paired);
                            message.insert("role".into(), json!("assistant"));
                            let content = replay_field(item.as_deref(), self.plan)
                                .filter(Value::is_array)
                                .unwrap_or_else(|| json!([{"type": "output_text", "text": text}]));
                            message.insert("content".into(), content);
                            if let Some(phase) = item
                                .as_deref()
                                .and_then(|item| item.phase.as_deref())
                                .filter(|phase| plain_phase(phase))
                            {
                                message.insert("phase".into(), json!(phase));
                            }
                            Value::Object(message)
                        }
                        AssistantPart::ToolCall { call, item } => {
                            let arguments = match replay_field(item.as_deref(), self.plan) {
                                Some(Value::String(raw)) => raw,
                                _ => tool_arguments(&call.arguments),
                            };
                            let mut function =
                                output_item("function_call", item.as_deref(), paired);
                            function.insert("call_id".into(), json!(wire_call_id(&call.id)));
                            function.insert("name".into(), json!(wire_tool_name(&call.name)));
                            function.insert("arguments".into(), json!(arguments));
                            Value::Object(function)
                        }
                    };
                    for seal in reasoning.drain(..) {
                        self.items.push(reasoning_item(seal));
                        self.carries_seals = true;
                        self.seals.push(seal_key(&seal.payload));
                    }
                    self.items.push(item);
                }
            }
            // Images stay in the output after its text, wrapped or not, so a
            // frame for images sent apart is not needed here.
            RequestMessage::Tool {
                call_id,
                content,
                images,
                ..
            } => {
                let output = if images.is_empty() {
                    json!(content)
                } else {
                    let mut parts = Vec::with_capacity(images.len() + 1);
                    if !content.is_empty() {
                        parts.push(json!({"type": "input_text", "text": content}));
                    }
                    for image in images {
                        parts.push(self.image(image)?);
                    }
                    Value::Array(parts)
                };
                self.items.push(json!({
                    "type": "function_call_output",
                    "call_id": wire_call_id(call_id),
                    "output": output,
                }));
            }
        }
        Ok(())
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
        let url = match image {
            ImageSource::Inline { media_type, bytes } => {
                validate_media_type(media_type)?;
                if bytes.is_empty() || bytes.len() > self.plan.limits.image_bytes {
                    return Err(ModelError::new(
                        ErrorKind::LimitExceeded,
                        "image exceeds the configured byte limit or is empty",
                    ));
                }
                format!("data:{media_type};base64,{}", STANDARD.encode(bytes))
            }
            ImageSource::DataUrl(url) => {
                decode_data_url(url, self.plan.limits)?;
                url.clone()
            }
        };
        Ok(json!({"type": "input_image", "image_url": url, "detail": "auto"}))
    }
}

/// A call's arguments as Quip sends them: the object, compact, or `{}`.
pub(crate) fn tool_arguments(arguments: &Value) -> String {
    if arguments.is_object() {
        arguments.to_string()
    } else {
        "{}".to_owned()
    }
}

/// The field an item tag's replay record holds (CP §6.3), when this request
/// may send it: the record is from this endpoint and model, and seals
/// aren't stripped. Only a Codex pipe's items carry one, under the pipe's
/// endpoint key, so no direct request ever matches.
fn replay_field(item: Option<&ItemTag>, plan: &RequestPlan<'_>) -> Option<Value> {
    let replay = item?.replay.as_deref()?;
    if plan.strip_seals || replay.endpoint != plan.endpoint.as_str() || replay.model != plan.model {
        return None;
    }
    serde_json::from_str(&replay.raw).ok()
}

/// A reasoning item exactly as the response returned it: its id, its
/// summary parts and its encrypted content.
fn reasoning_item(seal: &ReasoningSeal) -> Value {
    let mut item = Map::new();
    item.insert("type".into(), json!("reasoning"));
    if let Some(id) = seal.item_id.as_deref().filter(|id| plain_item_id(id)) {
        item.insert("id".into(), json!(id));
    }
    let summary = seal
        .summary
        .iter()
        .map(|text| json!({"type": "summary_text", "text": text}))
        .collect();
    item.insert("summary".into(), Value::Array(summary));
    item.insert("encrypted_content".into(), json!(seal.payload));
    Value::Object(item)
}

/// The start of a `message` or `function_call` item: its type, then its id
/// and `status: "completed"` when `paired`, that is when the reasoning that
/// led to it is replayed and the item kept a plain id.
fn output_item(kind: &str, item: Option<&ItemTag>, paired: bool) -> Map<String, Value> {
    let mut output = Map::new();
    output.insert("type".into(), json!(kind));
    if let Some(id) = item
        .and_then(|item| item.id.as_deref())
        .filter(|id| paired && plain_item_id(id))
    {
        output.insert("id".into(), json!(id));
        output.insert("status".into(), json!("completed"));
    }
    output
}

/// A message phase as the API names them, such as `commentary` or
/// `final_answer`: lower-case letters and `_`.
pub(crate) fn plain_phase(phase: &str) -> bool {
    !phase.is_empty()
        && phase.len() <= MAX_PHASE_CHARS
        && phase.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
}

/// An item id as the API issues them, such as `rs_68ad…`.
pub(crate) fn plain_item_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ITEM_ID_CHARS
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

#[cfg(test)]
mod tests;
