//! Adapters between persisted context, provider requests, and tool artifacts.
//!
//! No model call or tool dispatch occurs here. Projection issues are execution
//! blockers; a caller must resolve them before constructing a provider request.

use crate::{
    compaction::{SummaryFailure, SummaryFinish, SummaryProvider, SummaryRequest, SummaryResponse},
    context::NativeProjection,
};
use quip_models::{
    AssistantPart, AssistantResponse, CompletionRequest, ErrorKind, FinishReason, ImageSource,
    ModelError, ModelProvider, RequestMessage, ToolCall, UserContent,
    catalog::ReasoningLevel,
    vision::{self, ImageDimensions},
};
use quip_store::BlobStore;
use quip_tools::{ToolError, ToolResult, native::ArtifactSink};
use quip_types::{
    BlobRef, ContentBlock, ItemTag, MAX_SKILL_BODY_BYTES, MAX_TEXT_BLOB_PREVIEW_BYTES, Message,
    ReasoningSeal, Role, TextBlobKind, ToolOutcome, TransientCause,
};
use std::{io::Read, sync::Arc};

#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    #[error("context has {0} unresolved projection issues")]
    UnresolvedContext(usize),
    #[error("context is not valid for this request: {0}")]
    Invalid(&'static str),
    #[error("request exceeds the {0} limit")]
    Limit(&'static str),
    #[error(transparent)]
    Blob(#[from] quip_store::StoreError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// The text a blocked image is sent as, the upstream `blockImages` placeholder.
pub const BLOCKED_IMAGE_TEXT: &str = "Image reading is disabled.";

/// Request construction has a separate memory bound from the model's token
/// window. The provider applies its own encoded-wire limits afterward.
#[derive(Clone, Debug)]
pub struct RequestOptions {
    pub reasoning: Option<ReasoningLevel>,
    pub max_output_tokens: Option<u32>,
    /// Generic endpoints can explicitly exclude reasoning history while the
    /// complete historical message remains in storage.
    pub replay_thinking: bool,
    /// Send each image in user input and tool results as
    /// [`BLOCKED_IMAGE_TEXT`], merging consecutive copies, as upstream does with
    /// `images.blockImages`. Images are not read, and the stored messages
    /// keep them.
    pub block_images: bool,
    pub max_messages: usize,
    pub max_text_bytes: usize,
    pub max_image_bytes: usize,
    pub max_total_image_bytes: usize,
    pub max_images: usize,
}

impl Default for RequestOptions {
    fn default() -> Self {
        Self {
            reasoning: Some(ReasoningLevel::High),
            max_output_tokens: Some(32_768),
            replay_thinking: true,
            block_images: false,
            max_messages: 100_000,
            max_text_bytes: 32 * 1024 * 1024,
            max_image_bytes: 16 * 1024 * 1024,
            max_total_image_bytes: 32 * 1024 * 1024,
            max_images: 16,
        }
    }
}

pub fn prepare_request(
    projection: &NativeProjection,
    blobs: &BlobStore,
    options: &RequestOptions,
) -> Result<CompletionRequest, BridgeError> {
    prepare_request_from(projection, 0, blobs, options)
}

/// [`prepare_request`] with only the projection's messages from index
/// `first` on, as a compaction that keeps them would leave the request
/// before its summary is added.
pub fn prepare_request_from(
    projection: &NativeProjection,
    first: usize,
    blobs: &BlobStore,
    options: &RequestOptions,
) -> Result<CompletionRequest, BridgeError> {
    if !projection.issues.is_empty() {
        return Err(BridgeError::UnresolvedContext(projection.issues.len()));
    }
    let conversation = projection.messages.get(first..).unwrap_or_default();
    if conversation.len() >= options.max_messages {
        return Err(BridgeError::Limit("message count"));
    }
    let mut budget = Budget {
        text: options.max_text_bytes,
        images: options.max_images,
        image_bytes: options.max_total_image_bytes,
    };
    // Charge each existing string before allocating the combined prompt.
    budget.text(projection.system.base_text().len())?;
    for text in projection.system.prompt_sections() {
        budget.text(text.len().saturating_add(2))?;
    }
    let prompt = projection.system.render_prompt();
    budget.text(conversation.len().saturating_add(1).saturating_mul(128))?;
    let mut messages = Vec::with_capacity(conversation.len() + 1);
    if !prompt.is_empty() {
        messages.push(RequestMessage::system(prompt));
    }
    for message in conversation {
        let mut text = String::new();
        let mut tool_text_seen = false;
        let mut thinking_seen = false;
        // An assistant message keeps each block in order, with its seal.
        let mut parts = Vec::new();
        let mut images = Vec::new();
        let mut user_content = Vec::new();
        let mut blocked = if options.block_images {
            BlockedImages::of(message)
        } else {
            None
        };
        for block in &message.content {
            budget.text(64)?;
            match blocked.as_mut().map(|blocked| blocked.next(block)) {
                Some(Blocked::Merged) => continue,
                Some(Blocked::Placeholder) => {
                    budget.text(BLOCKED_IMAGE_TEXT.len())?;
                    if message.role == Role::User {
                        user_content.push(UserContent::Text(BLOCKED_IMAGE_TEXT.to_owned()));
                    } else {
                        join_boundary(&mut text, &mut tool_text_seen, &mut budget)?;
                        text.push_str(BLOCKED_IMAGE_TEXT);
                    }
                    continue;
                }
                Some(Blocked::Kept) | None => {}
            }
            match block {
                ContentBlock::Text { text: value, item } => {
                    budget.text(value.len())?;
                    match message.role {
                        Role::User => user_content.push(UserContent::Text(value.clone())),
                        Role::Assistant => {
                            charge_item(item.as_deref(), &mut budget)?;
                            parts.push(AssistantPart::Text {
                                text: value.clone(),
                                item: item.clone(),
                            });
                        }
                        Role::Tool | Role::System => {
                            if message.role == Role::Tool {
                                join_boundary(&mut text, &mut tool_text_seen, &mut budget)?;
                            }
                            text.push_str(value);
                        }
                    }
                }
                ContentBlock::Thinking { text: value, seal } => {
                    if message.role != Role::Assistant {
                        return Err(BridgeError::Invalid("reasoning requires an assistant role"));
                    }
                    if options.replay_thinking {
                        budget.text(value.len())?;
                        charge_seal(seal.as_deref(), &mut budget)?;
                        charge_boundary(&mut thinking_seen, &mut budget)?;
                        parts.push(AssistantPart::Thinking {
                            text: value.clone(),
                            seal: seal.clone(),
                        });
                    }
                }
                ContentBlock::TextBlob {
                    source,
                    preview,
                    kind,
                    seal,
                    item,
                } => {
                    if preview.len() > MAX_TEXT_BLOB_PREVIEW_BYTES {
                        return Err(BridgeError::Limit("text blob preview byte"));
                    }
                    if *kind == TextBlobKind::Thinking {
                        if message.role != Role::Assistant {
                            return Err(BridgeError::Invalid(
                                "reasoning requires an assistant role",
                            ));
                        }
                        if !options.replay_thinking {
                            continue;
                        }
                    }
                    if *kind == TextBlobKind::Thinking {
                        charge_seal(seal.as_deref(), &mut budget)?;
                    }
                    let body = load_text(source, "text/plain", None, blobs, &mut budget)?;
                    if *kind == TextBlobKind::Thinking {
                        charge_boundary(&mut thinking_seen, &mut budget)?;
                        parts.push(AssistantPart::Thinking {
                            text: body,
                            seal: seal.clone(),
                        });
                    } else {
                        match message.role {
                            Role::User => user_content.push(UserContent::Text(body)),
                            Role::Assistant => {
                                charge_item(item.as_deref(), &mut budget)?;
                                parts.push(AssistantPart::Text {
                                    text: body,
                                    item: item.clone(),
                                });
                            }
                            Role::Tool | Role::System => {
                                if message.role == Role::Tool {
                                    join_boundary(&mut text, &mut tool_text_seen, &mut budget)?;
                                }
                                text.push_str(&body);
                            }
                        }
                    }
                }
                ContentBlock::Skill {
                    name,
                    source_path,
                    source,
                } => {
                    if message.role != Role::Tool {
                        return Err(BridgeError::Invalid(
                            "loaded skills require a tool result role",
                        ));
                    }
                    budget.text(
                        name.len()
                            .saturating_add(source_path.len())
                            .saturating_add(source.sha256.len())
                            .saturating_add(64),
                    )?;
                    let body = load_text(
                        source,
                        "text/markdown",
                        Some(MAX_SKILL_BODY_BYTES),
                        blobs,
                        &mut budget,
                    )?;
                    join_boundary(&mut text, &mut tool_text_seen, &mut budget)?;
                    text.push_str(&format!(
                        "Loaded skill: {name}\nSource: {source_path}\nRevision: {}\n\n",
                        source.sha256
                    ));
                    text.push_str(&body);
                }
                ContentBlock::ToolCall {
                    call_id,
                    name,
                    arguments,
                    item,
                } => {
                    if message.role != Role::Assistant || !arguments.is_object() {
                        return Err(BridgeError::Invalid(
                            "tool calls require assistant role and object arguments",
                        ));
                    }
                    // Bound before cloning the caller's JSON value.
                    charge_json(arguments, &mut budget)?;
                    budget.text(call_id.len().saturating_add(name.len()))?;
                    charge_item(item.as_deref(), &mut budget)?;
                    parts.push(AssistantPart::ToolCall {
                        call: ToolCall {
                            id: call_id.clone(),
                            name: name.clone(),
                            arguments: arguments.clone(),
                        },
                        item: item.clone(),
                    });
                }
                ContentBlock::Image { source } => {
                    if !matches!(message.role, Role::User | Role::Tool) {
                        return Err(BridgeError::Invalid("images require user or tool role"));
                    }
                    let image = load_image(source, blobs, options, &mut budget)?;
                    if message.role == Role::User {
                        user_content.push(UserContent::Image(image));
                    } else {
                        images.push(image);
                    }
                }
                ContentBlock::Resource {
                    source,
                    description,
                } => {
                    let reference = resource_text(source, description, &mut budget)?;
                    match message.role {
                        Role::User => user_content.push(UserContent::Text(reference)),
                        Role::Assistant => parts.push(AssistantPart::text(reference)),
                        Role::Tool | Role::System => {
                            if message.role == Role::Tool {
                                join_boundary(&mut text, &mut tool_text_seen, &mut budget)?;
                            }
                            text.push_str(&reference);
                        }
                    }
                }
            }
        }
        messages.push(match message.role {
            Role::System => {
                return Err(BridgeError::Invalid(
                    "system messages must be projected into system state",
                ));
            }
            Role::User => RequestMessage::User {
                content: user_content,
            },
            Role::Assistant => RequestMessage::Assistant { parts },
            Role::Tool => {
                let call_id = message
                    .tool_call_id
                    .as_ref()
                    .filter(|value| !value.is_empty())
                    .ok_or(BridgeError::Invalid(
                        "tool result needs its original call ID",
                    ))?;
                budget.text(call_id.len())?;
                RequestMessage::Tool {
                    call_id: call_id.clone(),
                    content: text,
                    images,
                }
            }
        });
    }
    for definition in &projection.system.tools {
        budget.text(96)?;
        budget.text(
            definition
                .name
                .len()
                .saturating_add(definition.description.len()),
        )?;
        charge_json(&definition.parameters, &mut budget)?;
    }
    Ok(CompletionRequest {
        messages,
        tools: projection.system.tools.clone(),
        reasoning: options.reasoning,
        sampling: None,
        max_output_tokens: options.max_output_tokens,
        ignore_eos: false,
    })
}

/// Only complete provider output can become an executable assistant message.
/// A response with parts keeps their order and seals; its tool calls, its
/// text and its thinking must agree with the response's fields, which decide
/// whether the turn continues and what the live preview showed.
pub fn assistant_message(
    response: AssistantResponse,
    model: String,
) -> Result<Message, BridgeError> {
    if !matches!(
        response.finish_reason,
        FinishReason::Stop | FinishReason::ToolCalls
    ) {
        return Err(BridgeError::Invalid(
            "provider response did not finish successfully",
        ));
    }
    if (response.finish_reason == FinishReason::ToolCalls) != !response.tool_calls.is_empty() {
        return Err(BridgeError::Invalid(
            "provider finish reason disagrees with its tool calls",
        ));
    }
    if response.text.is_empty() && response.tool_calls.is_empty() {
        return Err(BridgeError::Invalid(
            "provider returned no answer or tool calls",
        ));
    }
    let parts = if response.parts.is_empty() {
        let mut parts = Vec::with_capacity(response.tool_calls.len() + 2);
        parts.push(AssistantPart::thinking(response.thinking));
        parts.push(AssistantPart::text(response.text));
        parts.extend(
            response
                .tool_calls
                .into_iter()
                .map(AssistantPart::tool_call),
        );
        parts
    } else {
        let calls = response.parts.iter().filter_map(|part| match part {
            AssistantPart::ToolCall { call, .. } => Some(call),
            _ => None,
        });
        let text = response
            .parts
            .iter()
            .filter_map(|part| match part {
                AssistantPart::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        // Sealed or not, thinking streams into one field, as text does.
        let thinking = response
            .parts
            .iter()
            .filter_map(|part| match part {
                AssistantPart::Thinking { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        if !calls.eq(response.tool_calls.iter())
            || text != response.text
            || thinking != response.thinking
        {
            return Err(BridgeError::Invalid(
                "provider response parts disagree with its output",
            ));
        }
        response.parts
    };
    let mut call_ids = std::collections::BTreeSet::new();
    let mut content = Vec::with_capacity(parts.len());
    for part in parts {
        match part {
            // Redacted reasoning has no readable text, only its seal.
            AssistantPart::Thinking { text, seal } if !text.is_empty() || seal.is_some() => {
                content.push(ContentBlock::Thinking { text, seal });
            }
            AssistantPart::Thinking { .. } => {}
            AssistantPart::Text { text, item } if !text.is_empty() => {
                content.push(ContentBlock::Text { text, item });
            }
            AssistantPart::Text { .. } => {}
            AssistantPart::ToolCall { call, item } => {
                if call.id.is_empty()
                    || call.name.is_empty()
                    || !call.arguments.is_object()
                    || !call_ids.insert(call.id.clone())
                {
                    return Err(BridgeError::Invalid("provider tool call is incomplete"));
                }
                content.push(ContentBlock::ToolCall {
                    call_id: call.id,
                    name: call.name,
                    arguments: call.arguments,
                    item,
                });
            }
        }
    }
    Ok(Message {
        role: Role::Assistant,
        content,
        tool_call_id: None,
        model: Some(model),
        usage: Some(response.usage),
    })
}

/// Runtime metadata remains separate from the model-visible outcome. Any full
/// output reference must survive even if an extension omitted its Resource block.
pub fn tool_outcome(mut result: ToolResult) -> ToolOutcome {
    if let Some(reference) = result.full_output
        && !result.content.iter().any(
            |block| matches!(block, ContentBlock::Resource { source, .. } if source == &reference),
        )
    {
        result.content.push(ContentBlock::Resource {
            source: reference,
            description: "Full tool output".into(),
        });
    }
    ToolOutcome {
        content: result.content,
        is_error: result.is_error,
        structured_content: result.structured_content,
    }
}

pub fn tool_message(call_id: String, outcome: &ToolOutcome) -> Message {
    let mut content = Vec::new();
    if outcome.is_error {
        content.push(ContentBlock::text("Tool reported an error:"));
    }
    content.extend(outcome.content.clone());
    Message {
        role: Role::Tool,
        content,
        tool_call_id: Some(call_id),
        model: None,
        usage: None,
    }
}

pub struct StoredArtifacts(pub Arc<BlobStore>);

/// Compaction uses the same provider as normal inference. Admission remains
/// the runtime caller's responsibility; dropping preparation drops this stream.
pub struct ProviderSummarizer<'a>(pub &'a ModelProvider);

impl SummaryProvider for ProviderSummarizer<'_> {
    async fn summarize(
        &mut self,
        request: SummaryRequest<'_>,
    ) -> Result<SummaryResponse, SummaryFailure> {
        summarize(self.0, request, &mut None).await
    }
}

/// The executor's summarizer for in-turn compaction. It keeps the model error
/// of a transient summary failure, so the turn backs off and retries instead
/// of blocking. Its failures read exactly as [`ProviderSummarizer`]'s, and
/// manual compaction and branch summaries keep using that one.
pub(crate) struct InTurnSummarizer<'a> {
    provider: &'a ModelProvider,
    /// The latest request's transient failure, if it had one.
    pub(crate) transient: Option<ModelError>,
}

impl<'a> InTurnSummarizer<'a> {
    pub(crate) fn new(provider: &'a ModelProvider) -> Self {
        Self {
            provider,
            transient: None,
        }
    }
}

impl SummaryProvider for InTurnSummarizer<'_> {
    async fn summarize(
        &mut self,
        request: SummaryRequest<'_>,
    ) -> Result<SummaryResponse, SummaryFailure> {
        let mut failed = None;
        let result = summarize(self.provider, request, &mut failed).await;
        self.transient = failed.filter(ModelError::is_transient);
        result
    }
}

/// `failed` receives the model error behind a provider failure.
async fn summarize(
    provider: &ModelProvider,
    request: SummaryRequest<'_>,
    failed: &mut Option<ModelError>,
) -> Result<SummaryResponse, SummaryFailure> {
    if !request.tools.is_empty() {
        return Err(SummaryFailure::InvalidRequest(
            "summaries cannot declare tools".into(),
        ));
    }
    let max_output_tokens = u32::try_from(request.max_output_tokens).map_err(|_| {
        SummaryFailure::InvalidRequest("summary output exceeds provider range".into())
    })?;
    let mut messages = vec![
        RequestMessage::system(request.system_prompt),
        RequestMessage::user(format!("Previous summary:\n{}", request.previous_summary)),
        RequestMessage::user(format!(
            "Transcript segment:\n{}",
            request.transcript_segment
        )),
    ];
    if let Some(focus) = request.focus {
        messages.push(RequestMessage::user(format!("Additional focus: {focus}")));
    }
    let request = CompletionRequest {
        messages,
        tools: Vec::new(),
        reasoning: provider.summary_reasoning(),
        sampling: None,
        max_output_tokens: Some(max_output_tokens),
        ignore_eos: false,
    };
    let mut fail = |error: ModelError| {
        *failed = Some(error.clone());
        summary_failure(error)
    };
    let mut stream = provider.stream(request).await.map_err(&mut fail)?;
    loop {
        match stream.next_event().await {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(error) => {
                if !stream.partial().tool_calls.is_empty() {
                    return Err(SummaryFailure::InvalidRequest(
                        "summary attempted a tool call".into(),
                    ));
                }
                if error.kind == ErrorKind::Truncated
                    && stream.partial().finish_reason == Some(FinishReason::Length)
                {
                    return Ok(SummaryResponse {
                        finish: SummaryFinish::Length,
                        content: Vec::new(),
                    });
                }
                return Err(fail(error));
            }
        }
    }
    let response = stream.into_result().map_err(fail)?;
    if !response.tool_calls.is_empty() {
        return Err(SummaryFailure::InvalidRequest(
            "summary attempted a tool call".into(),
        ));
    }
    Ok(SummaryResponse::text(response.text))
}

fn summary_failure(error: ModelError) -> SummaryFailure {
    match error.kind {
        // The model does not fit in the memory free now; a shorter chunk
        // would be refused the same way.
        ErrorKind::MemoryAdmission if error.transient == Some(TransientCause::Memory) => {
            SummaryFailure::Backend(error.message)
        }
        ErrorKind::ContextOverflow | ErrorKind::MemoryAdmission => {
            SummaryFailure::Capacity(error.message)
        }
        ErrorKind::Transport | ErrorKind::RateLimited => SummaryFailure::Transport(error.message),
        ErrorKind::Authentication => SummaryFailure::Authentication(error.message),
        ErrorKind::InvalidRequest | ErrorKind::LimitExceeded => {
            SummaryFailure::InvalidRequest(error.message)
        }
        ErrorKind::Cancelled => SummaryFailure::Cancelled,
        _ => SummaryFailure::Backend(error.message),
    }
}

impl ArtifactSink for StoredArtifacts {
    fn is_ephemeral(&self) -> bool {
        self.0.is_ephemeral()
    }

    fn store(
        &self,
        media_type: &str,
        reader: &mut dyn Read,
        max_bytes: u64,
    ) -> Result<BlobRef, ToolError> {
        self.0
            .put(reader, media_type, max_bytes)
            .map_err(|error| ToolError::Artifact(error.to_string()))
    }
    fn open(&self, reference: &BlobRef) -> Result<Box<dyn Read + Send>, ToolError> {
        self.0
            .open_reader(reference)
            .map(|reader| Box::new(reader) as Box<dyn Read + Send>)
            .map_err(|error| ToolError::Artifact(error.to_string()))
    }
}

struct Budget {
    text: usize,
    images: usize,
    image_bytes: usize,
}

/// How many times `message` carries [`BLOCKED_IMAGE_TEXT`] in a request that
/// blocks images: once for each image that follows neither another image nor
/// that text.
pub fn blocked_image_placeholders(message: &Message) -> usize {
    BlockedImages::of(message).map_or(0, |mut blocked| {
        message
            .content
            .iter()
            .filter(|block| blocked.next(block) == Blocked::Placeholder)
            .count()
    })
}

/// The upstream `blockImages` rewrite of one user or tool message, block by block
/// (`sdk.js:161-190`): each image becomes [`BLOCKED_IMAGE_TEXT`], and that
/// text right after the same text is dropped, so consecutive copies merge.
/// Only messages that have images are rewritten.
struct BlockedImages {
    /// The previous block was, or became, the placeholder text.
    after_placeholder: bool,
}

/// What [`BlockedImages`] makes of one block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Blocked {
    /// Sent as it is.
    Kept,
    /// An image, sent as the placeholder text.
    Placeholder,
    /// The placeholder text, from an image or the message itself, right after
    /// the same text. It is not sent.
    Merged,
}

impl BlockedImages {
    /// `None` when the rewrite leaves `message` as it is.
    fn of(message: &Message) -> Option<Self> {
        (matches!(message.role, Role::User | Role::Tool)
            && message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Image { .. })))
        .then_some(Self {
            after_placeholder: false,
        })
    }

    fn next(&mut self, block: &ContentBlock) -> Blocked {
        let (placeholder, image) = match block {
            ContentBlock::Image { .. } => (true, true),
            ContentBlock::Text { text, .. } => (text == BLOCKED_IMAGE_TEXT, false),
            _ => (false, false),
        };
        let after_placeholder = std::mem::replace(&mut self.after_placeholder, placeholder);
        if placeholder && after_placeholder {
            Blocked::Merged
        } else if image {
            Blocked::Placeholder
        } else {
            Blocked::Kept
        }
    }
}

fn join_boundary(
    text: &mut String,
    seen: &mut bool,
    budget: &mut Budget,
) -> Result<(), BridgeError> {
    if charge_boundary(seen, budget)? {
        text.push('\n');
    }
    Ok(())
}

/// Charge the newline that joins a block to the previous one of its kind, as
/// Chat Completions sends them. Returns whether one was charged.
/// A seal is cloned into the request, whatever its target later sends.
fn charge_seal(seal: Option<&ReasoningSeal>, budget: &mut Budget) -> Result<(), BridgeError> {
    seal.map_or(Ok(()), |seal| budget.text(seal.byte_length()))
}

/// So is an item tag.
fn charge_item(item: Option<&ItemTag>, budget: &mut Budget) -> Result<(), BridgeError> {
    item.map_or(Ok(()), |item| budget.text(item.byte_length()))
}

fn charge_boundary(seen: &mut bool, budget: &mut Budget) -> Result<bool, BridgeError> {
    let joined = *seen;
    if joined {
        budget.text(1)?;
    }
    *seen = true;
    Ok(joined)
}
impl Budget {
    fn text(&mut self, length: usize) -> Result<(), BridgeError> {
        self.text = self
            .text
            .checked_sub(length)
            .ok_or(BridgeError::Limit("text byte"))?;
        Ok(())
    }
}

fn charge_json(value: &impl serde::Serialize, budget: &mut Budget) -> Result<(), BridgeError> {
    struct Counter<'a>(&'a mut Budget);
    impl std::io::Write for Counter<'_> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.text(bytes.len()).map_err(std::io::Error::other)?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Counter(budget), value).map_err(|_| BridgeError::Limit("text byte"))
}

