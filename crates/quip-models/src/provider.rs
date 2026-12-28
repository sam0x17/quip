use crate::{
    AssistantResponse, CompletionRequest, ErrorKind, MemoryRejection, ModelError, ModelEvent,
    PartialResponse, ProviderProfile, ProviderProtocol, Result, StreamLimits, TokenCount,
    TokenCountExactness, TransientCause,
    assembler::Assembler,
    classify::{self, ErrorBody},
    request::{encode_progress_request, encode_request, encode_tokenize_request},
    sse::{SseDecoder, SseError, SseEvent},
    token_count::{decode_count, decode_llama_count},
    wire::{
        anthropic::AnthropicStream, claude_session::ClaudeSessionStream,
        codex_pipe::CodexPipeStream, responses::ResponsesStream,
    },
};
use bytes::Bytes;
use reqwest::{Client, Response, Url};
use std::{collections::VecDeque, fmt, sync::Arc, time::Duration};
use tokio::sync::{Mutex, OwnedMutexGuard, Semaphore};

mod reasoning;
mod repetition;
pub(crate) mod timing;

/// Local inference bypasses ambient proxies unless the caller opts in.
#[derive(Clone, Default)]
pub enum ProxyPolicy {
    #[default]
    Disabled,
    Environment,
    Explicit(String),
}

impl fmt::Debug for ProxyPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Disabled => "Disabled",
            Self::Environment => "Environment",
            Self::Explicit(_) => "Explicit([redacted])",
        })
    }
}

#[derive(Clone)]
pub struct EndpointConfig {
    endpoint: Url,
    tokenizer_endpoint: Option<Url>,
    api_key: Option<String>,
    proxy: ProxyPolicy,
    connect_timeout: Duration,
    read_timeout: Duration,
}

impl fmt::Debug for EndpointConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EndpointConfig")
            .field("endpoint", &"[configured endpoint]")
            .field("tokenizer_configured", &self.tokenizer_endpoint.is_some())
            .field("api_key", &self.api_key.as_ref().map(|_| "[redacted]"))
            .field("proxy", &self.proxy)
            .field("connect_timeout", &self.connect_timeout)
            .field("read_timeout", &self.read_timeout)
            .finish()
    }
}

impl EndpointConfig {
    /// The full chat-completions URL, including any required query parameters.
    pub fn new(endpoint: &str) -> Result<Self> {
        if endpoint.len() > 16 * 1024 {
            return Err(ModelError::new(
                ErrorKind::InvalidRequest,
                "model endpoint URL is too long",
            ));
        }
        let endpoint = Url::parse(endpoint).map_err(|_| {
            ModelError::new(ErrorKind::InvalidRequest, "invalid model endpoint URL")
        })?;
        if !matches!(endpoint.scheme(), "http" | "https") || endpoint.host_str().is_none() {
            return Err(ModelError::new(
                ErrorKind::InvalidRequest,
                "model endpoint must use HTTP or HTTPS",
            ));
        }
        if !endpoint.username().is_empty() || endpoint.password().is_some() {
            return Err(ModelError::new(
                ErrorKind::InvalidRequest,
                "endpoint userinfo is unsupported; supply authentication explicitly",
            ));
        }
        if endpoint.fragment().is_some() {
            return Err(ModelError::new(
                ErrorKind::InvalidRequest,
                "model endpoint fragments are unsupported",
            ));
        }
        Ok(Self {
            endpoint,
            tokenizer_endpoint: None,
            api_key: None,
            proxy: ProxyPolicy::Disabled,
            connect_timeout: Duration::from_secs(15),
            read_timeout: Duration::from_secs(3600),
        })
    }

    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    /// Configure the backend's matching count URL (`/tokenize` for oMLX,
    /// `/v1/chat/completions/input_tokens` for the pinned llama.cpp server).
    /// Counting shares authentication, proxy policy, and inference admission.
    pub fn with_tokenizer_endpoint(mut self, endpoint: &str) -> Result<Self> {
        self.tokenizer_endpoint = Some(Self::new(endpoint)?.endpoint);
        Ok(self)
    }

    pub fn with_proxy_policy(mut self, proxy: ProxyPolicy) -> Self {
        self.proxy = proxy;
        self
    }

    /// Read timeout measures inactivity, not total inference duration.
    pub fn with_timeouts(mut self, connect: Duration, read: Duration) -> Result<Self> {
        if connect.is_zero() || read.is_zero() {
            return Err(ModelError::new(
                ErrorKind::InvalidRequest,
                "model timeouts must be nonzero",
            ));
        }
        self.connect_timeout = connect;
        self.read_timeout = read;
        Ok(self)
    }
}

/// One managed Mac row can serve several requests under a single
/// admission, including summary chunks, retries and the final answer.
struct RowStores {
    writer: Arc<Semaphore>,
    hold: Duration,
    pending: Arc<Mutex<bool>>,
}

impl RowStores {
    async fn begin(&self) -> Result<OwnedMutexGuard<bool>> {
        let mut pending = self.pending.clone().lock_owned().await;
        if *pending {
            // The preceding stream may still occupy this row. Use the
            // same writer queue as the final hold at admission release.
            let _writer = self.writer.acquire().await.map_err(|_| {
                ModelError::new(ErrorKind::Cancelled, "the Mac cache store queue closed")
            })?;
            tokio::time::sleep(self.hold).await;
        }
        // Cancellation or a lost response can still leave a store pending.
        *pending = true;
        Ok(pending)
    }
}

type WorkerCheck = std::pin::Pin<Box<dyn Future<Output = Result<()>> + Send>>;

/// One prepared request, tied to its reservation until the send boundary.
/// A rejected encoding drops the check without marking a stream active.
pub struct LlamaSlot {
    id: u32,
    output: u32,
    check: Option<WorkerCheck>,
    refused: Option<Box<dyn FnOnce() + Send>>,
    dispatch: Box<dyn FnOnce() -> Result<()> + Send>,
}

impl LlamaSlot {
    pub fn new(
        id: u32,
        output: u32,
        dispatch: impl FnOnce() -> Result<()> + Send + 'static,
    ) -> Self {
        Self {
            id,
            output,
            check: None,
            refused: None,
            dispatch: Box::new(dispatch),
        }
    }

    /// Verify the worker after encoding and before marking the stream sent.
    /// Cancellation here leaves the reservation undispatched.
    pub fn with_worker_check(
        mut self,
        check: impl Future<Output = Result<()>> + Send + 'static,
    ) -> Self {
        self.check = Some(Box::pin(check));
        self
    }

    /// Notify the route only if the worker check or the final, atomic
    /// dispatch check refused this preparation. A missing response, a
    /// failed connection, and a dropped future provide no such proof.
    pub fn on_refusal(mut self, refused: impl FnOnce() + Send + 'static) -> Self {
        self.refused = Some(Box::new(refused));
        self
    }
}

type Interrupted = std::pin::Pin<Box<dyn Future<Output = ModelError> + Send>>;

struct DispatchGuard {
    check: Box<dyn Fn() -> Result<()> + Send + Sync>,
    interrupted: Box<dyn Fn() -> Interrupted + Send + Sync>,
}

