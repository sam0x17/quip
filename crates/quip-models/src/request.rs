use crate::{
    ErrorKind, ModelError, ProviderProfile, ProviderProtocol, Result, StreamLimits, ToolCall,
    catalog::{ReasoningLevel, Sampling},
    types::{valid_tool_call_id, valid_tool_name},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use quip_types::ToolDefinition;
use serde::Serialize;
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fmt, io,
};

/// A projected conversation. The caller resolves stored attachments into image
/// bytes or prepared data URLs; the provider never reads attachment paths.
#[derive(Clone, Debug, Default)]
pub struct CompletionRequest {
    pub messages: Vec<RequestMessage>,
    pub tools: Vec<ToolDefinition>,
    pub reasoning: Option<ReasoningLevel>,
    pub sampling: Option<Sampling>,
    pub max_output_tokens: Option<u32>,
}

#[derive(Clone, Debug)]
pub enum RequestMessage {
    System {
        content: String,
    },
    User {
        content: Vec<UserContent>,
    },
    Assistant {
        text: String,
        thinking: Option<String>,
        tool_calls: Vec<ToolCall>,
    },
    Tool {
        call_id: String,
        content: String,
        images: Vec<ImageSource>,
    },
}

impl RequestMessage {
    pub fn user(text: impl Into<String>) -> Self {
        Self::User {
            content: vec![UserContent::Text(text.into())],
        }
    }

    pub fn system(text: impl Into<String>) -> Self {
        Self::System {
            content: text.into(),
        }
    }

    pub fn tool(call_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self::Tool {
            call_id: call_id.into(),
            content: text.into(),
            images: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub enum UserContent {
    Text(String),
    Image(ImageSource),
}

#[derive(Clone)]
pub enum ImageSource {
    Inline {
        media_type: String,
        bytes: Vec<u8>,
    },
    /// Only inline `data:image/...;base64,...` URLs are accepted. Remote URLs
    /// would introduce provider-dependent fetching and credential handling.
    DataUrl(String),
}

impl fmt::Debug for ImageSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Inline { bytes, .. } => f
                .debug_struct("InlineImage")
                .field("byte_length", &bytes.len())
                .finish_non_exhaustive(),
            Self::DataUrl(value) => f
                .debug_struct("ImageDataUrl")
                .field("byte_length", &value.len())
                .finish_non_exhaustive(),
        }
    }
}

#[derive(Serialize)]
struct WireRequest<'a> {
    model: &'a str,
    messages: Vec<WireMessage<'a>>,
    stream: bool,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<WireToolDefinition<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_format: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chat_template_kwargs: Option<LlamaTemplateKwargs>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_k: Option<u32>,
}

#[derive(Serialize)]
struct LlamaTemplateKwargs {
    enable_thinking: bool,
}

#[derive(Serialize)]
struct TokenizeWireRequest<'a> {
    model: &'a str,
    messages: Vec<WireMessage<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<WireToolDefinition<'a>>>,
    add_generation_prompt: bool,
    continue_final_message: bool,
    add_special_tokens: Option<bool>,
    return_token_strs: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    chat_template_kwargs: Option<TokenizeTemplateKwargs>,
}

#[derive(Serialize)]
struct TokenizeTemplateKwargs {
    reasoning_effort: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    enable_thinking: Option<bool>,
}

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