fn resource_text(
    source: &BlobRef,
    description: &str,
    budget: &mut Budget,
) -> Result<String, BridgeError> {
    budget.text(description.len().saturating_add(80))?;
    charge_json(source, budget)?;
    let reference = serde_json::to_string(source)
        .map_err(|_| BridgeError::Invalid("invalid blob reference"))?;
    Ok(format!(
        "\nStored content: {description}\nRetrieve with the read tool using blob={reference}\n"
    ))
}

fn load_text(
    source: &BlobRef,
    media_type: &str,
    maximum: Option<usize>,
    blobs: &BlobStore,
    budget: &mut Budget,
) -> Result<String, BridgeError> {
    if source.media_type != media_type {
        return Err(BridgeError::Invalid("text blob media type is unsupported"));
    }
    let length =
        usize::try_from(source.byte_length).map_err(|_| BridgeError::Limit("text byte"))?;
    if maximum.is_some_and(|maximum| length > maximum) {
        return Err(BridgeError::Limit("skill body byte"));
    }
    // Charge the complete body before verification or allocation. The display
    // preview is never a substitute for missing or oversized context.
    budget.text(length)?;
    let mut reader = blobs.open_reader(source)?;
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes)?;
    let mut extra = [0; 1];
    if reader.read(&mut extra)? != 0 {
        return Err(BridgeError::Invalid(
            "text blob size changed after verification",
        ));
    }
    String::from_utf8(bytes).map_err(|_| BridgeError::Invalid("text blob is not valid UTF-8"))
}