impl DispatchGuard {
    /// Preserve a worker's authorization when a controller adds its own
    /// policy. The outer guard can redirect an unsent request before the
    /// worker check, and either policy may interrupt a pending check.
    fn wrap(self, inner: Arc<Self>) -> Self {
        let stop = inner.clone();
        Self {
            check: Box::new(move || {
                (self.check)()?;
                (inner.check)()
            }),
            interrupted: Box::new(move || {
                let outer = (self.interrupted)();
                let inner = (stop.interrupted)();
                Box::pin(async move {
                    tokio::select! {
                        biased;
                        error = outer => error,
                        error = inner => error,
                    }
                })
            }),
        }
    }
}

struct SlotBinding {
    model: String,
    check_count: Box<dyn Fn() -> Result<()> + Send + Sync>,
    take: Box<dyn Fn() -> Result<LlamaSlot> + Send + Sync>,
}

#[derive(Clone)]
pub struct OpenAiProvider {
    client: Client,
    skip_cache_store: bool,
    row_stores: Option<Arc<RowStores>>,
    row_dispatch: Option<Arc<dyn Fn(bool) -> Result<()> + Send + Sync>>,
    slot: Option<Arc<SlotBinding>>,
    dispatch_guard: Option<Arc<DispatchGuard>>,
    prompt_progress: bool,
    managed_reasoning: bool,
    config: EndpointConfig,
    profile: ProviderProfile,
    limits: StreamLimits,
}

impl fmt::Debug for OpenAiProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiProvider")
            .field("config", &self.config)
            .field("profile", &self.profile)
            .field("limits", &self.limits)
            .finish()
    }
}

impl OpenAiProvider {
    pub fn new(
        config: EndpointConfig,
        profile: ProviderProfile,
        limits: StreamLimits,
    ) -> Result<Self> {
        if profile.model.is_empty()
            || profile.max_output_tokens == 0
            || limits.request_bytes == 0
            || limits.aggregate_bytes == 0
            || limits.sse_line_bytes == 0
            || limits.sse_event_bytes == 0
            || limits.max_events == 0
        {
            return Err(ModelError::new(
                ErrorKind::InvalidRequest,
                "model identifiers and transport limits must be nonempty",
            ));
        }
        if config
            .api_key
            .as_ref()
            .is_some_and(|key| key.len() > 8192 || key.chars().any(char::is_control))
            || matches!(&config.proxy, ProxyPolicy::Explicit(url) if url.len() > 16 * 1024)
        {
            return Err(ModelError::new(
                ErrorKind::InvalidRequest,
                "model authentication or proxy configuration exceeds its limits",
            ));
        }
        let mut builder = Client::builder()
            .connect_timeout(config.connect_timeout)
            .redirect(reqwest::redirect::Policy::none());
        builder = match &config.proxy {
            ProxyPolicy::Disabled => builder.no_proxy(),
            ProxyPolicy::Environment => builder,
            ProxyPolicy::Explicit(url) => {
                builder
                    .no_proxy()
                    .proxy(reqwest::Proxy::all(url).map_err(|_| {
                        ModelError::new(
                            ErrorKind::InvalidRequest,
                            "invalid explicit proxy configuration",
                        )
                    })?)
            }
        };
        let client = builder.build().map_err(|_| {
            ModelError::new(
                ErrorKind::InvalidRequest,
                "could not initialize model transport",
            )
        })?;
        Ok(Self {
            client,
            skip_cache_store: false,
            row_stores: None,
            row_dispatch: None,
            slot: None,
            dispatch_guard: None,
            prompt_progress: false,
            managed_reasoning: false,
            config,
            profile,
            limits,
        })
    }

    /// Enable input counters on a route to a managed server. An external
    /// endpoint can share the same model and protocol without this option.
    pub fn with_prompt_progress(mut self) -> Self {
        self.prompt_progress = true;
        self
    }

    pub fn supports_prompt_progress(&self) -> bool {
        self.prompt_progress
    }

    /// Enable generation controls on Quip's own Qwen workers. An endpoint
    /// that supports progress alone need not implement these extensions.
    pub fn with_managed_reasoning(mut self) -> Self {
        self.managed_reasoning = true;
        self
    }

    pub fn manages_qwen_reasoning(&self) -> bool {
        self.managed_reasoning && self.profile.qwen_reasoning
    }

    /// Enable the per-request thinking limit on a managed oMLX route.
    /// Other OpenAI-compatible Qwen servers may reject this field.
    pub fn with_omlx_thinking_budget(mut self) -> Self {
        self.profile.omlx_thinking_budget = true;
        self
    }

    /// Whether the caller has already assigned a managed slot reservation.
    pub fn has_llama_slot_dispatch(&self) -> bool {
        self.slot.is_some()
    }

    /// Use only on a route with checked llama.cpp slots. Each generation
    /// and summary consumes its own prepared slot from the route's gate.
    /// Token counts never bind a slot. Keep single-sequence routes unbound.
    pub fn with_llama_slot_dispatch(
        self,
        take: impl Fn() -> Result<LlamaSlot> + Send + Sync + 'static,
    ) -> Self {
        self.with_checked_llama_slot_dispatch(take, || Ok(()))
    }

    /// Bind a slot and its tokenizer to the same managed route. A count
    /// checks the live grant after encoding, without consuming the next
    /// completion's slot or changing its proof of dispatch.
    pub fn with_checked_llama_slot_dispatch(
        mut self,
        take: impl Fn() -> Result<LlamaSlot> + Send + Sync + 'static,
        check_count: impl Fn() -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.slot = Some(Arc::new(SlotBinding {
            model: self.profile.model.clone(),
            check_count: Box::new(check_count),
            take: Box::new(take),
        }));
        self
    }

    /// Bind a managed route's current GPU assignment to each send, including
    /// counts and summary chunks. Only the unsent worker check is interruptible.
    /// Each additional guard must approve the request. A refusal here
    /// always precedes the slot marker and the HTTP request.
    pub fn with_llama_dispatch_guard<F>(
        mut self,
        check: impl Fn() -> Result<()> + Send + Sync + 'static,
        interrupted: impl Fn() -> F + Send + Sync + 'static,
    ) -> Self
    where
        F: Future<Output = ModelError> + Send + 'static,
    {
        let guard = DispatchGuard {
            check: Box::new(check),
            interrupted: Box::new(move || Box::pin(interrupted())),
        };
        self.dispatch_guard = Some(Arc::new(match self.dispatch_guard.take() {
            Some(inner) => guard.wrap(inner),
            None => guard,
        }));
        self
    }

    fn check_dispatch(&self) -> Result<()> {
        if let Some(guard) = &self.dispatch_guard {
            (guard.check)()?;
        }
        Ok(())
    }

    fn check_slot_route(&self, request: &CompletionRequest) -> Result<()> {
        if let Some(binding) = &self.slot
            && (self.profile.protocol != ProviderProtocol::LlamaCpp
                || self.profile.model != binding.model
                || self.row_dispatch.is_some()
                || request.id_slot.is_some())
        {
            return Err(ModelError::new(
                ErrorKind::InvalidRequest,
                "conflicting llama.cpp slot assignment",
            ));
        }
        Ok(())
    }

