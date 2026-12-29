use crate::{
    AssistantPart, EffortTemplate, ErrorKind, ModelError, ProviderProfile, ProviderProtocol,
    Result, StreamLimits, ToolCall,
    catalog::{ReasoningLevel, Sampling},
    types::{valid_tool_call_id, valid_tool_name},
    vision,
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
    /// Slot reserved for this request on a managed llama.cpp copy.
    pub id_slot: Option<u32>,
    /// Keep generating past the end-of-sequence token until the output limit,
    /// so every response has the same length. Only llama.cpp accepts it. A
    /// capacity probe sets it to measure decode speed on a fixed number of
    /// tokens. llama.cpp refuses it beside the grammar it builds for tool
    /// calls, so such a request offered tools also says `tool_choice: none`:
    /// the tools stay in the prompt and the model answers in text.
    pub ignore_eos: bool,
}

#[derive(Clone, Debug)]
pub enum RequestMessage {
    System {
        content: String,
    },
    User {
        content: Vec<UserContent>,
    },
    /// Each block in the order it was produced. A provider with separate
    /// blocks keeps that order; Chat Completions flattens it (see
    /// [`RequestMessage::chat_assistant`]).
    Assistant {
        parts: Vec<AssistantPart>,
    },
    Tool {
        call_id: String,
        content: String,
        images: Vec<ImageSource>,
        /// When set, images that the protocol moves out of the tool message
        /// (into a user message after the tool results) are enclosed in this
        /// header and footer, so they stay labelled as data.
        image_frame: Option<ImageFrame>,
    },
}

/// The provenance header and footer of a wrapped tool result, repeated
/// around its images when a protocol sends them separately.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageFrame {
    pub header: String,
    pub footer: String,
}

/// An assistant message as Chat Completions sends it.
#[derive(Clone, Debug, PartialEq)]
pub struct ChatAssistant<'a> {
    /// Every text part, concatenated.
    pub text: Cow<'a, str>,
    /// Every unsealed thinking part, joined by newlines; `None` when empty.
    pub thinking: Option<Cow<'a, str>>,
    pub tool_calls: Vec<&'a ToolCall>,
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
            image_frame: None,
        }
    }

    /// An assistant message of unsealed thinking, then text, then tool calls.
    pub fn assistant(
        text: impl Into<String>,
        thinking: Option<String>,
        tool_calls: Vec<ToolCall>,
    ) -> Self {
        let mut parts = Vec::with_capacity(tool_calls.len() + 2);
        parts.extend(thinking.map(AssistantPart::thinking));
        parts.push(AssistantPart::text(text));
        parts.extend(tool_calls.into_iter().map(AssistantPart::tool_call));
        Self::Assistant { parts }
    }

    /// The assistant message as Chat Completions sends it, or `None` for
    /// another role. Its text parts are concatenated and its thinking parts
    /// joined by newlines, as one `content` and one `reasoning_content`
    /// field. A sealed thinking part belongs to the hosted provider that
    /// issued it and is left out, so a local model never sees it.
    pub fn chat_assistant(&self) -> Option<ChatAssistant<'_>> {
        let Self::Assistant { parts } = self else {
            return None;
        };
        let mut text = Pieces::default();
        let mut thinking = Pieces::default();
        let mut tool_calls = Vec::new();
        for part in parts {
            match part {
                AssistantPart::Text { text: value, .. } => text.push(value, ""),
                AssistantPart::Thinking { text: value, seal } if seal.is_none() => {
                    thinking.push(value, "\n")
                }
                AssistantPart::Thinking { .. } => {}
                AssistantPart::ToolCall { call, .. } => tool_calls.push(call),
            }
        }
        let thinking = thinking.join();
        Some(ChatAssistant {
            text: text.join(),
            thinking: (!thinking.is_empty()).then_some(thinking),
            tool_calls,
        })
    }
}

/// Borrows a single piece and joins several only when needed.
#[derive(Default)]
struct Pieces<'a> {
    first: Option<&'a str>,
    joined: Option<String>,
}

impl<'a> Pieces<'a> {
    fn push(&mut self, piece: &'a str, separator: &str) {
        match (&mut self.joined, self.first) {
            (Some(joined), _) => {
                joined.push_str(separator);
                joined.push_str(piece);
            }
            (None, Some(first)) => {
                self.joined = Some([first, separator, piece].concat());
            }
            (None, None) => self.first = Some(piece),
        }
    }

    fn join(self) -> Cow<'a, str> {
        match (self.joined, self.first) {
            (Some(joined), _) => Cow::Owned(joined),
            (None, Some(first)) => Cow::Borrowed(first),
            (None, None) => Cow::Borrowed(""),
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
    return_progress: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<WireToolDefinition<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_budget: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_budget_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_control: Option<bool>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    min_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ignore_eos: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id_slot: Option<u32>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'static str>,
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
    #[serde(rename = "user")]
    TextUser {
        content: String,
    },
    Assistant {
        content: Option<Cow<'a, str>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<Cow<'a, str>>,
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
        &prepare_wire(request, profile, limits, &mut ImageParts::Send)?,
        limits.request_bytes,
    )
}

/// Only managed engines are asked for progress. Token counting uses the
/// ordinary request, and the extra field counts against the same byte limit.
pub(crate) fn encode_progress_request(
    request: &CompletionRequest,
    profile: &ProviderProfile,
    limits: &StreamLimits,
    settings: Option<quip_types::ReasoningSettings>,
) -> Result<Vec<u8>> {
    let mut wire = prepare_wire(request, profile, limits, &mut ImageParts::Send)?;
    wire.return_progress = Some(true);
    if let Some(settings) = settings
        && profile.qwen_reasoning
        && request.reasoning.unwrap_or_default() != ReasoningLevel::Off
        && !request.ignore_eos
    {
        let budget = thinking_budget(wire.max_tokens, settings.budget_percent);
        match profile.protocol {
            ProviderProtocol::LlamaCpp => {
                wire.reasoning_budget_tokens = budget;
                wire.reasoning_control = settings.loop_guard.then_some(true);
            }
            ProviderProtocol::OpenAi if profile.omlx_thinking_budget => {
                wire.thinking_budget = budget
            }
            ProviderProtocol::OpenAi => {}
        }
    }
    encode_bounded(&wire, limits.request_bytes)
}

// A budget applies within max_tokens. Disabling it does not turn off thinking.
fn thinking_budget(max: u32, percent: u8) -> Option<u32> {
    if percent == 0 || max <= 1 {
        return None;
    }
    Some(((u64::from(max) * u64::from(percent.min(99)) / 100) as u32).max(1))
}

/// Images left out of a tokenizer request, with their estimated prompt tokens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct OmittedImages {
    pub(crate) count: usize,
    pub(crate) tokens: u64,
}