#[derive(Serialize)]
#[serde(tag = "role", rename_all = "lowercase")]
enum WireMessage<'a> {
    System {
        content: &'a str,
    },
    User {
        content: Vec<WireUserContent<'a>>,
    },
    Assistant {
        content: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_calls: Option<Vec<WireToolCall<'a>>>,
    },
    Tool {
        tool_call_id: &'a str,
        content: WireToolContent<'a>,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
enum WireToolContent<'a> {
    Text(&'a str),
    Parts(Vec<WireUserContent<'a>>),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireUserContent<'a> {
    Text { text: Cow<'a, str> },
    ImageUrl { image_url: WireImageUrl },
}

#[derive(Serialize)]
struct WireImageUrl {
    url: String,
}

#[derive(Serialize)]
struct WireToolDefinition<'a> {
    r#type: &'static str,
    function: &'a ToolDefinition,
}

#[derive(Serialize)]
struct WireToolCall<'a> {
    id: &'a str,
    r#type: &'static str,
    function: WireFunctionCall<'a>,
}

#[derive(Serialize)]
struct WireFunctionCall<'a> {
    name: &'a str,
    arguments: String,
}

pub(crate) fn encode_request(
    request: &CompletionRequest,
    profile: &ProviderProfile,
    limits: &StreamLimits,
) -> Result<Vec<u8>> {
    encode_bounded(
        &prepare_wire(request, profile, limits)?,
        limits.request_bytes,
    )
}

/// Count text and tools with the backend's generation template. The oMLX
/// tokenizer omits image expansion. llama.cpp's projector count is unqualified.
pub(crate) fn encode_tokenize_request(
    request: &CompletionRequest,
    profile: &ProviderProfile,
    limits: &StreamLimits,
) -> Result<Vec<u8>> {
    if request.messages.iter().any(|message| match message {
        RequestMessage::User { content } => content
            .iter()
            .any(|part| matches!(part, UserContent::Image(_))),
        RequestMessage::Tool { images, .. } => !images.is_empty(),
        _ => false,
    }) {
        return Err(ModelError::new(
            ErrorKind::Unsupported,
            "exact token counting does not support image inputs",
        ));
    }
    if profile.protocol == ProviderProtocol::LlamaCpp {
        // /v1/chat/completions/input_tokens calls the same OAI chat parser as
        // generation and returns JSON even when the request specifies stream.
        return encode_request(request, profile, limits);
    }
    let prepared = prepare_wire(request, profile, limits)?;
    let wire = TokenizeWireRequest {
        model: prepared.model,
        messages: prepared.messages,
        tools: prepared.tools,
        add_generation_prompt: true,
        continue_final_message: false,
        add_special_tokens: None,
        return_token_strs: false,
        chat_template_kwargs: prepared.reasoning_effort.map(|reasoning_effort| {
            TokenizeTemplateKwargs {
                reasoning_effort,
                enable_thinking: (reasoning_effort == "off").then_some(false),
            }
        }),
    };
    encode_bounded(&wire, limits.request_bytes)
}

fn prepare_wire<'a>(
    request: &'a CompletionRequest,
    profile: &'a ProviderProfile,
    limits: &StreamLimits,
) -> Result<WireRequest<'a>> {
    if request.messages.is_empty() || profile.model.is_empty() {
        return Err(invalid("a model and at least one message are required"));
    }
    let max_tokens = request
        .max_output_tokens
        .unwrap_or(profile.max_output_tokens);
    if max_tokens == 0 || max_tokens > profile.max_output_tokens {
        return Err(invalid("output token limit exceeds the configured profile"));
    }
    let reasoning = if profile.qwen_reasoning {
        Some(request.reasoning.unwrap_or_default())
    } else if request.reasoning.is_some() {
        return Err(invalid("the endpoint has no configured reasoning support"));
    } else {
        None
    };
    let sampling = request
        .sampling
        .or_else(|| reasoning.map(ReasoningLevel::sampling));
    if let Some(sampling) = sampling {
        validate_sampling(sampling)?;
    }
    if request.tools.len() > limits.tool_calls {
        return Err(exceeded("too many declared tools"));
    }
    if !profile.supports_tools && !request.tools.is_empty() {
        return Err(invalid("the endpoint has no configured tool support"));
    }
    let mut tool_names = BTreeSet::new();
    for tool in &request.tools {
        validate_name(&tool.name)?;
        if !tool.parameters.is_object() || !tool_names.insert(tool.name.as_str()) {
            return Err(invalid(
                "tool definitions require distinct names and object schemas",
            ));
        }
    }

    let mut budget = PreparationBudget {
        remaining: limits.request_bytes,
        images: 0,
    };
    budget.charge(profile.model.len())?;
    let mut messages = Vec::new();
    let mut pending = BTreeMap::new();
    let mut ordered_replies = Vec::new();
    let mut tool_images = Vec::new();
    for message in &request.messages {
        // This also bounds collections of empty messages before allocating wire
        // structures. Prompt and schema strings otherwise remain borrowed.
        budget.charge(64)?;
        if !matches!(message, RequestMessage::Tool { .. }) {
            if !pending.is_empty() {
                return Err(invalid("assistant tool calls must have matching replies"));
            }
            flush_tool_images(&mut messages, &mut tool_images, &mut budget)?;
        }
        match message {
            RequestMessage::System { content } => {
                budget.charge(content.len())?;
                messages.push(WireMessage::System { content });
            }
            RequestMessage::User { content } => {
                let mut parts = Vec::new();
                for part in content {
                    budget.charge(32)?;
                    match part {
                        UserContent::Text(text) if !text.is_empty() => {
                            budget.charge(text.len())?;
                            parts.push(WireUserContent::Text { text: text.into() });
                        }
                        UserContent::Text(_) => {}
                        UserContent::Image(image) => {
                            parts.push(prepare_image(image, profile, limits, &mut budget)?);
                        }
                    }
                }
                if parts.is_empty() {
                    return Err(invalid("user messages must contain text or an image"));
                }
                messages.push(WireMessage::User { content: parts });
            }
            RequestMessage::Assistant {
                text,
                thinking,
                tool_calls,
            } => {
                budget.charge(text.len())?;
                let thinking = thinking.as_deref().filter(|value| !value.is_empty());
                if let Some(thinking) = thinking {
                    if !profile.qwen_reasoning {
                        return Err(invalid(
                            "the endpoint has no configured reasoning replay support",
                        ));
                    }
                    budget.charge(thinking.len())?;
                }
                if text.is_empty() && tool_calls.is_empty() {
                    return Err(invalid(
                        "assistant messages must contain text or tool calls",
                    ));
                }
                if tool_calls.len() > limits.tool_calls {
                    return Err(exceeded("too many tool calls in an assistant message"));
                }
                if !profile.supports_tools && !tool_calls.is_empty() {
                    return Err(invalid("the endpoint has no configured tool support"));
                }
                let mut calls = Vec::new();
                for (position, call) in tool_calls.iter().enumerate() {
                    validate_name(&call.name)?;
                    validate_call_id(&call.id)?;
                    if pending.insert(call.id.as_str(), position).is_some()
                        || !call.arguments.is_object()
                    {
                        return Err(invalid(
                            "tool calls require distinct IDs and object arguments",
                        ));
                    }
                    budget.charge(128)?;
                    budget.charge(call.id.len())?;
                    budget.charge(call.name.len())?;
                    let arguments = encode_bounded(
                        &call.arguments,
                        limits.tool_argument_bytes.min(budget.remaining),
                    )?;
                    budget.charge(arguments.len())?;
                    calls.push(WireToolCall {
                        id: &call.id,
                        r#type: "function",
                        function: WireFunctionCall {
                            name: &call.name,
                            arguments: String::from_utf8(arguments)
                                .map_err(|_| invalid("tool arguments are not valid UTF-8"))?,
                        },
                    });
                }
                messages.push(WireMessage::Assistant {
                    content: (!text.is_empty()).then_some(text),
                    reasoning_content: thinking,
                    tool_calls: (!calls.is_empty()).then_some(calls),
                });
            }
            RequestMessage::Tool {
                call_id,
                content,
                images,
            } => {
                if !profile.supports_tools {
                    return Err(invalid("the endpoint has no configured tool support"));
                }
                let position = pending
                    .remove(call_id.as_str())
                    .ok_or_else(|| invalid("tool reply does not match a pending assistant call"))?;
                budget.charge(content.len())?;
                let text = if !content.trim().is_empty() {
                    content
                } else if images.is_empty() {
                    "(no tool output)"
                } else {
                    "(see attached image)"
                };
                if profile.protocol == ProviderProtocol::LlamaCpp {
                    let content = if images.is_empty() {
                        WireToolContent::Text(text)
                    } else {
                        let mut parts = Vec::new();
                        if !content.trim().is_empty() {
                            budget.charge(32)?;
                            parts.push(WireUserContent::Text {
                                text: content.into(),
                            });
                        }
                        for image in images {
                            budget.charge(32)?;
                            parts.push(prepare_image(image, profile, limits, &mut budget)?);
                        }
                        WireToolContent::Parts(parts)
                    };
                    ordered_replies.push((
                        position,
                        WireMessage::Tool {
                            tool_call_id: call_id,
                            content,
                        },
                    ));
                    if pending.is_empty() {
                        // llama.cpp collects media before the Qwen4 template
                        // reorders replies. Send files and markers in call order.
                        ordered_replies.sort_unstable_by_key(|(position, _)| *position);
                        messages.extend(ordered_replies.drain(..).map(|(_, reply)| reply));
                    }
                    continue;
                }
                messages.push(WireMessage::Tool {
                    tool_call_id: call_id,
                    content: WireToolContent::Text(text),
                });
                if !images.is_empty() {
                    budget.charge(32 + "Images from tool call ".len() + call_id.len() + 1)?;
                    tool_images.push(WireUserContent::Text {
                        text: format!("Images from tool call {call_id}:").into(),
                    });
                }
                for image in images {
                    budget.charge(32)?;
                    tool_images.push(prepare_image(image, profile, limits, &mut budget)?);
                }
            }
        }
    }
    if !pending.is_empty() {
        return Err(invalid("assistant tool calls must have matching replies"));
    }
    flush_tool_images(&mut messages, &mut tool_images, &mut budget)?;

    Ok(WireRequest {
        model: &profile.model,
        messages,
        stream: true,
        max_tokens,
        stream_options: profile.stream_usage.then_some(StreamOptions {
            include_usage: true,
        }),
        tools: (!request.tools.is_empty()).then(|| {
            request
                .tools
                .iter()
                .map(|function| WireToolDefinition {
                    r#type: "function",
                    function,
                })
                .collect()
        }),
        reasoning_effort: reasoning.map(ReasoningLevel::as_str),
        reasoning_format: (profile.protocol == ProviderProtocol::LlamaCpp).then_some("deepseek"),
        chat_template_kwargs: reasoning
            .filter(|_| profile.protocol == ProviderProtocol::LlamaCpp)
            .map(|level| LlamaTemplateKwargs {
                enable_thinking: level != ReasoningLevel::Off,
            }),
        temperature: sampling.map(|value| value.temperature),
        top_p: sampling.map(|value| value.top_p),
        top_k: sampling.and_then(|value| value.top_k),
    })
}