    /// Share a single row's store accounting across every clone of this
    /// route. The caller holds the row until its final store has drained.
    pub fn with_omlx_row_stores(self, writer: Arc<Semaphore>, hold: Duration) -> Self {
        self.with_omlx_row_dispatch(writer, hold, || Ok(()))
    }

    /// Like [`Self::with_omlx_row_stores`], also checking dispatch after
    /// store admission, including for a request that opts out of writes.
    pub fn with_omlx_row_dispatch(
        mut self,
        writer: Arc<Semaphore>,
        hold: Duration,
        dispatch: impl Fn() -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.row_stores = Some(Arc::new(RowStores {
            writer,
            hold,
            pending: Arc::default(),
        }));
        self.row_dispatch = Some(Arc::new(move |_| dispatch()));
        self
    }

    /// The managed pool already holds each row through its cache write.
    /// Mark the stream sent only after encoding, even if writes are disabled.
    pub fn with_omlx_pool_dispatch(
        self,
        dispatch: impl Fn() -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.with_omlx_store_dispatch(move |_| dispatch())
    }

    /// The managed pool owns the writer. Report whether this request
    /// enables cache storage, including for a private clone of the route.
    pub fn with_omlx_store_dispatch(
        mut self,
        dispatch: impl Fn(bool) -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.row_stores = None;
        self.row_dispatch = Some(Arc::new(dispatch));
        self
    }

    /// oMLX honors this header on every completion, including compaction.
    pub fn without_cache_store(mut self) -> Self {
        self.skip_cache_store = true;
        self
    }

    /// Use another model advertised by the same endpoint and provider profile.
    pub fn for_model(mut self, model: &str) -> Self {
        self.profile.model = model.to_owned();
        self
    }

    pub fn profile(&self) -> &ProviderProfile {
        &self.profile
    }

    fn http_error(
        &self,
        status: u16,
        bytes: &[u8],
        redactor: &Redactor,
        retry_after_ms: Option<u64>,
    ) -> ModelError {
        let protocol = self.profile.protocol;
        let error = backend_error(Some(status), bytes, redactor, protocol, retry_after_ms);
        if protocol == ProviderProtocol::LlamaCpp
            && status == 400
            && error.message == LLAMA_MODEL_NOT_LOADED
        {
            return ModelError {
                status: Some(status),
                ..ModelError::new(
                    ErrorKind::Backend,
                    "llama.cpp no longer has the model loaded; resume the run so Quip loads and \
                     checks it again",
                )
            };
        }
        error
    }

    pub fn supports_token_counting(&self) -> bool {
        self.config.tokenizer_endpoint.is_some()
    }