/// Width and height from a stored image's header. Missing, corrupt, and
/// unrecognized blobs report none, so callers fall back to an upper bound.
pub fn stored_image_dimensions(blobs: &BlobStore, source: &BlobRef) -> Option<ImageDimensions> {
    vision::read_image_dimensions(blobs.open_reader(source).ok()?)
}

fn load_image(
    source: &BlobRef,
    blobs: &BlobStore,
    options: &RequestOptions,
    budget: &mut Budget,
) -> Result<ImageSource, BridgeError> {
    if !matches!(
        source.media_type.as_str(),
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    ) || source.byte_length == 0
    {
        return Err(BridgeError::Invalid("image type or length is unsupported"));
    }
    let length =
        usize::try_from(source.byte_length).map_err(|_| BridgeError::Limit("image byte"))?;
    if length > options.max_image_bytes || budget.images == 0 {
        return Err(BridgeError::Limit("image byte/count"));
    }
    budget.image_bytes = budget
        .image_bytes
        .checked_sub(length)
        .ok_or(BridgeError::Limit("total image byte"))?;
    budget.images -= 1;
    let mut reader = blobs
        .open_reader(source)?
        .take(source.byte_length.saturating_add(1));
    let mut bytes = Vec::with_capacity(length);
    reader.read_to_end(&mut bytes)?;
    if bytes.len() != length {
        return Err(BridgeError::Invalid(
            "image size changed after verification",
        ));
    }
    Ok(ImageSource::Inline {
        media_type: source.media_type.clone(),
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_tools::{
        Cancellation, NativeTools, ObserverFuture, ProcessObserver, ToolContext, ToolLimits,
    };
    use quip_types::ProcessIdentity;

    struct NoProcess;

    impl ProcessObserver for NoProcess {
        fn spawned(&self, _: ProcessIdentity) -> ObserverFuture<'_> {
            panic!("this test only reads a blob")
        }
    }

    #[tokio::test]
    async fn ephemeral_tool_capture_works_without_a_writable_temp_directory() {
        // Run the reader in another process so parallel tests keep their TMPDIR.
        const CHILD: &str = "QUIP_TEST_EPHEMERAL_CAPTURE";
        if std::env::var_os(CHILD).is_none() {
            let thread = std::thread::current();
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", thread.name().unwrap()])
                .env(CHILD, "1")
                .env("TMPDIR", "/dev/null")
                .output()
                .unwrap();
            assert!(
                child.status.success(),
                "{}{}",
                String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr)
            );
            assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
            return;
        }
        assert!(tempfile::tempfile().is_err());
        let blobs = Arc::new(BlobStore::in_memory());
        let bytes = [b'x'; 512];
        let source = blobs.put(&bytes[..], "text/plain", 512).unwrap();
        let context = ToolContext {
            cwd: std::env::current_dir().unwrap(),
            shell: "/bin/sh".into(),
            exec_helper: "/unused".into(),
            environment: Vec::new(),
            limits: ToolLimits {
                max_inline_bytes: 128,
                ..ToolLimits::default()
            },
            artifacts: Arc::new(StoredArtifacts(blobs.clone())),
            process_observer: Arc::new(NoProcess),
            jobs: None,
        };
        let output = NativeTools::new()
            .execute(
                "read",
                serde_json::json!({ "blob": source, "byte_limit": 512 }),
                &context,
                Cancellation::new(),
            )
            .await
            .unwrap();
        assert_eq!(output.content[0], ContentBlock::text("x".repeat(128)));
        let full_output = output.full_output.unwrap();
        assert_eq!(full_output.media_type, "application/octet-stream");
        assert_eq!(blobs.read_range(&full_output, 0, 512).unwrap(), bytes);
    }
}