fn flush_tool_images<'a>(
    messages: &mut Vec<WireMessage<'a>>,
    images: &mut Vec<WireUserContent<'a>>,
    budget: &mut PreparationBudget,
) -> Result<()> {
    if !images.is_empty() {
        budget.charge(64 + 32 + "Attached image(s) from tool result:".len())?;
        let mut content = vec![WireUserContent::Text {
            text: "Attached image(s) from tool result:".into(),
        }];
        content.append(images);
        messages.push(WireMessage::User { content });
    }
    Ok(())
}

struct PreparationBudget {
    remaining: usize,
    images: usize,
}

impl PreparationBudget {
    fn charge(&mut self, bytes: usize) -> Result<()> {
        self.remaining = self
            .remaining
            .checked_sub(bytes)
            .ok_or_else(|| exceeded("request exceeds the configured byte limit"))?;
        Ok(())
    }
}

fn prepare_image<'a>(
    image: &ImageSource,
    profile: &ProviderProfile,
    limits: &StreamLimits,
    budget: &mut PreparationBudget,
) -> Result<WireUserContent<'a>> {
    if !profile.supports_images {
        return Err(invalid("the endpoint has no configured image support"));
    }
    if budget.images >= limits.images {
        return Err(exceeded("too many images in one request"));
    }
    budget.images += 1;
    let url = match image {
        ImageSource::Inline { media_type, bytes } => {
            validate_media_type(media_type)?;
            if bytes.is_empty() || bytes.len() > limits.image_bytes {
                return Err(exceeded(
                    "image exceeds the configured byte limit or is empty",
                ));
            }
            let encoded_length = base64::encoded_len(bytes.len(), true)
                .and_then(|length| length.checked_add(media_type.len() + 13))
                .ok_or_else(|| exceeded("image encoding is too large"))?;
            budget.charge(encoded_length)?;
            format!("data:{media_type};base64,{}", STANDARD.encode(bytes))
        }
        ImageSource::DataUrl(url) => {
            // Charge before parsing or decoding: supplied URLs cannot allocate
            // an additional unbounded image buffer during preparation.
            budget.charge(url.len())?;
            let (header, encoded) = url
                .strip_prefix("data:")
                .and_then(|value| value.split_once(','))
                .ok_or_else(|| invalid("images require a base64 data URL"))?;
            let media_type = header
                .strip_suffix(";base64")
                .ok_or_else(|| invalid("images require a base64 data URL"))?;
            validate_media_type(media_type)?;
            let maximum_encoded = base64::encoded_len(limits.image_bytes, true)
                .ok_or_else(|| exceeded("image limit is too large"))?;
            if encoded.is_empty() || encoded.len() > maximum_encoded {
                return Err(exceeded(
                    "image exceeds the configured byte limit or is empty",
                ));
            }
            let decoded = STANDARD
                .decode(encoded)
                .map_err(|_| invalid("image data URL has invalid base64"))?;
            if decoded.len() > limits.image_bytes {
                return Err(exceeded("image exceeds the configured byte limit"));
            }
            url.clone()
        }
    };
    Ok(WireUserContent::ImageUrl {
        image_url: WireImageUrl { url },
    })
}