    /// Count the same prepared text/tool prompt with the configured backend
    /// tokenizer. The tokenizer never receives image bytes: each image is left
    /// out of the counted body and adds the profile's vision-token estimate,
    /// and the result is labeled with that exactness. The returned backend
    /// limit still needs hardware admission checks.
    pub async fn count_tokens(&self, request: &CompletionRequest) -> Result<TokenCount> {
        self.check_slot_route(request)?;
        let endpoint = self.config.tokenizer_endpoint.clone().ok_or_else(|| {
            ModelError::new(
                ErrorKind::Unsupported,
                "no matching tokenizer endpoint is configured",
            )
        })?;
        let response_limit = match self.profile.protocol {
            ProviderProtocol::OpenAi => self.limits.token_count_response_bytes,
            // llama.cpp returns a scalar count rather than a token-ID array.
            ProviderProtocol::LlamaCpp => self.limits.token_count_response_bytes.min(16 * 1024),
        };
        if response_limit == 0 {
            return Err(ModelError::new(
                ErrorKind::InvalidRequest,
                "tokenizer response limit must be nonzero",
            ));
        }
        let (body, images) = encode_tokenize_request(request, &self.profile, &self.limits)?;
        let mut request = self
            .client
            .post(endpoint)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "application/json")
            .body(body);
        if self.skip_cache_store {
            request = request
                .header("X-oMLX-Cache-Store", "off")
                .header(reqwest::header::CACHE_CONTROL, "no-store");
        }
        if let Some(key) = &self.config.api_key {
            request = request.bearer_auth(key);
        }
        self.check_dispatch()?;
        if let Some(slot) = &self.slot {
            (slot.check_count)()?;
        }
        let mut response = tokio::time::timeout(self.config.read_timeout, request.send())
            .await
            .map_err(|_| {
                ModelError::transient(
                    ErrorKind::Transport,
                    "tokenizer response headers timed out",
                    TransientCause::Timeout,
                )
            })?
            .map_err(|_| {
                ModelError::transient(
                    ErrorKind::Transport,
                    "tokenizer endpoint transport failed",
                    TransientCause::Connect,
                )
            })?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let retry_after = retry_after(&response);
            let bytes = read_diagnostic(&mut response, self.config.read_timeout).await;
            return Err(self.http_error(status, &bytes, &Redactor::new(&self.config), retry_after));
        }
        let mut bytes = Vec::new();
        if response
            .content_length()
            .is_some_and(|length| length > response_limit as u64)
        {
            return Err(ModelError::new(
                ErrorKind::LimitExceeded,
                "tokenizer response exceeds its byte limit",
            ));
        }
        loop {
            let chunk = tokio::time::timeout(self.config.read_timeout, response.chunk())
                .await
                .map_err(|_| {
                    ModelError::transient(
                        ErrorKind::Transport,
                        "tokenizer response timed out",
                        TransientCause::Timeout,
                    )
                })?
                .map_err(|_| {
                    ModelError::transient(
                        ErrorKind::Transport,
                        "tokenizer response transport failed",
                        if bytes.is_empty() {
                            TransientCause::Connect
                        } else {
                            TransientCause::StreamReset
                        },
                    )
                })?;
            let Some(chunk) = chunk else {
                break;
            };
            if chunk.len() > response_limit.saturating_sub(bytes.len()) {
                return Err(ModelError::new(
                    ErrorKind::LimitExceeded,
                    "tokenizer response exceeds its byte limit",
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        let mut count = match self.profile.protocol {
            ProviderProtocol::OpenAi => decode_count(&bytes),
            ProviderProtocol::LlamaCpp => decode_llama_count(&bytes),
        }?;
        if images.count > 0 {
            count.input_tokens = count.input_tokens.saturating_add(images.tokens);
            count.exactness = TokenCountExactness::BackendTextAndToolsWithEstimatedImages;
        }
        Ok(count)
    }

    /// Dropping this future or the returned stream cancels its network work.
    pub async fn stream(&self, request: CompletionRequest) -> Result<CompletionStream> {
        self.stream_with_slot_check(request, None, || true).await
    }

    /// Ask a managed oMLX or llama.cpp engine for prompt progress.
    /// The callback runs inline as [`CompletionStream::next_event`]
    /// reads the stream, so it should return promptly. A backend may omit
    /// progress. Only generated output and usage produce model events.
    pub async fn stream_with_progress(
        &self,
        request: CompletionRequest,
        progress: impl Fn(PromptProgress) + Send + Sync + 'static,
    ) -> Result<CompletionStream> {
        self.stream_with_slot_check(request, Some(Box::new(progress)), || true)
            .await
    }

    /// Stream with an optional progress observer and a final policy check
    /// for a bound llama.cpp slot. After successful worker validation,
    /// `current` must still approve the prepared input before the slot is
    /// marked sent. Returning false cancels locally without notifying the
    /// worker's refusal hook. Unbound routes never call `current`.
    pub async fn stream_with_slot_check(
        &self,
        request: CompletionRequest,
        progress: Option<Box<dyn Fn(PromptProgress) + Send + Sync>>,
        current: impl FnOnce() -> bool + Send,
    ) -> Result<CompletionStream> {
        self.stream_with_reasoning(request, progress, current, Default::default())
            .await
    }

    /// As in `stream_with_slot_check`, with the current managed engine's
    /// reasoning limits. External routes do not opt in to managed controls.
    pub async fn stream_with_reasoning(
        &self,
        request: CompletionRequest,
        progress: Option<Box<dyn Fn(PromptProgress) + Send + Sync>>,
        current: impl FnOnce() -> bool + Send,
        settings: quip_types::ReasoningSettings,
    ) -> Result<CompletionStream> {
        let observer = progress.map(|report| ProgressObserver { report, last: None });
        self.chat_stream(request, observer, current, settings)
            .await
            .map(CompletionStream::from)
    }

    async fn chat_stream(
        &self,
        mut request: CompletionRequest,
        progress: Option<ProgressObserver>,
        current: impl FnOnce() -> bool + Send,
        settings: quip_types::ReasoningSettings,
    ) -> Result<ChatStream> {
        self.check_slot_route(&request)?;
        let slot = if let Some(binding) = &self.slot {
            let slot = (binding.take)()?;
            if request.max_output_tokens != Some(slot.output) {
                return Err(ModelError::new(
                    ErrorKind::InvalidRequest,
                    "the reserved output limit changed",
                ));
            }
            request.id_slot = Some(slot.id);
            Some(slot)
        } else {
            None
        };
        // Only agent generations request progress on a managed worker.
        // Summaries and probes keep their original request shapes.
        let policy = (self.manages_qwen_reasoning() && progress.is_some()).then_some(settings);
        let reasoning = policy.and_then(|limits| reasoning::Control::new(self, &request, limits));
        let body = if progress.is_some() {
            encode_progress_request(
                &request,
                &self.profile,
                &self.limits,
                policy.map(|mut limits| {
                    limits.loop_guard = reasoning.is_some();
                    limits
                }),
            )?
        } else {
            encode_request(&request, &self.profile, &self.limits)?
        };
        let mut request = self
            .client
            .post(self.config.endpoint.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .body(body);
        if self.skip_cache_store {
            request = request
                .header("X-oMLX-Cache-Store", "off")
                .header(reqwest::header::CACHE_CONTROL, "no-store");
        }
        if let Some(key) = &self.config.api_key {
            request = request.bearer_auth(key);
        }
        let row = match &self.row_stores {
            Some(stores) if !self.skip_cache_store => Some(stores.begin().await?),
            _ => None,
        };
        if let Some(dispatch) = &self.row_dispatch {
            dispatch(!self.skip_cache_store)?;
        }
        if let Some(slot) = slot {
            let checked = match (slot.check, &self.dispatch_guard) {
                (Some(check), Some(guard)) => {
                    self.check_dispatch()?;
                    tokio::select! {
                        biased;
                        error = (guard.interrupted)() => return Err(error),
                        result = check => result,
                    }
                }
                (Some(check), None) => check.await,
                (None, _) => Ok(()),
            };
            if checked.is_ok() && !current() {
                return Err(ModelError::new(
                    ErrorKind::Cancelled,
                    "request settings changed while waiting for the worker",
                ));
            }
            // GPU assignment can change during the worker check or the
            // policy read. Check it last, before marking the stream sent.
            self.check_dispatch()?;
            if let Err(error) = checked.and_then(|()| (slot.dispatch)()) {
                if let Some(refused) = slot.refused {
                    refused();
                }
                return Err(error);
            }
        } else {
            self.check_dispatch()?;
        }
        let dispatched = std::time::Instant::now();
        let mut response = tokio::time::timeout(self.config.read_timeout, request.send())
            .await
            .map_err(|_| {
                ModelError::transient(
                    ErrorKind::Transport,
                    "model response headers timed out",
                    TransientCause::Timeout,
                )
            })?
            .map_err(|_| {
                ModelError::transient(
                    ErrorKind::Transport,
                    "model endpoint transport failed",
                    TransientCause::Connect,
                )
            })?;
        let redactor = Redactor::new(&self.config);
        let protocol = self.profile.protocol;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let retry_after = retry_after(&response);
            let bytes = read_diagnostic(&mut response, self.config.read_timeout).await;
            return Err(self.http_error(status, &bytes, &redactor, retry_after));
        }
        let sse = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| {
                value
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case("text/event-stream")
            });
        if !sse {
            let retry_after = retry_after(&response);
            let bytes = read_diagnostic(&mut response, self.config.read_timeout).await;
            if serde_json::from_slice::<serde_json::Value>(&bytes)
                .ok()
                .is_some_and(|value| value.get("error").is_some_and(|error| !error.is_null()))
            {
                return Err(backend_error(
                    None,
                    &bytes,
                    &redactor,
                    protocol,
                    retry_after,
                ));
            }
            return Err(ModelError::new(
                ErrorKind::Protocol,
                "model endpoint did not return an SSE response",
            ));
        }
        Ok(ChatStream {
            timing: timing::StreamTiming::new(dispatched),
            row,
            progress,
            reasoning,
            response: Some(response),
            decoder: SseDecoder::new(self.limits.sse_line_bytes, self.limits.sse_event_bytes),
            assembler: Assembler::new(self.limits.clone()),
            limits: self.limits.clone(),
            pending: VecDeque::new(),
            events: VecDeque::new(),
            chunk: Bytes::new(),
            offset: 0,
            wire_bytes: 0,
            event_count: 0,
            read_timeout: self.config.read_timeout,
            require_done: self.profile.require_done,
            result: None,
            failure: None,
            deferred_failure: None,
            error_reported: false,
            redactor,
            protocol,
        })
    }

    pub async fn complete(&self, request: CompletionRequest) -> Result<AssistantResponse> {
        let mut stream = self.stream(request).await?;
        while stream.next_event().await?.is_some() {}
        stream.into_result()
    }
}

/// Partial output remains inspectable after errors. Only `result` is
/// executable. Each provider streams its own wire format behind it.
pub struct CompletionStream {
    inner: StreamInner,
    /// Runs once when the stream ends with a response; the notices it
    /// returns follow as the stream's last events ([`Self::on_answer`]).
    answered: Option<Answered>,
    trailing: VecDeque<ModelEvent>,
    ended: bool,
    /// The error a fallback stream fails with when it fails before any
    /// event ([`Self::instead_of`]).
    original: Option<ModelError>,
    /// Whether an event other than a notice came through.
    started: bool,
    /// A permit the stream holds until it is dropped.
    _held: Option<tokio::sync::OwnedSemaphorePermit>,
}

/// What [`CompletionStream::on_answer`] runs.
pub type Answered = Box<dyn FnOnce() -> Vec<String> + Send + Sync>;

enum StreamInner {
    Chat(Box<ChatStream>),
    Anthropic(Box<AnthropicStream>),
    Responses(Box<ResponsesStream>),
    CodexPipe(Box<CodexPipeStream>),
    ClaudeSession(Box<ClaudeSessionStream>),
}

impl From<ChatStream> for CompletionStream {
    fn from(stream: ChatStream) -> Self {
        Self::new(StreamInner::Chat(Box::new(stream)))
    }
}

impl From<AnthropicStream> for CompletionStream {
    fn from(stream: AnthropicStream) -> Self {
        Self::new(StreamInner::Anthropic(Box::new(stream)))
    }
}

impl From<ResponsesStream> for CompletionStream {
    fn from(stream: ResponsesStream) -> Self {
        Self::new(StreamInner::Responses(Box::new(stream)))
    }
}

impl From<CodexPipeStream> for CompletionStream {
    fn from(stream: CodexPipeStream) -> Self {
        Self::new(StreamInner::CodexPipe(Box::new(stream)))
    }
}

impl From<ClaudeSessionStream> for CompletionStream {
    fn from(stream: ClaudeSessionStream) -> Self {
        Self::new(StreamInner::ClaudeSession(Box::new(stream)))
    }
}

impl fmt::Debug for CompletionStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.inner {
            StreamInner::Chat(stream) => stream.fmt(f),
            StreamInner::Anthropic(stream) => stream.fmt(f),
            StreamInner::Responses(stream) => stream.fmt(f),
            StreamInner::CodexPipe(stream) => stream.fmt(f),
            StreamInner::ClaudeSession(stream) => stream.fmt(f),
        }
    }
}