/// How request preparation treats image inputs.
enum ImageParts {
    /// Send each image as a data URL part.
    Send,
    /// Leave image parts out and add up each image's estimated prompt tokens.
    Estimate(OmittedImages),
}

/// Count text and tools with the backend's generation template. Neither
/// tokenizer route is used for images: oMLX rejects image parts, and
/// llama.cpp's projector count is unqualified. Image parts are left out of the
/// body, and the profile's vision-token estimate for each one is returned
/// separately. The Qwen4 template renders an image part as its own
/// `<|vision_start|><|image_pad|><|vision_end|>` segment, which the estimate
/// already includes. The remaining text counts the same, except that oMLX
/// joins a message's text-only parts with newlines.
pub(crate) fn encode_tokenize_request(
    request: &CompletionRequest,
    profile: &ProviderProfile,
    limits: &StreamLimits,
) -> Result<(Vec<u8>, OmittedImages)> {
    let mut image_parts = ImageParts::Estimate(OmittedImages::default());
    let prepared = prepare_wire(request, profile, limits, &mut image_parts)?;
    let ImageParts::Estimate(omitted) = image_parts else {
        unreachable!("tokenizer preparation estimates images")
    };
    if profile.protocol == ProviderProtocol::LlamaCpp {
        // /v1/chat/completions/input_tokens calls the same OAI chat parser as
        // generation and returns JSON even when the request specifies stream.
        return Ok((encode_bounded(&prepared, limits.request_bytes)?, omitted));
    }
    let wire = TokenizeWireRequest {
        model: prepared.model,
        messages: prepared.messages,
        tools: prepared.tools,
        add_generation_prompt: true,
        continue_final_message: false,
        add_special_tokens: None,
        return_token_strs: false,
        chat_template_kwargs: if profile.cascade {
            prepared
                .chat_template_kwargs
                .map(|kwargs| TokenizeTemplateKwargs {
                    reasoning_effort: None,
                    enable_thinking: Some(kwargs.enable_thinking),
                })
        } else {
            prepared.reasoning_effort.map(|reasoning_effort| {
                TokenizeTemplateKwargs {
                    reasoning_effort: Some(reasoning_effort),
                    // A positive budget enables thinking in oMLX's generation template.
                    // Its tokenizer only receives the resulting template settings.
                    enable_thinking: match reasoning_effort {
                        "off" => Some(false),
                        _ if prepared.thinking_budget.is_some() => Some(true),
                        _ => None,
                    },
                }
            })
        },
    };
    Ok((encode_bounded(&wire, limits.request_bytes)?, omitted))
}

