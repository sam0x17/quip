use crate::{
    AssistantResponse, CompletionRequest, ErrorKind, MemoryRejection, ModelError, ModelEvent,
    PartialResponse, ProviderProfile, ProviderProtocol, Result, StreamLimits, TokenCount,
    TokenCountExactness,
    assembler::Assembler,
    request::{encode_request, encode_tokenize_request},
    sse::{SseDecoder, SseError, SseEvent},
    token_count::{decode_count, decode_llama_count},
};
use bytes::Bytes;
use reqwest::{Client, Response, Url};
use std::{collections::VecDeque, fmt, time::Duration};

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

#[derive(Clone)]
pub struct OpenAiProvider {
    client: Client,
    skip_cache_store: bool,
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
            config,
            profile,
            limits,
        })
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

    fn http_error(&self, status: u16, bytes: &[u8], redactor: &Redactor) -> ModelError {
        let error = backend_error(Some(status), bytes, redactor);
        if self.profile.protocol == ProviderProtocol::LlamaCpp
            && status == 400
            && error.message == LLAMA_MODEL_NOT_LOADED
        {
            return ModelError {
                kind: ErrorKind::Backend,
                message: "llama.cpp no longer has the model loaded; resume the run so Quip loads \
                          and checks it again"
                    .into(),
                status: Some(status),
                memory: None,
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
        let mut response = tokio::time::timeout(self.config.read_timeout, request.send())
            .await
            .map_err(|_| {
                ModelError::new(ErrorKind::Transport, "tokenizer response headers timed out")
            })?
            .map_err(|_| {
                ModelError::new(ErrorKind::Transport, "tokenizer endpoint transport failed")
            })?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let bytes = read_diagnostic(&mut response, self.config.read_timeout).await;
            return Err(self.http_error(status, &bytes, &Redactor::new(&self.config)));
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
                .map_err(|_| ModelError::new(ErrorKind::Transport, "tokenizer response timed out"))?
                .map_err(|_| {
                    ModelError::new(ErrorKind::Transport, "tokenizer response transport failed")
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
        let body = encode_request(&request, &self.profile, &self.limits)?;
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
        let mut response = tokio::time::timeout(self.config.read_timeout, request.send())
            .await
            .map_err(|_| ModelError::new(ErrorKind::Transport, "model response headers timed out"))?
            .map_err(|_| {
                ModelError::new(ErrorKind::Transport, "model endpoint transport failed")
            })?;
        let redactor = Redactor::new(&self.config);
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let bytes = read_diagnostic(&mut response, self.config.read_timeout).await;
            return Err(self.http_error(status, &bytes, &redactor));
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
            let bytes = read_diagnostic(&mut response, self.config.read_timeout).await;
            if serde_json::from_slice::<serde_json::Value>(&bytes)
                .ok()
                .is_some_and(|value| value.get("error").is_some_and(|error| !error.is_null()))
            {
                return Err(backend_error(None, &bytes, &redactor));
            }
            return Err(ModelError::new(
                ErrorKind::Protocol,
                "model endpoint did not return an SSE response",
            ));
        }
        Ok(CompletionStream {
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
        })
    }

    pub async fn complete(&self, request: CompletionRequest) -> Result<AssistantResponse> {
        let mut stream = self.stream(request).await?;
        while stream.next_event().await?.is_some() {}
        stream.into_result()
    }
}

/// Partial output remains inspectable after errors. Only `result` is executable.
pub struct CompletionStream {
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
}

impl fmt::Debug for CompletionStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompletionStream")
            .field("wire_bytes", &self.wire_bytes)
            .field("complete", &self.result.is_some())
            .field("failed", &self.failure.is_some())
            .finish()
    }
}