fn validate_media_type(value: &str) -> Result<()> {
    if !matches!(
        value,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    ) {
        return Err(invalid("image media type is unsupported"));
    }
    Ok(())
}

fn validate_sampling(value: Sampling) -> Result<()> {
    if !value.temperature.is_finite()
        || !(0.0..=2.0).contains(&value.temperature)
        || !value.top_p.is_finite()
        || !(0.0..=1.0).contains(&value.top_p)
        || value.top_k == Some(0)
    {
        return Err(invalid("sampling parameters are outside supported ranges"));
    }
    Ok(())
}

fn validate_name(value: &str) -> Result<()> {
    if !valid_tool_name(value) {
        return Err(invalid(
            "tool names must contain 1-64 ASCII letters, digits, underscores or hyphens",
        ));
    }
    Ok(())
}

/// A missing ID fails here, before any request. The pinned llama.cpp parser
/// returns HTTP 500 for a null ID, and synthesizing one would mean pairing tool
/// results with calls by position, which can attach a result to the wrong call.
/// Stored calls already carry IDs: llama.cpp assigns one to every streamed call.
fn validate_call_id(value: &str) -> Result<()> {
    if !valid_tool_call_id(value) {
        return Err(invalid(
            "tool call ID is empty, too long, or contains whitespace or control characters",
        ));
    }
    Ok(())
}