impl CompletionStream {
    fn new(inner: StreamInner) -> Self {
        Self {
            inner,
            answered: None,
            trailing: VecDeque::new(),
            ended: false,
            original: None,
            started: false,
            _held: None,
        }
    }

    /// The stream of a request another route refused with `original`: it
    /// fails with `original` instead of its own error when it fails before
    /// any event but a notice, so a failed fallback reads as the refusal did, and it
    /// holds `held` until it is dropped.
    pub(crate) fn instead_of(
        mut self,
        original: ModelError,
        held: Option<tokio::sync::OwnedSemaphorePermit>,
    ) -> Self {
        self.original = Some(original);
        self._held = held;
        self
    }

    /// Runs `answered` once the stream ends with a response, and shows the
    /// notices it returns as the stream's last events. A failed or
    /// cancelled stream never runs it.
    pub fn on_answer(mut self, answered: Answered) -> Self {
        self.answered = Some(answered);
        self
    }

    pub fn partial(&self) -> &PartialResponse {
        match &self.inner {
            StreamInner::Chat(stream) => stream.partial(),
            StreamInner::Anthropic(stream) => stream.partial(),
            StreamInner::Responses(stream) => stream.partial(),
            StreamInner::CodexPipe(stream) => stream.partial(),
            StreamInner::ClaudeSession(stream) => stream.partial(),
        }
    }

    /// Dispatch to first output in ms, and first output to finish in µs.
    /// A completed HTTP stream must provide usage and distinct bursts for
    /// the second measurement. CLI frames may batch whole messages or
    /// combine multiple requests, so neither measurement is reliable there.
    pub fn generation_times(&self) -> (Option<u64>, Option<u64>) {
        let (Some(response), Some(timing)) = (self.result(), self.timing()) else {
            return (None, None);
        };
        timing.times(response.usage.output)
    }

    /// The monotonic arrival time of the finish event. Trailing usage
    /// reports can arrive later and must not shift the decode interval.
    pub fn generation_finished_at(&self) -> Option<std::time::Instant> {
        self.result()?;
        self.timing()?.finish
    }

    fn timing(&self) -> Option<&timing::StreamTiming> {
        Some(match &self.inner {
            StreamInner::Chat(stream) => &stream.timing,
            StreamInner::Anthropic(stream) => &stream.timing,
            StreamInner::Responses(stream) => &stream.timing,
            StreamInner::CodexPipe(_) | StreamInner::ClaudeSession(_) => return None,
        })
    }

    /// Highest explicit cache-read count seen on a chat-completions stream.
    /// A cold probe needs `Some(0)`. Unknown counts and other protocols
    /// return `None` even when ordinary usage accounting defaults to zero.
    pub fn reported_chat_cache_read_peak(&self) -> Option<u64> {
        match &self.inner {
            StreamInner::Chat(stream) => stream.assembler.peak_cache_read,
            _ => None,
        }
    }

    pub fn result(&self) -> Option<&AssistantResponse> {
        match &self.inner {
            StreamInner::Chat(stream) => stream.result(),
            StreamInner::Anthropic(stream) => stream.result(),
            StreamInner::Responses(stream) => stream.result(),
            StreamInner::CodexPipe(stream) => stream.result(),
            StreamInner::ClaudeSession(stream) => stream.result(),
        }
    }

    pub fn failure(&self) -> Option<&ModelError> {
        match &self.inner {
            StreamInner::Chat(stream) => stream.failure(),
            StreamInner::Anthropic(stream) => stream.failure(),
            StreamInner::Responses(stream) => stream.failure(),
            StreamInner::CodexPipe(stream) => stream.failure(),
            StreamInner::ClaudeSession(stream) => stream.failure(),
        }
    }

    pub fn into_result(self) -> Result<AssistantResponse> {
        match self.inner {
            StreamInner::Chat(stream) => stream.into_result(),
            StreamInner::Anthropic(stream) => stream.into_result(),
            StreamInner::Responses(stream) => stream.into_result(),
            StreamInner::CodexPipe(stream) => stream.into_result(),
            StreamInner::ClaudeSession(stream) => stream.into_result(),
        }
    }

    pub fn cancel(&mut self) {
        match &mut self.inner {
            StreamInner::Chat(stream) => stream.cancel(),
            StreamInner::Anthropic(stream) => stream.cancel(),
            StreamInner::Responses(stream) => stream.cancel(),
            StreamInner::CodexPipe(stream) => stream.cancel(),
            StreamInner::ClaudeSession(stream) => stream.cancel(),
        }
    }

    /// Whether the response came from a request sent again without seals
    /// after the sealed one failed (EP §5.4.3). Chat Completions never
    /// strips.
    pub fn seals_stripped(&self) -> bool {
        match &self.inner {
            StreamInner::Chat(_) => false,
            StreamInner::Anthropic(stream) => stream.seals_stripped(),
            StreamInner::Responses(stream) => stream.seals_stripped(),
            StreamInner::CodexPipe(stream) => stream.seals_stripped(),
            StreamInner::ClaudeSession(stream) => stream.seals_stripped(),
        }
    }