impl CompletionStream {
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
        self.response = None;
        self.chunk = Bytes::new();
        self.pending.clear();
        self.events.clear();
        self.deferred_failure = None;
        self.failure = Some(error);
    }

    fn finish(&mut self) {
        match self.assembler.finish() {
            Ok(response) => {
                self.result = Some(response);
                self.response = None;
                self.chunk = Bytes::new();
                self.pending.clear();
                self.deferred_failure = None;
            }
            Err(error) => self.fail(error),
        }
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
                    self.fail(backend_error(None, event.data.as_bytes(), &self.redactor));
                    continue;
                }
                match value {
                    Ok(value) => match self.assembler.push(value) {
                        Ok(events) => self.events.extend(events),
                        Err(error) => self.fail(error),
                    },
                    Err(_) => self.fail(ModelError::new(
                        ErrorKind::Protocol,
                        "model stream contained invalid JSON",
                    )),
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
                self.fail(ModelError::new(
                    ErrorKind::UncertainResponse,
                    "model response ended without completion",
                ));
                continue;
            };
            let next = tokio::time::timeout(self.read_timeout, response.chunk()).await;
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
                    Ok(()) if self.require_done => self.fail(ModelError::new(
                        ErrorKind::UncertainResponse,
                        "model stream ended without its completion marker",
                    )),
                    Ok(()) => self.finish(),
                },
                _ => {
                    let kind = if self.wire_bytes == 0 {
                        ErrorKind::Transport
                    } else {
                        ErrorKind::UncertainResponse
                    };
                    self.fail(ModelError::new(
                        kind,
                        "model response transport failed or timed out",
                    ));
                }
            }
        }
    }
}

fn sse_error(error: SseError) -> ModelError {
    let kind = match error {
        SseError::LineTooLarge | SseError::EventTooLarge => ErrorKind::LimitExceeded,
        SseError::Incomplete => ErrorKind::UncertainResponse,
        SseError::InvalidUtf8 => ErrorKind::Protocol,
    };
    ModelError::new(kind, error.to_string())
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

fn backend_error(status: Option<u16>, bytes: &[u8], redactor: &Redactor) -> ModelError {
    let value = serde_json::from_slice::<serde_json::Value>(bytes).ok();
    let object = value
        .as_ref()
        .and_then(|value| value.get("error"))
        .or(value.as_ref());
    let text = object
        .and_then(|error| {
            error
                .get("message")
                .and_then(|value| value.as_str())
                .or_else(|| error.as_str())
        })
        .map(str::to_owned)
        .unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned());
    let code = object
        .and_then(|error| {
            ["code", "type"]
                .into_iter()
                .find_map(|field| error.get(field).and_then(|value| value.as_str()))
        })
        .unwrap_or("");
    let classification = format!("{code} {text}").to_ascii_lowercase();
    let kind = if matches!(status, Some(401 | 403)) {
        ErrorKind::Authentication
    } else if [
        "prefill_memory_exceeded",
        "prefill_memory_aborted",
        "memory guard",
        "out of memory",
        "out_of_memory",
        "cuda oom",
        "insufficient memory",
        "memory pressure",
        "memory ceiling",
        "not enough memory",
    ]
    .iter()
    .any(|s| classification.contains(s))
    {
        ErrorKind::MemoryAdmission
    } else if [
        "context_length_exceeded",
        "maximum context",
        "context window",
        "context length",
        "context overflow",
        "prompt too long",
        // llama.cpp's server: `exceed_context_size_error`, "request (N
        // tokens) exceeds the available context size (M tokens)" and
        // "input (N tokens) is larger than the max context size".
        "exceed_context_size",
        "available context size",
        "max context size",
    ]
    .iter()
    .any(|s| classification.contains(s))
    {
        ErrorKind::ContextOverflow
    } else if status == Some(429) {
        ErrorKind::RateLimited
    } else if status.is_some_and(|status| (400..500).contains(&status)) {
        ErrorKind::InvalidRequest
    } else {
        ErrorKind::Backend
    };
    let text = if text.trim().is_empty() {
        "model backend rejected the request".to_owned()
    } else {
        redactor.clean(&text)
    };
    // Only numbers are kept from the guard's structured fields.
    let memory = object
        .filter(|_| kind == ErrorKind::MemoryAdmission)
        .and_then(|error| {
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
        });
    ModelError {
        kind,
        message: text,
        status,
        memory,
    }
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
        let error = backend_error(Some(400), br#"{"error":{"code":"context_length_exceeded","message":"api-secret query-secret proxy-secret https://remote/path?signature=other-secret"}}"#, &redactor);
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
            let error = backend_error(Some(400), body.to_string().as_bytes(), &redactor);
            assert_eq!(error.kind, ErrorKind::ContextOverflow, "{message}");
            assert_eq!(error.message, message);
            // The type alone is enough.
            let typed = serde_json::json!({
                "error": {"code": 400, "message": "", "type": "exceed_context_size_error"}
            });
            let error = backend_error(Some(400), typed.to_string().as_bytes(), &redactor);
            assert_eq!(error.kind, ErrorKind::ContextOverflow);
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