fn encode_bounded(value: &impl Serialize, maximum: usize) -> Result<Vec<u8>> {
    struct Writer {
        bytes: Vec<u8>,
        maximum: usize,
        exceeded: bool,
    }
    impl io::Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > self.maximum.saturating_sub(self.bytes.len()) {
                self.exceeded = true;
                return Err(io::Error::other("serialized request exceeds byte limit"));
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut writer = Writer {
        bytes: Vec::new(),
        maximum,
        exceeded: false,
    };
    if serde_json::to_writer(&mut writer, value).is_err() {
        return Err(if writer.exceeded {
            exceeded("serialized request exceeds the configured byte limit")
        } else {
            invalid("request could not be encoded")
        });
    }
    Ok(writer.bytes)
}

fn invalid(message: &'static str) -> ModelError {
    ModelError::new(ErrorKind::InvalidRequest, message)
}

fn exceeded(message: &'static str) -> ModelError {
    ModelError::new(ErrorKind::LimitExceeded, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn request() -> CompletionRequest {
        CompletionRequest {
            messages: vec![
                RequestMessage::system("Be precise."),
                RequestMessage::user("Hello λ"),
            ],
            ..CompletionRequest::default()
        }
    }

    fn encoded(request: &CompletionRequest) -> Value {
        serde_json::from_slice(
            &encode_request(
                request,
                &ProviderProfile::qwen_omlx("local-qwen4"),
                &StreamLimits::default(),
            )
            .unwrap(),
        )
        .unwrap()
    }

    fn tool_call(id: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: "read".into(),
            arguments: json!({"path": "a.txt"}),
        }
    }

    fn assistant(calls: Vec<ToolCall>) -> RequestMessage {
        RequestMessage::Assistant {
            text: String::new(),
            thinking: Some("inspect files".into()),
            tool_calls: calls,
        }
    }

    fn image() -> ImageSource {
        ImageSource::Inline {
            media_type: "image/png".into(),
            bytes: vec![1, 2, 3],
        }
    }

    #[test]
    fn qwen_payload_matches_pinned_openai_mapping() {
        let mut request = request();
        request.tools.push(ToolDefinition {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        });
        assert_eq!(
            encoded(&request),
            json!({
                "model": "local-qwen4",
                "messages": [
                    {"role": "system", "content": "Be precise."},
                    {"role": "user", "content": [{"type": "text", "text": "Hello λ"}]}
                ],
                "stream": true,
                "max_tokens": 32768,
                "stream_options": {"include_usage": true},
                "tools": [{"type": "function", "function": {
                    "name": "read", "description": "Read a file",
                    "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}
                }}],
                "reasoning_effort": "high", "temperature": 1.0, "top_p": 0.95, "top_k": 20
            })
        );
    }

    #[test]
    fn token_count_reuses_inference_messages_and_tools_without_generation_fields() {
        let mut request = request();
        request.tools.push(ToolDefinition {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        });
        request.messages.extend([
            assistant(vec![tool_call("call1")]),
            RequestMessage::tool("call1", "File content λ"),
            RequestMessage::user("Continue"),
        ]);
        let inference = encoded(&request);
        let count: Value = serde_json::from_slice(
            &encode_tokenize_request(
                &request,
                &ProviderProfile::qwen_omlx("local-qwen4"),
                &StreamLimits::default(),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            count,
            json!({
                "model": "local-qwen4",
                "messages": inference["messages"],
                "tools": inference["tools"],
                "add_generation_prompt": true,
                "continue_final_message": false,
                "add_special_tokens": null,
                "return_token_strs": false,
                "chat_template_kwargs": {"reasoning_effort": "high"}
            })
        );
        assert!(
            count["messages"]
                .as_array()
                .unwrap()
                .iter()
                .all(|message| message["role"] != "developer")
        );
    }

    #[test]
    fn tokenizer_reasoning_kwargs_match_omlx_inference_normalization() {
        for level in [
            ReasoningLevel::Off,
            ReasoningLevel::Low,
            ReasoningLevel::High,
            ReasoningLevel::Xhigh,
        ] {
            let mut request = request();
            request.reasoning = Some(level);
            let count: Value = serde_json::from_slice(
                &encode_tokenize_request(
                    &request,
                    &ProviderProfile::qwen_omlx("local-qwen4"),
                    &StreamLimits::default(),
                )
                .unwrap(),
            )
            .unwrap();
            let expected = if level == ReasoningLevel::Off {
                json!({"reasoning_effort": "off", "enable_thinking": false})
            } else {
                json!({"reasoning_effort": level.as_str()})
            };
            assert_eq!(count["chat_template_kwargs"], expected);
            for absent in [
                "reasoning_effort",
                "stream",
                "stream_options",
                "max_tokens",
                "temperature",
                "top_p",
                "top_k",
                "store",
            ] {
                assert!(count.get(absent).is_none());
            }
        }
        let generic: Value = serde_json::from_slice(
            &encode_tokenize_request(
                &request(),
                &ProviderProfile::generic("generic", 1024),
                &StreamLimits::default(),
            )
            .unwrap(),
        )
        .unwrap();
        assert!(generic.get("chat_template_kwargs").is_none());
    }

    #[test]
    fn token_count_refuses_user_and_tool_images_instead_of_silently_undercounting() {
        for messages in [
            vec![RequestMessage::User {
                content: vec![
                    UserContent::Text("Look".into()),
                    UserContent::Image(image()),
                ],
            }],
            vec![
                assistant(vec![tool_call("call1")]),
                RequestMessage::Tool {
                    call_id: "call1".into(),
                    content: "Image result".into(),
                    images: vec![image()],
                },
            ],
        ] {
            let request = CompletionRequest {
                messages,
                ..Default::default()
            };
            for profile in [
                ProviderProfile::qwen_omlx("local-qwen4"),
                ProviderProfile::generic("generic", 1024),
            ] {
                assert_eq!(
                    encode_tokenize_request(&request, &profile, &StreamLimits::default())
                        .unwrap_err()
                        .kind,
                    ErrorKind::Unsupported
                );
            }
        }
    }

    #[test]
    fn tokenizer_wire_serialization_obeys_request_byte_limit() {
        let request = CompletionRequest {
            messages: vec![RequestMessage::user("\0".repeat(500))],
            ..CompletionRequest::default()
        };
        assert_eq!(
            encode_tokenize_request(
                &request,
                &ProviderProfile::qwen_omlx("local-qwen4"),
                &StreamLimits {
                    request_bytes: 1024,
                    ..Default::default()
                }
            )
            .unwrap_err()
            .kind,
            ErrorKind::LimitExceeded
        );
    }

    #[test]
    fn reasoning_levels_preserve_off_sampling_and_base_top_k() {
        for (level, temperature, top_p) in [
            (ReasoningLevel::Off, 0.7, 0.8),
            (ReasoningLevel::Low, 1.0, 0.95),
            (ReasoningLevel::High, 1.0, 0.95),
            (ReasoningLevel::Xhigh, 1.0, 0.95),
        ] {
            let mut request = request();
            request.reasoning = Some(level);
            let value = encoded(&request);
            assert_eq!(value["reasoning_effort"], level.as_str());
            assert_eq!(value["temperature"], temperature);
            assert_eq!(value["top_p"], top_p);
            assert_eq!(value["top_k"], 20);
            for absent in ["store", "max_completion_tokens", "chat_template_kwargs"] {
                assert!(value.get(absent).is_none());
            }
        }
    }

    #[test]
    fn generic_payload_omits_unconfigured_extensions() {
        let profile = ProviderProfile::generic("generic", 4096);
        let value: Value = serde_json::from_slice(
            &encode_request(&request(), &profile, &StreamLimits::default()).unwrap(),
        )
        .unwrap();
        for absent in [
            "reasoning_effort",
            "temperature",
            "top_p",
            "top_k",
            "tools",
            "stream_options",
            "store",
        ] {
            assert!(value.get(absent).is_none());
        }
        assert_eq!(value["max_tokens"], 4096);

        let mut unsupported = request();
        unsupported.reasoning = Some(ReasoningLevel::Off);
        assert_eq!(
            encode_request(&unsupported, &profile, &StreamLimits::default())
                .unwrap_err()
                .kind,
            ErrorKind::InvalidRequest
        );
        unsupported.reasoning = None;
        unsupported.messages.push(RequestMessage::User {
            content: vec![UserContent::Image(image())],
        });
        assert!(encode_request(&unsupported, &profile, &StreamLimits::default()).is_err());
        unsupported.messages.pop();
        unsupported
            .messages
            .push(assistant(vec![tool_call("call1")]));
        unsupported
            .messages
            .push(RequestMessage::tool("call1", "ok"));
        assert!(encode_request(&unsupported, &profile, &StreamLimits::default()).is_err());
    }

    #[test]
    fn images_accept_bytes_and_prepared_data_urls_without_exposing_debug_payload() {
        let data_url = "data:image/png;base64,AQID";
        let mut request = request();
        request.messages.push(RequestMessage::User {
            content: vec![
                UserContent::Image(image()),
                UserContent::Image(ImageSource::DataUrl(data_url.into())),
            ],
        });
        let value = encoded(&request);
        for part in value["messages"][2]["content"].as_array().unwrap() {
            assert_eq!(
                part,
                &json!({"type": "image_url", "image_url": {"url": data_url}})
            );
        }
        let debug = format!("{:?}", ImageSource::DataUrl(data_url.into()));
        assert!(!debug.contains("AQID"));
        assert!(!debug.contains("data:"));
    }

    #[test]
    fn tool_images_preserve_call_association_after_the_complete_result_group() {
        let mut request = request();
        request.messages.extend([
            assistant(vec![tool_call("call1"), tool_call("call2")]),
            RequestMessage::Tool {
                call_id: "call1".into(),
                content: String::new(),
                images: vec![
                    image(),
                    ImageSource::DataUrl("data:image/png;base64,BAUG".into()),
                ],
            },
            RequestMessage::Tool {
                call_id: "call2".into(),
                content: "second result".into(),
                images: vec![ImageSource::Inline {
                    media_type: "image/png".into(),
                    bytes: vec![7, 8, 9],
                }],
            },
            RequestMessage::user("Continue"),
        ]);
        let value = encoded(&request);
        let messages = value["messages"].as_array().unwrap();
        assert_eq!(messages[2]["content"], Value::Null);
        assert_eq!(messages[2]["reasoning_content"], "inspect files");
        assert_eq!(
            messages[2]["tool_calls"][0]["function"]["arguments"],
            "{\"path\":\"a.txt\"}"
        );
        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[3]["content"], "(see attached image)");
        assert_eq!(messages[4]["role"], "tool");
        assert_eq!(messages[5]["role"], "user");
        assert_eq!(messages[3]["tool_call_id"], "call1");
        assert_eq!(messages[4]["tool_call_id"], "call2");
        assert_eq!(
            messages[5]["content"],
            json!([
                {"type": "text", "text": "Attached image(s) from tool result:"},
                {"type": "text", "text": "Images from tool call call1:"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AQID"}},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,BAUG"}},
                {"type": "text", "text": "Images from tool call call2:"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,BwgJ"}}
            ])
        );
        assert_eq!(messages[6]["content"][0]["text"], "Continue");
    }

    #[test]
    fn tool_history_rejects_missing_duplicate_mismatched_and_nonobject_calls() {
        let mut nonobject = tool_call("call1");
        nonobject.arguments = json!([1]);
        for messages in [
            vec![assistant(vec![tool_call("call1")])],
            vec![RequestMessage::tool("unknown", "output")],
            vec![
                assistant(vec![tool_call("call1")]),
                RequestMessage::user("before tool result"),
            ],
            vec![
                assistant(vec![tool_call("call1"), tool_call("call1")]),
                RequestMessage::tool("call1", "output"),
            ],
            vec![
                assistant(vec![nonobject]),
                RequestMessage::tool("call1", "output"),
            ],
            vec![
                assistant(vec![tool_call("call1")]),
                RequestMessage::tool("call1", "output"),
                RequestMessage::tool("call1", "duplicate"),
            ],
        ] {
            let request = CompletionRequest {
                messages,
                ..CompletionRequest::default()
            };
            assert_eq!(
                encode_request(
                    &request,
                    &ProviderProfile::qwen_omlx("local-qwen4"),
                    &StreamLimits::default()
                )
                .unwrap_err()
                .kind,
                ErrorKind::InvalidRequest
            );
        }
    }

    #[test]
    fn image_validation_rejects_noninline_and_malformed_encodings() {
        for image in [
            ImageSource::DataUrl("https://example.test/private?token=secret".into()),
            ImageSource::DataUrl("data:image/png;base64,%%%".into()),
            ImageSource::DataUrl("data:image/png;base64,AQ".into()),
            ImageSource::DataUrl("data:image/svg+xml;base64,AQID".into()),
            ImageSource::DataUrl("data:image/png;secret=token;base64,AQID".into()),
            ImageSource::Inline {
                media_type: "secret-invalid-mime".into(),
                bytes: vec![1],
            },
        ] {
            let request = CompletionRequest {
                messages: vec![RequestMessage::User {
                    content: vec![UserContent::Image(image)],
                }],
                ..CompletionRequest::default()
            };
            let error = encode_request(
                &request,
                &ProviderProfile::qwen_omlx("local-qwen4"),
                &StreamLimits::default(),
            )
            .unwrap_err();
            assert!(!format!("{error:?}").contains("secret"));
            assert_eq!(error.kind, ErrorKind::InvalidRequest);
        }
    }

    #[test]
    fn image_counts_decoded_bytes_and_arguments_have_independent_limits() {
        let profile = ProviderProfile::qwen_omlx("local-qwen4");
        for source in [
            image(),
            ImageSource::DataUrl("data:image/png;base64,AQID".into()),
        ] {
            let request = CompletionRequest {
                messages: vec![RequestMessage::User {
                    content: vec![UserContent::Image(source)],
                }],
                ..CompletionRequest::default()
            };
            for limits in [
                StreamLimits {
                    image_bytes: 1,
                    ..StreamLimits::default()
                },
                StreamLimits {
                    images: 0,
                    ..StreamLimits::default()
                },
            ] {
                assert_eq!(
                    encode_request(&request, &profile, &limits)
                        .unwrap_err()
                        .kind,
                    ErrorKind::LimitExceeded
                );
            }
        }
        let request = CompletionRequest {
            messages: vec![
                assistant(vec![tool_call("call1")]),
                RequestMessage::tool("call1", "output"),
            ],
            ..CompletionRequest::default()
        };
        assert_eq!(
            encode_request(
                &request,
                &profile,
                &StreamLimits {
                    tool_argument_bytes: 2,
                    ..StreamLimits::default()
                }
            )
            .unwrap_err()
            .kind,
            ErrorKind::LimitExceeded
        );
    }

    #[test]
    fn escaped_json_cannot_bypass_serialized_request_limit() {
        let request = CompletionRequest {
            messages: vec![RequestMessage::user("\0".repeat(500))],
            ..CompletionRequest::default()
        };
        assert_eq!(
            encode_request(
                &request,
                &ProviderProfile::qwen_omlx("local-qwen4"),
                &StreamLimits {
                    request_bytes: 1024,
                    ..StreamLimits::default()
                }
            )
            .unwrap_err()
            .kind,
            ErrorKind::LimitExceeded
        );
    }

    #[test]
    fn bounded_writer_stops_serialization_work_at_the_limit() {
        use serde::ser::SerializeSeq;
        use std::cell::Cell;
        struct ManyItems(Cell<usize>);
        impl Serialize for ManyItems {
            fn serialize<S: serde::Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                let mut sequence = serializer.serialize_seq(None)?;
                for item in 0..1_000_000 {
                    self.0.set(self.0.get() + 1);
                    sequence.serialize_element(&item)?;
                }
                sequence.end()
            }
        }
        let input = ManyItems(Cell::new(0));
        assert_eq!(
            encode_bounded(&input, 256).unwrap_err().kind,
            ErrorKind::LimitExceeded
        );
        assert!(input.0.get() < 256);
    }

    #[test]
    fn invalid_output_sampling_and_duplicate_tools_fail_before_dispatch() {
        let profile = ProviderProfile::qwen_omlx("local-qwen4");
        let limits = StreamLimits::default();
        for max_output_tokens in [0, 32769] {
            let mut request = request();
            request.max_output_tokens = Some(max_output_tokens);
            assert!(encode_request(&request, &profile, &limits).is_err());
        }
        for sampling in [
            Sampling {
                temperature: f64::NAN,
                top_p: 1.0,
                top_k: None,
            },
            Sampling {
                temperature: 1.0,
                top_p: 1.1,
                top_k: None,
            },
            Sampling {
                temperature: 1.0,
                top_p: 1.0,
                top_k: Some(0),
            },
        ] {
            let mut request = request();
            request.sampling = Some(sampling);
            assert!(encode_request(&request, &profile, &limits).is_err());
        }
        let mut request = request();
        let tool = ToolDefinition {
            name: "read".into(),
            description: String::new(),
            parameters: json!({}),
        };
        request.tools = vec![tool.clone(), tool];
        assert!(encode_request(&request, &profile, &limits).is_err());
    }
}