    pub async fn next_event(&mut self) -> Result<Option<ModelEvent>> {
        if let Some(event) = self.trailing.pop_front() {
            return Ok(Some(event));
        }
        if self.ended {
            return Ok(None);
        }
        let event = match &mut self.inner {
            StreamInner::Chat(stream) => stream.next_event().await,
            StreamInner::Anthropic(stream) => stream.next_event().await,
            StreamInner::Responses(stream) => stream.next_event().await,
            StreamInner::CodexPipe(stream) => stream.next_event().await,
            StreamInner::ClaudeSession(stream) => stream.next_event().await,
        };
        let event = match event {
            Err(error) if !self.started => return Err(self.original.take().unwrap_or(error)),
            event => event?,
        };
        if !matches!(event, None | Some(ModelEvent::Notice(_))) {
            self.started = true;
        }
        if event.is_some() || self.answered.is_none() {
            return Ok(event);
        }
        self.ended = true;
        if self.result().is_some()
            && let Some(answered) = self.answered.take()
        {
            self.trailing
                .extend(answered().into_iter().map(ModelEvent::Notice));
        }
        Ok(self.trailing.pop_front())
    }
}

/// Input tokens processed by the engine before generating a reply.
/// Both `processed` and `total` include the cached prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PromptProgress {
    pub total: u64,
    pub cache: u64,
    pub processed: u64,
    /// Backend time spent on the prompt, rounded down to whole milliseconds.
    pub time_ms: u64,
}

impl PromptProgress {
    /// Estimated seconds to finish reading the prompt, based on the
    /// backend's measured rate. A cache hit took no prefill work.
    pub fn remaining_seconds(self) -> Option<u64> {
        let read = self.processed.checked_sub(self.cache)?;
        let left = self.total.checked_sub(self.processed)?;
        if read == 0 || left == 0 || self.time_ms == 0 {
            return None;
        }
        let estimate =
            (u128::from(left) * u128::from(self.time_ms)).div_ceil(u128::from(read) * 1_000);
        u64::try_from(estimate).ok()
    }

    fn parse(value: &serde_json::Value) -> Option<Self> {
        let total = value.get("total")?.as_u64()?;
        let cache = value.get("cache")?.as_u64()?;
        let processed = value.get("processed")?.as_u64()?;
        if total == 0 || cache > processed || processed > total {
            return None;
        }
        let time = value.get("time_ms")?;
        let time_ms = time.as_u64().or_else(|| {
            let ms = time.as_f64()?;
            (0.0..u64::MAX as f64).contains(&ms).then_some(ms as u64)
        })?;
        Some(Self {
            total,
            cache,
            processed,
            time_ms,
        })
    }
}

struct ProgressObserver {
    report: Box<dyn Fn(PromptProgress) + Send + Sync>,
    last: Option<PromptProgress>,
}

impl ProgressObserver {
    fn observe(&mut self, progress: PromptProgress) {
        if self.last.is_some_and(|last| {
            progress.total != last.total
                || progress.cache != last.cache
                || progress.processed <= last.processed
                || progress.time_ms < last.time_ms
        }) {
            return;
        }
        self.last = Some(progress);
        (self.report)(progress);
    }
}

/// A Chat Completions stream.
pub(crate) struct ChatStream {
    timing: timing::StreamTiming,
    row: Option<OwnedMutexGuard<bool>>,
    progress: Option<ProgressObserver>,
    reasoning: Option<reasoning::Control>,
    response: Option<Response>,
    decoder: SseDecoder,
    assembler: Assembler,
    limits: StreamLimits,
    pending: VecDeque<SseEvent>,
    events: VecDeque<ModelEvent>,
    chunk: Bytes,
    offset: usize,
    wire_bytes: usize,
    event_count: usize,
    read_timeout: Duration,
    require_done: bool,
    result: Option<AssistantResponse>,
    failure: Option<ModelError>,
    deferred_failure: Option<ModelError>,
    error_reported: bool,
    redactor: Redactor,
    protocol: ProviderProtocol,
}

impl fmt::Debug for ChatStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompletionStream")
            .field("wire_bytes", &self.wire_bytes)
            .field("complete", &self.result.is_some())
            .field("failed", &self.failure.is_some())
            .finish()
    }
}

impl ChatStream {
    pub fn partial(&self) -> &PartialResponse {
        self.assembler.partial()
    }
    pub fn result(&self) -> Option<&AssistantResponse> {
        self.result.as_ref()
    }
    pub fn failure(&self) -> Option<&ModelError> {
        self.failure.as_ref()
    }

    pub fn into_result(self) -> Result<AssistantResponse> {
        self.result.ok_or_else(|| {
            self.failure.unwrap_or_else(|| {
                ModelError::new(
                    ErrorKind::UncertainResponse,
                    "model stream has not completed",
                )
            })
        })
    }

    pub fn cancel(&mut self) {
        if self.result.is_none() && self.failure.is_none() {
            self.fail(ModelError::new(
                ErrorKind::Cancelled,
                "model request cancelled",
            ));
        }
    }

    fn fail(&mut self, error: ModelError) {
        self.reasoning = None;
        self.response = None;
        self.row = None;
        self.chunk = Bytes::new();
        self.pending.clear();
        self.events.clear();
        self.deferred_failure = None;
        self.failure = Some(error);
    }

    fn finish(&mut self) {
        self.reasoning = None;
        match self.assembler.finish() {
            Ok(response) => {
                self.result = Some(response);
                self.response = None;
                self.row = None;
                self.chunk = Bytes::new();
                self.pending.clear();
                self.deferred_failure = None;
            }
            Err(error) => self.fail(error),
        }
    }

    fn accept_chunk(&mut self, value: serde_json::Value) -> Result<()> {
        // Validate the ordinary chat envelope even on progress chunks. A
        // backend may include usage or output alongside its counters.
        let progress = self
            .progress
            .as_ref()
            .and_then(|_| PromptProgress::parse(value.get("prompt_progress")?));
        if let Some(control) = &mut self.reasoning
            && !control.observe_id(&value)
        {
            self.reasoning = None;
        }
        let events = self.assembler.push(value)?;
        if let Some(control) = &mut self.reasoning
            && !control.observe(self.assembler.partial())
        {
            self.reasoning = None;
        }
        if let (Some(observer), Some(progress)) = (&mut self.progress, progress) {
            observer.observe(progress);
        }
        if self.progress.is_some()
            && events
                .iter()
                .any(|event| !matches!(event, ModelEvent::Usage(_)))
        {
            self.progress = None;
        }
        self.events.extend(events);
        Ok(())
    }