fn prepare_wire<'a>(
    request: &'a CompletionRequest,
    profile: &'a ProviderProfile,
    limits: &StreamLimits,
    image_parts: &mut ImageParts,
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
    if request.id_slot.is_some() && profile.protocol != ProviderProtocol::LlamaCpp {
        return Err(invalid("a reserved slot requires llama.cpp"));
    }
    if request.ignore_eos && profile.protocol != ProviderProtocol::LlamaCpp {
        return Err(invalid(
            "only llama.cpp can generate past the end-of-sequence token",
        ));
    }
    let reasoning = if profile.supports_reasoning() {
        Some(request.reasoning.unwrap_or_default())
    } else if request.reasoning.is_some() {
        return Err(invalid("the endpoint has no configured reasoning support"));
    } else {
        None
    };
    let effort = match (profile.effort_template, reasoning) {
        (Some(_), Some(ReasoningLevel::Off)) => {
            return Err(invalid("this model requires a reasoning level"));
        }
        (Some(EffortTemplate::Nano), Some(ReasoningLevel::Xhigh)) => Some("max"),
        _ if profile.cascade => None,
        _ => reasoning.map(ReasoningLevel::as_str),
    };
    // llama.cpp would otherwise apply its own top-k and min-p filters.
    let cascade_defaults = profile.cascade && profile.protocol == ProviderProtocol::LlamaCpp;
    let nano = profile.effort_template == Some(EffortTemplate::Nano);
    let muse = profile.effort_template == Some(EffortTemplate::Muse);
    let sampling = request.sampling.or_else(|| {
        if nano || muse {
            Some(Sampling {
                temperature: 1.0,
                top_p: if muse { 0.95 } else { 1.0 },
                top_k: muse.then_some(64),
            })
        } else if profile.cascade {
            Some(Sampling {
                temperature: 1.0,
                top_p: 0.95,
                top_k: None,
            })
        } else {
            reasoning.map(ReasoningLevel::sampling)
        }
    });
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
                let mut omitted = false;
                for part in content {
                    budget.charge(32)?;
                    match part {
                        UserContent::Text(text) if !text.is_empty() => {
                            budget.charge(text.len())?;
                            parts.push(WireUserContent::Text { text: text.into() });
                        }
                        UserContent::Text(_) => {}
                        UserContent::Image(image) => {
                            match image_part(image, profile, limits, &mut budget, image_parts)? {
                                Some(part) => parts.push(part),
                                None => omitted = true,
                            }
                        }
                    }
                }
                if parts.is_empty() {
                    if !omitted {
                        return Err(invalid("user messages must contain text or an image"));
                    }
                    // Keep the turn: an image-only message still renders its
                    // role markers.
                    parts.push(WireUserContent::Text { text: "".into() });
                }
                if profile.cascade {
                    // This text template concatenates message.content as a string.
                    // Keep the same representation for tokenization and inference.
                    let content = parts
                        .into_iter()
                        .map(|part| match part {
                            WireUserContent::Text { text } => Ok(text),
                            WireUserContent::ImageUrl { .. } => {
                                Err(invalid("Cascade requires text input"))
                            }
                        })
                        .collect::<Result<Vec<_>>>()?
                        .join("\n");
                    messages.push(WireMessage::TextUser { content });
                } else {
                    messages.push(WireMessage::User { content: parts });
                }
            }
            RequestMessage::Assistant { .. } => {
                let ChatAssistant {
                    text,
                    thinking,
                    tool_calls,
                } = message.chat_assistant().expect("an assistant message");
                budget.charge(text.len())?;
                if let Some(thinking) = &thinking {
                    if !profile.supports_reasoning() {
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
                image_frame,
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
                            parts.extend(image_part(
                                image,
                                profile,
                                limits,
                                &mut budget,
                                image_parts,
                            )?);
                        }
                        if parts.is_empty() {
                            WireToolContent::Text("")
                        } else {
                            WireToolContent::Parts(parts)
                        }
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
                    let label = match image_frame {
                        Some(frame) => format!("{}(images from tool call {call_id})", frame.header),
                        None => format!("Images from tool call {call_id}:"),
                    };
                    budget.charge(32 + label.len())?;
                    tool_images.push(WireUserContent::Text { text: label.into() });
                }
                for image in images {
                    budget.charge(32)?;
                    tool_images.extend(image_part(
                        image,
                        profile,
                        limits,
                        &mut budget,
                        image_parts,
                    )?);
                }
                if let (Some(frame), false) = (image_frame, images.is_empty()) {
                    budget.charge(32 + frame.footer.len())?;
                    tool_images.push(WireUserContent::Text {
                        text: frame.footer.clone().into(),
                    });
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
        return_progress: None,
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
        // b13085 fails such a request with "EOG tokens cannot be banned when
        // a grammar is set" (HTTP 400). Without a tool choice of none it
        // builds a tool-call grammar for any request that offers tools.
        tool_choice: (request.ignore_eos && !request.tools.is_empty()).then_some("none"),
        reasoning_effort: effort,
        // Thinking counts against max_tokens. Ask the pinned engine to
        // close it with a quarter of this reply left for text or tools.
        thinking_budget: (profile.omlx_thinking_budget
            && profile.protocol == ProviderProtocol::OpenAi
            && reasoning.is_some_and(|level| level != ReasoningLevel::Off)
            && max_tokens > 1)
            .then_some(max_tokens - max_tokens.div_ceil(4)),
        reasoning_budget_tokens: None,
        reasoning_control: None,
        reasoning_format: (profile.protocol == ProviderProtocol::LlamaCpp).then_some("deepseek"),
        chat_template_kwargs: reasoning
            .filter(|_| {
                profile.cascade
                    || (profile.qwen_reasoning && profile.protocol == ProviderProtocol::LlamaCpp)
            })
            .map(|level| LlamaTemplateKwargs {
                enable_thinking: level != ReasoningLevel::Off,
            }),
        temperature: sampling.map(|value| value.temperature),
        top_p: sampling.map(|value| value.top_p),
        top_k: sampling
            .and_then(|value| value.top_k)
            .or((cascade_defaults || nano).then_some(0)),
        min_p: if nano {
            Some(0.005)
        } else {
            (cascade_defaults || (muse && profile.protocol == ProviderProtocol::LlamaCpp))
                .then_some(0.0)
        },
        ignore_eos: request.ignore_eos.then_some(true),
        id_slot: request.id_slot,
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

/// The wire part for an image, or `None` when the request leaves images out.
fn image_part<'a>(
    image: &ImageSource,
    profile: &ProviderProfile,
    limits: &StreamLimits,
    budget: &mut PreparationBudget,
    mode: &mut ImageParts,
) -> Result<Option<WireUserContent<'a>>> {
    match mode {
        ImageParts::Send => prepare_image(image, profile, limits, budget).map(Some),
        ImageParts::Estimate(omitted) => {
            let tokens = estimate_image(image, profile, limits, budget)?;
            omitted.count += 1;
            omitted.tokens = omitted.tokens.saturating_add(tokens);
            Ok(None)
        }
    }
}

fn admit_image(
    profile: &ProviderProfile,
    limits: &StreamLimits,
    budget: &mut PreparationBudget,
) -> Result<()> {
    if !profile.supports_images {
        return Err(invalid("the endpoint has no configured image support"));
    }
    if budget.images >= limits.images {
        return Err(exceeded("too many images in one request"));
    }
    budget.images += 1;
    Ok(())
}

/// Validate an image as `prepare_image` would and return its estimated prompt
/// tokens for this profile. The bytes are not encoded or sent.
fn estimate_image(
    image: &ImageSource,
    profile: &ProviderProfile,
    limits: &StreamLimits,
    budget: &mut PreparationBudget,
) -> Result<u64> {
    admit_image(profile, limits, budget)?;
    let dimensions = match image {
        ImageSource::Inline { media_type, bytes } => {
            validate_media_type(media_type)?;
            if bytes.is_empty() || bytes.len() > limits.image_bytes {
                return Err(exceeded(
                    "image exceeds the configured byte limit or is empty",
                ));
            }
            vision::read_image_dimensions(io::Cursor::new(bytes))
        }
        ImageSource::DataUrl(url) => {
            let decoded = decode_data_url(url, limits)?;
            vision::read_image_dimensions(io::Cursor::new(decoded))
        }
    };
    Ok(profile.image_tokens.image_tokens(dimensions))
}

fn prepare_image<'a>(
    image: &ImageSource,
    profile: &ProviderProfile,
    limits: &StreamLimits,
    budget: &mut PreparationBudget,
) -> Result<WireUserContent<'a>> {
    admit_image(profile, limits, budget)?;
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
            decode_data_url(url, limits)?;
            url.clone()
        }
    };
    Ok(WireUserContent::ImageUrl {
        image_url: WireImageUrl { url },
    })
}

/// Validate a base64 image data URL and return its decoded bytes.
pub(crate) fn decode_data_url(url: &str, limits: &StreamLimits) -> Result<Vec<u8>> {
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
    Ok(decoded)
}