    pub async fn next_event(&mut self) -> Result<Option<ModelEvent>> {
        loop {
            if let Some(error) = &self.failure {
                if !self.error_reported {
                    self.error_reported = true;
                    return Err(error.clone());
                }
                return Ok(None);
            }
            if let Some(event) = self.events.pop_front() {
                self.timing.observe(&event);
                return Ok(Some(event));
            }
            if self.result.is_some() {
                return Ok(None);
            }
            if let Some(event) = self.pending.pop_front() {
                self.event_count = self.event_count.saturating_add(1);
                if self.event_count > self.limits.max_events {
                    self.fail(ModelError::new(
                        ErrorKind::LimitExceeded,
                        "model stream exceeded its event limit",
                    ));
                    continue;
                }
                if event.data.trim() == "[DONE]" {
                    self.finish();
                    continue;
                }
                let value = serde_json::from_str::<serde_json::Value>(&event.data);
                if event.event.as_deref() == Some("error")
                    || value.as_ref().ok().is_some_and(|value| {
                        value.get("error").is_some_and(|error| !error.is_null())
                    })
                {
                    self.fail(backend_error(
                        None,
                        event.data.as_bytes(),
                        &self.redactor,
                        self.protocol,
                        None,
                    ));
                    continue;
                }
                let result = value
                    .map_err(|_| {
                        ModelError::new(ErrorKind::Protocol, "model stream contained invalid JSON")
                    })
                    .and_then(|value| self.accept_chunk(value));
                if let Err(error) = result {
                    self.fail(error);
                }
                continue;
            }
            if self.offset < self.chunk.len() {
                // Bound decoder output allocation even for a large HTTP frame.
                let end = (self.offset + 16 * 1024).min(self.chunk.len());
                let mut events = Vec::new();
                let decoded = self
                    .decoder
                    .push_into(&self.chunk[self.offset..end], &mut events);
                self.pending.extend(events);
                self.offset = end;
                if let Err(error) = decoded {
                    // Deliver preceding complete events before reporting the bad
                    // tail, independent of how the transport grouped bytes.
                    self.deferred_failure = Some(sse_error(error));
                    self.response = None;
                    self.chunk = Bytes::new();
                }
                continue;
            }
            if let Some(error) = self.deferred_failure.take() {
                self.fail(error);
                continue;
            }
            self.chunk = Bytes::new();
            self.offset = 0;
            let Some(response) = self.response.as_mut() else {
                self.fail(ModelError::transient(
                    ErrorKind::UncertainResponse,
                    "model response ended without completion",
                    TransientCause::StreamTruncated,
                ));
                continue;
            };
            let next = {
                let mut read = std::pin::pin!(
                    self.timing
                        .read(tokio::time::timeout(self.read_timeout, response.chunk()))
                );
                if let Some(send) = self.reasoning.as_mut().and_then(|c| c.pending()) {
                    // The control belongs to this live stream. Never detach it,
                    // delay cancellation or extend the generation's read timeout.
                    tokio::select! {
                        biased;
                        () = send => {
                            self.reasoning = None;
                            read.await
                        }
                        result = &mut read => result,
                    }
                } else {
                    read.await
                }
            };
            match next {
                Ok(Ok(Some(chunk))) => {
                    let remaining = self.limits.aggregate_bytes.saturating_sub(self.wire_bytes);
                    self.wire_bytes = self.wire_bytes.saturating_add(chunk.len());
                    if chunk.len() > remaining {
                        self.chunk = chunk.slice(..remaining);
                        self.response = None;
                        self.deferred_failure = Some(ModelError::new(
                            ErrorKind::LimitExceeded,
                            "model stream exceeded its byte limit",
                        ));
                    } else {
                        self.chunk = chunk;
                    }
                }
                Ok(Ok(None)) => match self.decoder.finish() {
                    Err(error) => self.fail(sse_error(error)),
                    Ok(()) if self.require_done => self.fail(ModelError::transient(
                        ErrorKind::UncertainResponse,
                        "model stream ended without its completion marker",
                        TransientCause::StreamTruncated,
                    )),
                    Ok(()) => self.finish(),
                },
                failed => {
                    let started = self.wire_bytes != 0;
                    let kind = if started {
                        ErrorKind::UncertainResponse
                    } else {
                        ErrorKind::Transport
                    };
                    let cause = match failed {
                        Err(_inactive) => TransientCause::Timeout,
                        _ if started => TransientCause::StreamReset,
                        _ => TransientCause::Connect,
                    };
                    self.fail(ModelError::transient(
                        kind,
                        "model response transport failed or timed out",
                        cause,
                    ));
                }
            }
        }
    }
}

pub(crate) fn sse_error(error: SseError) -> ModelError {
    match error {
        SseError::LineTooLarge | SseError::EventTooLarge => {
            ModelError::new(ErrorKind::LimitExceeded, error.to_string())
        }
        SseError::Incomplete => ModelError::transient(
            ErrorKind::UncertainResponse,
            error.to_string(),
            TransientCause::StreamTruncated,
        ),
        SseError::InvalidUtf8 => ModelError::new(ErrorKind::Protocol, error.to_string()),
    }
}

/// Read before the body, which `read_diagnostic` consumes.
fn retry_after(response: &Response) -> Option<u64> {
    response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(classify::retry_after_ms)
}

async fn read_diagnostic(response: &mut Response, timeout: Duration) -> Vec<u8> {
    let mut bytes = Vec::new();
    // Bound total diagnostic time as well as body size; error servers may drip bytes.
    let _ = tokio::time::timeout(timeout, async {
        while let Ok(Some(chunk)) = response.chunk().await {
            let remaining = (64 * 1024_usize).saturating_sub(bytes.len());
            bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
            if chunk.len() >= remaining {
                break;
            }
        }
    })
    .await;
    bytes
}

struct Redactor {
    secrets: Vec<String>,
}

impl Redactor {
    fn new(config: &EndpointConfig) -> Self {
        let mut secrets = Vec::new();
        if let Some(key) = &config.api_key {
            secrets.push(key.clone());
        }
        secrets.extend(
            config
                .endpoint
                .query_pairs()
                .map(|(_, value)| value.into_owned()),
        );
        add_raw_query_secrets(&mut secrets, &config.endpoint);
        if let Some(tokenizer) = &config.tokenizer_endpoint {
            secrets.extend(tokenizer.query_pairs().map(|(_, value)| value.into_owned()));
            add_raw_query_secrets(&mut secrets, tokenizer);
        }
        if let ProxyPolicy::Explicit(proxy) = &config.proxy {
            secrets.push(proxy.clone());
            if let Ok(url) = Url::parse(proxy) {
                secrets.push(url.username().to_owned());
                if let Some(password) = url.password() {
                    secrets.push(password.to_owned());
                }
                secrets.extend(url.query_pairs().map(|(_, value)| value.into_owned()));
                add_raw_query_secrets(&mut secrets, &url);
            }
        }
        secrets.retain(|secret| !secret.is_empty());
        secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
        secrets.dedup();
        Self { secrets }
    }

    fn clean(&self, message: &str) -> String {
        // Scan original input once. Replacements are never scanned again, and
        // allocation stops at the diagnostic cap even for one-byte secrets.
        let mut result = String::new();
        let mut position = 0;
        while position < message.len() {
            let remaining = &message[position..];
            let url = remaining
                .get(..8)
                .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
                || remaining
                    .get(..7)
                    .is_some_and(|s| s.eq_ignore_ascii_case("http://"));
            let (consumed, replacement) = if url {
                let end = remaining
                    .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>'))
                    .unwrap_or(remaining.len());
                (end, "[URL redacted]")
            } else if let Some(secret) = self
                .secrets
                .iter()
                .find(|secret| remaining.starts_with(secret.as_str()))
            {
                (secret.len(), "[redacted]")
            } else {
                let character = remaining.chars().next().expect("nonempty remainder");
                let width = character.len_utf8();
                let text = if character.is_control() && character != '\n' && character != '\t' {
                    ""
                } else {
                    &remaining[..width]
                };
                (width, text)
            };
            if result.len() + replacement.len() > 4096 {
                break;
            }
            result.push_str(replacement);
            position += consumed;
        }
        result
    }
}

fn add_raw_query_secrets(secrets: &mut Vec<String>, url: &Url) {
    if let Some(query) = url.query() {
        secrets.extend(
            query
                .split('&')
                .filter_map(|pair| pair.split_once('=').map(|(_, value)| value.to_owned())),
        );
    }
}

/// The managed llama.cpp router runs without autoload, so it loads the model
/// only when Quip asks before dispatch and checks the load. It refuses a
/// request for a model whose worker has stopped since with this message.
const LLAMA_MODEL_NOT_LOADED: &str = "model is not loaded";

fn backend_error(
    status: Option<u16>,
    bytes: &[u8],
    redactor: &Redactor,
    protocol: ProviderProtocol,
    retry_after_ms: Option<u64>,
) -> ModelError {
    let body = ErrorBody::parse(bytes);
    let message = if body.message.trim().is_empty() {
        "model backend rejected the request".to_owned()
    } else {
        redactor.clean(&body.message)
    };
    // Classification reads the unredacted body, at most 64 KiB, which is
    // matched but never shown. The redacted message stops at 4 KiB and hides
    // URLs, which would move capacity wording late in a body to a retry.
    let (kind, transient) = classify::backend(status, &body, protocol);
    let memory = (kind == ErrorKind::MemoryAdmission)
        .then(|| memory_rejection(bytes))
        .flatten()
        .map(Box::new);
    ModelError {
        status,
        transient,
        retry_after_ms,
        memory,
        ..ModelError::new(kind, message)
    }
}

/// The byte counts oMLX's prefill memory guard sent with its refusal. Only
/// numbers are kept from the guard's structured fields.
fn memory_rejection(bytes: &[u8]) -> Option<MemoryRejection> {
    let value = serde_json::from_slice::<serde_json::Value>(bytes).ok()?;
    let error = value.get("error").unwrap_or(&value);
    let code = ["omlx_code", "code"]
        .into_iter()
        .find_map(|field| error.get(field).and_then(|value| value.as_str()))?;
    let aborted = match code {
        "prefill_memory_exceeded" => false,
        "prefill_memory_aborted" => true,
        _ => return None,
    };
    let bytes = |field: &str| error.get(field).and_then(serde_json::Value::as_u64);
    Some(MemoryRejection {
        aborted,
        estimated_bytes: bytes("estimated_bytes"),
        limit_bytes: bytes("limit_bytes"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics_redact_auth_query_values_and_other_urls() {
        let config = EndpointConfig::new("http://localhost/v1/chat/completions?token=query-secret")
            .unwrap()
            .with_api_key("api-secret")
            .with_proxy_policy(ProxyPolicy::Explicit(
                "http://user:proxy-secret@localhost:8888".into(),
            ));
        let redactor = Redactor::new(&config);
        let error = backend_error(
            Some(400),
            br#"{"error":{"code":"context_length_exceeded","message":"api-secret query-secret proxy-secret https://remote/path?signature=other-secret"}}"#,
            &redactor,
            ProviderProtocol::OpenAi,
            None,
        );
        assert_eq!(error.kind, ErrorKind::ContextOverflow);
        for secret in ["api-secret", "query-secret", "proxy-secret", "other-secret"] {
            assert!(!format!("{config:?} {error:?} {error}").contains(secret));
        }
        assert!(error.message.contains("redacted"));
    }

    /// The pinned llama.cpp server's context overflows are capacity
    /// errors, so the executor compacts and the engine's health counts
    /// them. Its `code` is the HTTP status, so the type names the error.
    #[test]
    fn llama_cpp_context_overflows_are_typed() {
        let redactor = Redactor::new(&EndpointConfig::new("http://localhost/v1").unwrap());
        for message in [
            "request (190000 tokens) exceeds the available context size (184320 tokens), try \
             increasing it",
            "input (190000 tokens) is larger than the max context size (184320 tokens). skipping",
        ] {
            let body = serde_json::json!({
                "error": {
                    "code": 400,
                    "message": message,
                    "type": "exceed_context_size_error",
                    "n_prompt_tokens": 190_000,
                    "n_ctx": 184_320,
                }
            });
            let error = backend_error(
                Some(400),
                body.to_string().as_bytes(),
                &redactor,
                ProviderProtocol::LlamaCpp,
                None,
            );
            assert_eq!(error.kind, ErrorKind::ContextOverflow, "{message}");
            assert_eq!(error.message, message);
            // The type alone is enough.
            let typed = serde_json::json!({
                "error": {"code": 400, "message": "", "type": "exceed_context_size_error"}
            });
            let error = backend_error(
                Some(400),
                typed.to_string().as_bytes(),
                &redactor,
                ProviderProtocol::LlamaCpp,
                None,
            );
            assert_eq!(error.kind, ErrorKind::ContextOverflow);
        }
    }

    #[test]
    fn classification_reads_the_whole_diagnostic_but_shows_only_the_redacted_prefix() {
        let config = EndpointConfig::new("http://localhost/v1/chat/completions")
            .unwrap()
            .with_api_key("api-secret");
        let redactor = Redactor::new(&config);
        let echoed = "echoed prompt text ".repeat(400);
        for (body, kind) in [
            (
                format!("{echoed} api-secret: CUDA out of memory"),
                ErrorKind::MemoryAdmission,
            ),
            (
                format!("{echoed} prompt too long for this model"),
                ErrorKind::ContextOverflow,
            ),
            (
                "see https://help.example/errors?code=context_length_exceeded".to_owned(),
                ErrorKind::ContextOverflow,
            ),
        ] {
            let bytes = serde_json::json!({"error": {"message": body}}).to_string();
            let error = backend_error(
                Some(500),
                bytes.as_bytes(),
                &redactor,
                ProviderProtocol::OpenAi,
                None,
            );
            assert_eq!((error.kind, error.transient), (kind, None), "{body:.40}");
            assert!(error.message.len() <= 4096);
            assert!(!error.message.contains("api-secret"));
            assert!(!error.message.contains("help.example"));
        }
    }

    #[test]
    fn userinfo_rejection_never_includes_supplied_credentials() {
        let error =
            EndpointConfig::new("https://private-user:private-password@host/v1").unwrap_err();
        assert!(!format!("{error:?}").contains("private-"));
    }

    #[test]
    fn diagnostic_redaction_handles_encoded_tokens_without_expanding_replacements() {
        let config =
            EndpointConfig::new("http://localhost/v1?token=secret%2Fvalue&a=e&b=d&c=r").unwrap();
        let redactor = Redactor::new(&config);
        let diagnostic = redactor.clean("invalid token secret%2Fvalue and secret/value");
        assert!(!diagnostic.contains("secret"));
        let diagnostic = redactor.clean(&"e".repeat(2 * 1024 * 1024));
        assert!(diagnostic.len() <= 4096);
        assert_eq!(diagnostic, "[redacted]".repeat(4096 / "[redacted]".len()));
    }
}