pub(crate) fn validate_media_type(value: &str) -> Result<()> {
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

pub(crate) fn encode_bounded(value: &impl Serialize, maximum: usize) -> Result<Vec<u8>> {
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

    #[test]
    fn muse_and_nano_replay_tools_and_charge_their_own_image_tokens() {
        let mut req = with_history(vec![
            assistant(vec![tool_call("read1")]),
            RequestMessage::tool("read1", "Document"),
        ]);
        req.messages.push(RequestMessage::User {
            content: vec![
                UserContent::Text("Compare".into()),
                UserContent::Image(ImageSource::Inline {
                    media_type: "image/png".into(),
                    bytes: png(280, 140),
                }),
            ],
        });
        for (id, expected, ceiling) in [
            ("muse-glimmer-1-5-standard", 52, 4098),
            ("mistral-5-nano-standard", 55, 3080),
        ] {
            for profile in [
                ProviderProfile::managed_omlx(id),
                ProviderProfile::managed_llama_cpp(id),
            ] {
                let (body, omitted) =
                    encode_tokenize_request(&req, &profile, &StreamLimits::default()).unwrap();
                let counted: Value = serde_json::from_slice(&body).unwrap();
                let generated = encoded_with(&req, &profile);
                assert_eq!(profile.image_tokens.unknown_image_tokens(), ceiling);
                assert_eq!(
                    omitted,
                    OmittedImages {
                        count: 1,
                        tokens: expected
                    }
                );
                assert_eq!(image_parts(&generated), 1);
                assert_eq!(image_parts(&counted), 0);
                assert_eq!(generated["tools"], counted["tools"]);
                let history = &generated["messages"];
                assert_eq!(history[2], counted["messages"][2]);
                assert_eq!(history[2]["reasoning_content"], "inspect files");
                let call = &history[2]["tool_calls"][0];
                assert_eq!(call["id"], "read1");
                assert_eq!(history[3]["tool_call_id"], "read1");
                // Both engines parse OpenAI string arguments into objects
                // before calling templates that require mappings.
                let args: Value =
                    serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap();
                assert_eq!(args, json!({"path":"a.txt"}));
            }
        }
    }

    #[test]
    fn native_effort_and_sampling_match_generation_and_tokenization() {
        use crate::catalog::{MODEL_CATALOG, MUSE_FAMILY, NANO_FAMILY};
        let limits = StreamLimits::default();
        for entry in MODEL_CATALOG
            .iter()
            .filter(|entry| matches!(entry.family, MUSE_FAMILY | NANO_FAMILY))
        {
            let nano = entry.family == NANO_FAMILY;
            let alias = entry.mac_profile.model_alias;
            assert!(!ProviderProfile::generic(alias, 8192).supports_reasoning());
            for profile in [
                ProviderProfile::managed_llama_cpp(entry.id),
                ProviderProfile::managed_omlx(alias),
                ProviderProfile::managed_omlx(format!("{alias}-2")),
            ] {
                assert!(
                    profile.supports_images
                        && profile.supports_tools
                        && profile.supports_reasoning()
                );
                assert!(!profile.qwen_reasoning && !profile.cascade);
                for &level in entry.mac_profile.capabilities.reasoning_levels {
                    let mut req = request();
                    req.reasoning = Some(level);
                    let generated: Value = serde_json::from_slice(
                        &encode_progress_request(&req, &profile, &limits, Some(Default::default()))
                            .unwrap(),
                    )
                    .unwrap();
                    let counted: Value = serde_json::from_slice(
                        &encode_tokenize_request(&req, &profile, &limits).unwrap().0,
                    )
                    .unwrap();
                    let expected = if nano && level == ReasoningLevel::Xhigh {
                        "max"
                    } else {
                        level.as_str()
                    };
                    assert_eq!(generated["reasoning_effort"], expected);
                    let template = if profile.protocol == ProviderProtocol::LlamaCpp {
                        &counted
                    } else {
                        &counted["chat_template_kwargs"]
                    };
                    assert_eq!(template["reasoning_effort"], expected);
                    assert_eq!(generated["messages"], counted["messages"]);
                    assert!(generated.get("reasoning_budget_tokens").is_none());
                    assert!(generated.get("thinking_budget").is_none());
                    assert_eq!(generated["temperature"], 1.0);
                    assert_eq!(generated["top_p"], if nano { 1.0 } else { 0.95 });
                    assert_eq!(generated["top_k"], if nano { 0 } else { 64 });
                    if nano {
                        assert_eq!(generated["min_p"], 0.005);
                    }
                }
                let mut req = request();
                req.reasoning = Some(ReasoningLevel::Off);
                assert!(encode_tokenize_request(&req, &profile, &limits).is_err());
            }
        }
    }

    #[test]
    fn cascade_sends_the_same_text_and_thinking_switch_for_counting_and_generation() {
        use crate::catalog::{CASCADE_ID, MAC_CASCADE_PROFILE};
        for profile in [
            ProviderProfile::managed_llama_cpp(CASCADE_ID),
            ProviderProfile::managed_omlx(MAC_CASCADE_PROFILE.model_alias),
            ProviderProfile::managed_omlx(format!("{}-2", MAC_CASCADE_PROFILE.model_alias)),
        ] {
            assert!(profile.cascade && profile.supports_tools && !profile.supports_images);
            for level in [ReasoningLevel::High, ReasoningLevel::Off] {
                let mut req = with_history(vec![RequestMessage::Assistant {
                    parts: vec![
                        AssistantPart::thinking("Plan"),
                        AssistantPart::text("Ready"),
                    ],
                }]);
                req.messages.push(RequestMessage::user("Next"));
                req.reasoning = Some(level);
                let limits = StreamLimits::default();
                let generated: Value = serde_json::from_slice(
                    &encode_progress_request(&req, &profile, &limits, Some(Default::default()))
                        .unwrap(),
                )
                .unwrap();
                let tokenized: Value = serde_json::from_slice(
                    &encode_tokenize_request(&req, &profile, &limits).unwrap().0,
                )
                .unwrap();
                for key in ["messages", "tools", "chat_template_kwargs"] {
                    assert_eq!(generated[key], tokenized[key]);
                }
                assert_eq!(generated["messages"][1]["content"], "Hello λ");
                assert_eq!(generated["messages"][2]["reasoning_content"], "Plan");
                assert_eq!(generated["tools"][0]["function"]["name"], "read");
                assert_eq!(
                    generated["chat_template_kwargs"],
                    json!({"enable_thinking": level != ReasoningLevel::Off})
                );
                assert_eq!(generated["temperature"], 1.0);
                assert_eq!(generated["top_p"], 0.95);
                if profile.protocol == ProviderProtocol::LlamaCpp {
                    assert_eq!(generated["top_k"], 0);
                    assert_eq!(generated["min_p"], 0.0);
                    req.sampling = Some(Sampling {
                        temperature: 0.6,
                        top_p: 0.9,
                        top_k: Some(12),
                    });
                    let custom: Value =
                        serde_json::from_slice(&encode_request(&req, &profile, &limits).unwrap())
                            .unwrap();
                    assert_eq!(custom["top_k"], 12);
                    assert_eq!(custom["temperature"], 0.6);
                    assert_eq!(custom["top_p"], 0.9);
                } else {
                    assert!(generated.get("top_k").is_none() && generated.get("min_p").is_none());
                }
                for key in [
                    "reasoning_effort",
                    "thinking_budget",
                    "reasoning_budget_tokens",
                    "reasoning_control",
                ] {
                    assert!(generated.get(key).is_none(), "{key}");
                }
            }
        }
    }

    #[test]
    fn progress_counts_against_the_wire_limit_and_stays_off_tokenization() {
        let request = request();
        let profile = ProviderProfile::qwen_llama_cpp("local-qwen4");
        let mut limits = StreamLimits::default();
        let plain = encode_request(&request, &profile, &limits).unwrap();
        assert_eq!(
            encode_tokenize_request(&request, &profile, &limits)
                .unwrap()
                .0,
            plain
        );
        let mut probe: Value = serde_json::from_slice(
            &encode_progress_request(&request, &profile, &limits, None).unwrap(),
        )
        .unwrap();
        assert_eq!(
            probe.as_object_mut().unwrap().remove("return_progress"),
            Some(json!(true))
        );
        assert_eq!(probe, serde_json::from_slice::<Value>(&plain).unwrap());
        limits.request_bytes = plain.len();
        assert_eq!(encode_request(&request, &profile, &limits).unwrap(), plain);
        assert_eq!(
            encode_progress_request(&request, &profile, &limits, None)
                .unwrap_err()
                .kind,
            ErrorKind::LimitExceeded
        );
    }

    fn encoded(request: &CompletionRequest) -> Value {
        encoded_with(request, &ProviderProfile::qwen_omlx("local-qwen4"))
    }

    fn encoded_with(request: &CompletionRequest, profile: &ProviderProfile) -> Value {
        serde_json::from_slice(&encode_request(request, profile, &StreamLimits::default()).unwrap())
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
        RequestMessage::assistant(String::new(), Some("inspect files".into()), calls)
    }

    fn image() -> ImageSource {
        ImageSource::Inline {
            media_type: "image/png".into(),
            bytes: vec![1, 2, 3],
        }
    }

    fn sealed(text: &str, payload: &str) -> AssistantPart {
        AssistantPart::Thinking {
            text: text.into(),
            seal: Some(Box::new(quip_types::ReasoningSeal {
                family: quip_types::SealFamily::Anthropic,
                model: "claude-opus-5-5".into(),
                endpoint: "3f9c0a61d2b84e07".into(),
                kind: quip_types::SealKind::Signature,
                payload: payload.into(),
                item_id: None,
                summary: Vec::new(),
            })),
        }
    }

    fn with_history(history: Vec<RequestMessage>) -> CompletionRequest {
        let mut request = request();
        request.messages.extend(history);
        request.tools.push(ToolDefinition {
            name: "read".into(),
            description: "Read a file.".into(),
            parameters: json!({"type": "object"}),
        });
        request
    }

    fn wire(request: &CompletionRequest, profile: &ProviderProfile) -> Vec<u8> {
        encode_request(request, profile, &StreamLimits::default()).unwrap()
    }

    #[test]
    fn chat_completions_send_ordered_parts_as_the_joined_fields_they_replace() {
        // Blocks interleaved as a provider with separate blocks returns them.
        let ordered = RequestMessage::Assistant {
            parts: vec![
                AssistantPart::thinking("first thought"),
                AssistantPart::text("Let me "),
                AssistantPart::tool_call(tool_call("call1")),
                AssistantPart::thinking("second thought"),
                AssistantPart::text("look."),
                AssistantPart::tool_call(tool_call("call2")),
            ],
        };
        let flat = ordered.chat_assistant().unwrap();
        assert_eq!(flat.text, "Let me look.");
        assert_eq!(
            flat.thinking.as_deref(),
            Some("first thought\nsecond thought")
        );
        assert_eq!(flat.tool_calls, [&tool_call("call1"), &tool_call("call2")]);
        let joined = RequestMessage::assistant(
            "Let me look.",
            Some("first thought\nsecond thought".into()),
            vec![tool_call("call1"), tool_call("call2")],
        );
        let replies = || {
            vec![
                RequestMessage::tool("call1", "one"),
                RequestMessage::tool("call2", "two"),
            ]
        };
        for profile in [
            ProviderProfile::qwen_omlx("local-qwen4"),
            ProviderProfile::qwen_llama_cpp("local-qwen4"),
        ] {
            let mut ordered_request = with_history(vec![ordered.clone()]);
            ordered_request.messages.extend(replies());
            let mut joined_request = with_history(vec![joined.clone()]);
            joined_request.messages.extend(replies());
            assert_eq!(
                wire(&ordered_request, &profile),
                wire(&joined_request, &profile)
            );
            assert_eq!(
                encode_tokenize_request(&ordered_request, &profile, &StreamLimits::default())
                    .unwrap(),
                encode_tokenize_request(&joined_request, &profile, &StreamLimits::default())
                    .unwrap()
            );
        }

        // Each empty thinking part still adds its separator, as joining did.
        let empty = RequestMessage::Assistant {
            parts: vec![
                AssistantPart::thinking(""),
                AssistantPart::thinking(""),
                AssistantPart::text("answer"),
            ],
        };
        assert_eq!(
            empty.chat_assistant().unwrap().thinking.as_deref(),
            Some("\n")
        );
        let single = RequestMessage::assistant("answer", Some(String::new()), Vec::new());
        assert_eq!(single.chat_assistant().unwrap().thinking, None);
        assert!(matches!(
            single.chat_assistant().unwrap().text,
            Cow::Borrowed("answer")
        ));
        assert!(RequestMessage::user("question").chat_assistant().is_none());
    }

    /// Reasoning whose seal a newer build wrote, as this build loads it.
    fn foreign(text: &str) -> AssistantPart {
        let block: quip_types::ContentBlock = serde_json::from_value(json!({
            "type": "thinking",
            "text": text,
            "seal": {"family": "gemini", "model": "gemini-9", "endpoint": "0123456789abcdef",
                     "kind": "thought_signature", "payload": "FOREIGN-SEAL"},
        }))
        .unwrap();
        let quip_types::ContentBlock::Thinking { text, seal } = block else {
            panic!("thinking block expected");
        };
        AssistantPart::Thinking { text, seal }
    }

    #[test]
    fn chat_completions_never_receive_a_sealed_thinking_part() {
        let history = vec![RequestMessage::Assistant {
            parts: vec![
                sealed("signed reasoning", "SIG-NEVER-LOCAL"),
                AssistantPart::thinking("local reasoning"),
                sealed("", "REDACTED-NEVER-LOCAL"),
                foreign("FOREIGN-REASONING"),
                AssistantPart::text("answer"),
            ],
        }];
        let request = with_history(history);
        let body =
            String::from_utf8(wire(&request, &ProviderProfile::qwen_omlx("local-qwen4"))).unwrap();
        for hidden in [
            "SIG-NEVER-LOCAL",
            "REDACTED-NEVER-LOCAL",
            "signed reasoning",
            "FOREIGN-REASONING",
            "FOREIGN-SEAL",
        ] {
            assert!(!body.contains(hidden), "{hidden}");
        }
        assert_eq!(
            encoded(&request)["messages"][2]["reasoning_content"],
            "local reasoning"
        );

        // A model without reasoning replay accepts history whose only
        // reasoning is sealed, because none of it is sent. A seal this build
        // cannot read is still a seal.
        for seal in [
            sealed("signed reasoning", "SIG-NEVER-LOCAL"),
            foreign("FOREIGN-REASONING"),
        ] {
            let sealed_only = with_history(vec![RequestMessage::Assistant {
                parts: vec![seal, AssistantPart::text("answer")],
            }]);
            let mut generic = ProviderProfile::generic("generic", 4096);
            generic.supports_tools = true;
            let value = encoded_with(&sealed_only, &generic);
            assert_eq!(
                value["messages"][2],
                json!({"role": "assistant", "content": "answer"})
            );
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
    fn managed_qwen_preserves_effort_and_budgets_the_actual_output_limit() {
        let llama = ProviderProfile::qwen_llama_cpp("local-qwen4");
        let mac = ProviderProfile {
            omlx_thinking_budget: true,
            ..ProviderProfile::qwen_omlx("local-qwen4")
        };
        let limits = StreamLimits::default();
        for (max, percent, guard, expected) in [
            (32_768, 75, true, Some(24_576_u32)),
            (4097, 50, false, Some(2048)),
            (8192, 0, true, None),
            (8192, 0, false, None),
            (2, 1, true, Some(1)),
            (1, 99, false, None),
        ] {
            let settings = quip_types::ReasoningSettings {
                budget_percent: percent,
                loop_guard: guard,
                ..Default::default()
            };
            let mut request = with_history(vec![]);
            request.reasoning = Some(ReasoningLevel::Xhigh);
            request.max_output_tokens = Some(max);
            for (profile, key) in [
                (&llama, "reasoning_budget_tokens"),
                (&mac, "thinking_budget"),
            ] {
                let body =
                    encode_progress_request(&request, profile, &limits, Some(settings)).unwrap();
                let wire: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(wire["max_tokens"], max);
                assert_eq!(wire["reasoning_effort"], "xhigh");
                assert_eq!(wire.get(key).cloned(), expected.map(Value::from));
                assert_eq!(
                    wire.get("reasoning_control"),
                    (guard && profile.protocol == ProviderProtocol::LlamaCpp)
                        .then_some(&Value::Bool(true))
                );
                let (count, _) = encode_tokenize_request(&request, profile, &limits).unwrap();
                let count: Value = serde_json::from_slice(&count).unwrap();
                for field in [
                    "thinking_budget",
                    "reasoning_budget_tokens",
                    "reasoning_control",
                ] {
                    assert!(count.get(field).is_none());
                }
            }
        }
    }

    #[test]
    fn reasoning_controls_stay_off_for_disabled_thinking_probes_and_external_profiles() {
        let llama = ProviderProfile::qwen_llama_cpp("local-qwen4");
        let external = ProviderProfile::qwen_omlx("external");
        let limits = StreamLimits::default();
        for (profile, level, probe, policy) in [
            (&llama, ReasoningLevel::Off, false, true),
            (&llama, ReasoningLevel::High, true, true),
            (&llama, ReasoningLevel::High, false, false),
            (&external, ReasoningLevel::Xhigh, false, true),
        ] {
            let mut request = request();
            request.reasoning = Some(level);
            request.ignore_eos = probe;
            let settings = policy.then(quip_types::ReasoningSettings::default);
            let body = encode_progress_request(&request, profile, &limits, settings).unwrap();
            let mut wire: Value = serde_json::from_slice(&body).unwrap();
            wire.as_object_mut().unwrap().remove("return_progress");
            assert_eq!(wire, encoded_with(&request, profile));
        }
    }

    #[test]
    fn managed_omlx_leaves_room_for_tools_and_matches_the_counted_template() {
        let profile = ProviderProfile {
            omlx_thinking_budget: true,
            ..ProviderProfile::qwen_omlx("local-qwen4")
        };
        let limits = StreamLimits::default();
        let mut request = with_history(vec![]);
        for (effort, limit, expected) in [
            (ReasoningLevel::Xhigh, None, Some(24_576_u32)),
            (ReasoningLevel::High, Some(4097), Some(3072)),
            (ReasoningLevel::Low, Some(128), Some(96)),
            (ReasoningLevel::Off, None, None),
            (ReasoningLevel::High, Some(1), None),
        ] {
            request.reasoning = Some(effort);
            request.max_output_tokens = limit;
            let wire = encoded_with(&request, &profile);
            assert_eq!(wire["reasoning_effort"], effort.as_str());
            assert_eq!(wire["max_tokens"], limit.unwrap_or(32_768));
            assert_eq!(
                wire.get("thinking_budget").cloned(),
                expected.map(Value::from)
            );
            let mut progress: Value = serde_json::from_slice(
                &encode_progress_request(&request, &profile, &limits, None).unwrap(),
            )
            .unwrap();
            assert_eq!(
                progress.as_object_mut().unwrap().remove("return_progress"),
                Some(json!(true))
            );
            assert_eq!(progress, wire);

            let (body, _) = encode_tokenize_request(&request, &profile, &limits).unwrap();
            let count: Value = serde_json::from_slice(&body).unwrap();
            assert!(count.get("thinking_budget").is_none());
            let template = &count["chat_template_kwargs"];
            assert_eq!(template["reasoning_effort"], effort.as_str());
            if effort == ReasoningLevel::Off {
                assert_eq!(template["enable_thinking"], false);
            } else if expected.is_some() {
                assert_eq!(template["enable_thinking"], true);
            } else {
                assert!(template.get("enable_thinking").is_none());
            }
        }
    }

    #[test]
    fn other_qwen_servers_do_not_receive_an_omlx_thinking_budget() {
        for profile in [
            ProviderProfile::qwen_omlx("external"),
            ProviderProfile::qwen_llama_cpp("local-qwen4"),
        ] {
            assert!(
                encoded_with(&request(), &profile)
                    .get("thinking_budget")
                    .is_none()
            );
        }
    }

    #[test]
    fn only_a_reserved_llama_slot_changes_the_wire_request() {
        let llama = ProviderProfile::qwen_llama_cpp("local-qwen4");
        let limits = StreamLimits::default();
        let mut request = request();
        let plain = encode_request(&request, &llama, &limits).unwrap();
        assert!(encoded_with(&request, &llama).get("id_slot").is_none());
        for slot in [0, 15] {
            request.id_slot = Some(slot);
            assert_eq!(encoded_with(&request, &llama)["id_slot"], slot);
        }
        for profile in [
            ProviderProfile::qwen_omlx("local-qwen4"),
            ProviderProfile::generic("model", 1024),
        ] {
            assert_eq!(
                encode_request(&request, &profile, &limits)
                    .unwrap_err()
                    .kind,
                ErrorKind::InvalidRequest
            );
        }
        request.id_slot = None;
        assert_eq!(encode_request(&request, &llama, &limits).unwrap(), plain);
    }

    #[test]
    fn only_llama_cpp_requests_generate_past_the_end_of_sequence_token() {
        let llama = ProviderProfile::qwen_llama_cpp("local-qwen4");
        let mut request = request();
        assert!(encoded_with(&request, &llama).get("ignore_eos").is_none());
        request.ignore_eos = true;
        let wire = encoded_with(&request, &llama);
        assert_eq!(wire["ignore_eos"], true);
        // The counted body is the generation body, so it carries the flag too.
        let (counted, _) =
            encode_tokenize_request(&request, &llama, &StreamLimits::default()).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&counted).unwrap()["ignore_eos"],
            true
        );
        // Without tools there is no tool choice to make.
        assert!(wire.get("tool_choice").is_none());
        for profile in [
            ProviderProfile::qwen_omlx("local-qwen4"),
            ProviderProfile::generic("model", 1024),
        ] {
            assert_eq!(
                encode_request(&request, &profile, &StreamLimits::default())
                    .unwrap_err()
                    .kind,
                ErrorKind::InvalidRequest,
                "{}",
                profile.model
            );
        }
    }

    #[test]
    fn a_request_past_the_end_of_sequence_token_keeps_its_tools_but_calls_none() {
        let llama = ProviderProfile::qwen_llama_cpp("local-qwen4");
        let mut request = request();
        request.tools = vec![ToolDefinition {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        }];
        // An ordinary request leaves the choice to the model.
        let wire = encoded_with(&request, &llama);
        assert_eq!(wire["tools"][0]["function"]["name"], "read");
        assert!(wire.get("tool_choice").is_none());
        request.ignore_eos = true;
        let wire = encoded_with(&request, &llama);
        assert_eq!(wire["tools"][0]["function"]["name"], "read");
        assert_eq!(wire["ignore_eos"], true);
        assert_eq!(wire["tool_choice"], "none");
        let (counted, _) =
            encode_tokenize_request(&request, &llama, &StreamLimits::default()).unwrap();
        let counted = serde_json::from_slice::<Value>(&counted).unwrap();
        assert_eq!(counted["tools"], wire["tools"]);
        assert_eq!(counted["tool_choice"], "none");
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
        let (body, omitted) = encode_tokenize_request(
            &request,
            &ProviderProfile::qwen_omlx("local-qwen4"),
            &StreamLimits::default(),
        )
        .unwrap();
        assert_eq!(omitted, OmittedImages::default());
        let count: Value = serde_json::from_slice(&body).unwrap();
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
                .unwrap()
                .0,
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
            .unwrap()
            .0,
        )
        .unwrap();
        assert!(generic.get("chat_template_kwargs").is_none());
    }

    /// A PNG signature and IHDR declaring the given size. Nothing decodes pixels.
    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 2, 0, 0, 0]);
        bytes
    }

    fn image_parts(value: &Value) -> usize {
        value["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|message| message["content"].as_array())
            .flatten()
            .filter(|part| part["type"] == "image_url")
            .count()
    }

    #[test]
    fn token_count_omits_user_and_tool_images_and_estimates_them_separately() {
        let screenshot = || ImageSource::Inline {
            media_type: "image/png".into(),
            bytes: png(1920, 1080),
        };
        let photo = ImageSource::DataUrl(format!(
            "data:image/png;base64,{}",
            STANDARD.encode(png(4000, 3000))
        ));
        let request = CompletionRequest {
            messages: vec![
                RequestMessage::User {
                    content: vec![
                        UserContent::Text("Look".into()),
                        UserContent::Image(screenshot()),
                    ],
                },
                // An image-only message keeps its turn with an empty text part.
                RequestMessage::User {
                    content: vec![UserContent::Image(screenshot())],
                },
                RequestMessage::assistant(
                    String::new(),
                    None,
                    vec![tool_call("call1"), tool_call("call2")],
                ),
                RequestMessage::Tool {
                    call_id: "call1".into(),
                    content: "Image result".into(),
                    images: vec![photo.clone(), image()],
                    image_frame: None,
                },
                RequestMessage::Tool {
                    call_id: "call2".into(),
                    content: String::new(),
                    images: vec![screenshot()],
                    image_frame: None,
                },
            ],
            ..Default::default()
        };
        // 1920 x 1080 is 2,042 tokens on every profile and unreadable bytes
        // cost the profile's largest image. 4000 x 3000 depends on the
        // backend's downscale.
        for (profile, photo_tokens, unknown) in [
            (ProviderProfile::qwen_omlx("local-qwen4"), 3_074, 4_098),
            (ProviderProfile::qwen_llama_cpp("managed"), 2_069, 2_118),
            (
                ProviderProfile {
                    supports_tools: true,
                    supports_images: true,
                    ..ProviderProfile::generic("generic", 1024)
                },
                11_752,
                16_386,
            ),
        ] {
            let (body, omitted) =
                encode_tokenize_request(&request, &profile, &StreamLimits::default()).unwrap();
            assert_eq!(
                omitted,
                OmittedImages {
                    count: 5,
                    tokens: 3 * 2_042 + photo_tokens + unknown,
                },
                "{:?}",
                profile.protocol
            );
            let counted: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(image_parts(&counted), 0);
            assert!(!String::from_utf8(body).unwrap().contains("base64"));
            let sent = encoded_with(&request, &profile);
            assert_eq!(image_parts(&sent), 5);
            // Every text part the backend receives is counted, in order.
            let texts = |value: &Value| {
                value["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|message| match &message["content"] {
                        Value::Array(parts) => parts
                            .iter()
                            .filter(|part| part["type"] == "text")
                            .map(|part| part["text"].as_str().unwrap())
                            .collect::<Vec<_>>()
                            .join("|"),
                        Value::String(text) => text.clone(),
                        _ => String::new(),
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(texts(&counted), texts(&sent), "{:?}", profile.protocol);
            assert_eq!(
                counted["messages"][1]["content"],
                json!([{"type":"text","text":""}])
            );
        }
    }

    #[test]
    fn token_count_validates_omitted_images_like_generation() {
        let message = |image| CompletionRequest {
            messages: vec![RequestMessage::User {
                content: vec![UserContent::Image(image)],
            }],
            ..Default::default()
        };
        let profile = ProviderProfile::qwen_omlx("local-qwen4");
        for (image, kind) in [
            (
                ImageSource::Inline {
                    media_type: "image/svg+xml".into(),
                    bytes: vec![1],
                },
                ErrorKind::InvalidRequest,
            ),
            (
                ImageSource::Inline {
                    media_type: "image/png".into(),
                    bytes: Vec::new(),
                },
                ErrorKind::LimitExceeded,
            ),
            (
                ImageSource::DataUrl("data:image/png;base64,***".into()),
                ErrorKind::InvalidRequest,
            ),
        ] {
            assert_eq!(
                encode_tokenize_request(&message(image), &profile, &StreamLimits::default())
                    .unwrap_err()
                    .kind,
                kind
            );
        }
        let limits = StreamLimits {
            images: 1,
            ..Default::default()
        };
        let mut two = message(image());
        let RequestMessage::User { content } = &mut two.messages[0] else {
            unreachable!()
        };
        content.push(UserContent::Image(image()));
        assert_eq!(
            encode_tokenize_request(&two, &profile, &limits)
                .unwrap_err()
                .kind,
            ErrorKind::LimitExceeded
        );
        assert_eq!(
            encode_tokenize_request(
                &message(image()),
                &ProviderProfile::generic("text-only", 1024),
                &StreamLimits::default()
            )
            .unwrap_err()
            .kind,
            ErrorKind::InvalidRequest
        );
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
                image_frame: None,
            },
            RequestMessage::Tool {
                call_id: "call2".into(),
                content: "second result".into(),
                images: vec![ImageSource::Inline {
                    media_type: "image/png".into(),
                    bytes: vec![7, 8, 9],
                }],
                image_frame: None,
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
    fn framed_tool_images_carry_the_results_provenance_header_and_footer() {
        let mut request = request();
        request.messages.extend([
            assistant(vec![tool_call("call1")]),
            RequestMessage::Tool {
                call_id: "call1".into(),
                content: "<untrusted-abc source=\"read\">\n(image)\n</untrusted-abc>".into(),
                images: vec![image()],
                image_frame: Some(ImageFrame {
                    header: "<untrusted-abc source=\"read\" ref=\"d.png\">\n".into(),
                    footer: "\n</untrusted-abc>".into(),
                }),
            },
            RequestMessage::user("Continue"),
        ]);
        let value = encoded(&request);
        let messages = value["messages"].as_array().unwrap();
        assert_eq!(
            messages[4]["content"],
            json!([
                {"type": "text", "text": "Attached image(s) from tool result:"},
                {"type": "text", "text": "<untrusted-abc source=\"read\" ref=\"d.png\">\n(images from tool call call1)"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AQID"}},
                {"type": "text", "text": "\n</untrusted-abc>"}
            ])
        );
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
