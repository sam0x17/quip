//! The Anthropic Messages provider (EP §5.2, §9.1).

use super::{
    discovery::{DiscoveredModel, MAX_MODELS_BODY_BYTES, parse_models},
    error::{ApiError, ErrorContext, ProviderScrub},
    memory::{BetaQuery, CountTokensSupport, EndpointMemory, SealMemory},
    model::{ModelTraits, Thinking, ThinkingDisplay},
    request::{ANTHROPIC_VERSION, MessagesRequest, RequestPlan, build},
    sse::EventMapper,
    stream::AnthropicStream,
};
use crate::{
    CompletionRequest, ErrorKind, ModelError, ModelProvider, Result, StreamLimits, TokenCount,
    TokenCountExactness,
    external::http::{
        EndpointKey, ErrorResponse, HttpClient, HttpPlan, HttpRequest, HttpResponse,
        ResponseSignals, Sent,
    },
    provider::Answered,
    vision::ImageTokenProfile,
};
use quip_external_config::claude::{
    credentials::ClaudeEndpoint,
    knobs::{CacheTtl, EffortKnob, request_max_tokens},
};
use reqwest::header::{HeaderName, HeaderValue};
use serde_json::Value;
use std::{fmt, sync::Arc, time::Duration};

/// The input window assumed for a model whose window is unknown (EP
/// §5.6.1).
pub const UNKNOWN_API_WINDOW: u64 = 200_000;

/// The wait for a whole `count_tokens` exchange, headers and body (EP
/// §5.5). A credential command runs before it starts
/// ([`HttpClient::exchange`]).
pub const COUNT_TOKENS_TIMEOUT: Duration = Duration::from_secs(5);
/// The wait for the Models API's whole answer, an assumption: the design
/// gives none.
pub const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);
/// A `count_tokens` answer is one small object.
const MAX_COUNT_BODY_BYTES: usize = 64 * 1024;
/// The wait for the reachability check's whole answer (EP §8.1), after any
/// credential command.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// What `GET /v1/models?limit=1` says about an endpoint (EP §8.1). A
/// connection, TLS or timeout failure is an error instead: the endpoint is
/// unreachable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reachability {
    /// 2xx: the Models API answered.
    Listed(u16),
    /// 404: reachable, without a Models API, as most gateways.
    NoModelsApi,
    /// 401 or 403: the endpoint rejected the credential.
    Rejected(u16),
    /// Any other status.
    Status(u16),
}

/// The per-route choices a provider is built with.
#[derive(Clone, Debug)]
pub struct AnthropicSettings {
    /// The wire model id, without `[1m]`.
    pub model: String,
    pub traits: ModelTraits,
    /// The chat's effort, if it chose one.
    pub effort: Option<String>,
    /// `CLAUDE_CODE_EFFORT_LEVEL`, `None` when unset.
    pub effort_knob: Option<EffortKnob>,
    pub display: ThinkingDisplay,
    /// The cache TTL, or `None` with prompt caching off
    /// (`DISABLE_PROMPT_CACHING`).
    pub cache: Option<CacheTtl>,
    /// `CLAUDE_CODE_MAX_OUTPUT_TOKENS`.
    pub max_output_tokens: Option<u64>,
    /// The API window to size `max_tokens` against; the traits' window, else
    /// [`UNKNOWN_API_WINDOW`], when `None`.
    pub api_window: Option<u64>,
    pub limits: StreamLimits,
    /// The id messages from this route carry, such as
    /// `claude/claude-opus-5-5`; the wire model when `None`.
    pub id: Option<String>,
    /// The chat's rejected seals; `None` keeps none across requests.
    pub seals: Option<Arc<SealMemory>>,
}

impl AnthropicSettings {
    /// Settings with the design defaults: summarized thinking, 5-minute
    /// caching, no effort knob and no chat effort, so adaptive models get
    /// their default effort.
    pub fn new(model: impl Into<String>, traits: ModelTraits) -> Self {
        Self {
            model: model.into(),
            traits,
            effort: None,
            effort_knob: None,
            display: ThinkingDisplay::Summarized,
            cache: Some(CacheTtl::FiveMinutes),
            max_output_tokens: None,
            api_window: None,
            limits: StreamLimits::default(),
            id: None,
            seals: None,
        }
    }
}

/// What serves a request that a custom endpoint refused: the runtime's
/// claude-session route for the same Claude Code configuration (the gateway
/// fallback).
pub trait RefusalFallback: Send + Sync {
    /// Whether the endpoint has served one of Quip's direct requests
    /// before, as the runtime remembers across restarts: its 503 is then an
    /// outage, never a refusal.
    fn served_before(&self) -> bool;

    /// The endpoint served a direct request, its first since this provider
    /// started: the runtime remembers it ([`Self::served_before`]).
    fn served(&self);

    /// `host` answered a Messages request twice in a row with a 503 that
    /// reads as a refusal of Quip's direct requests, or once with a body
    /// that says so ([`AnthropicProvider::with_fallback`]). Returns where
    /// this request goes instead, or `None` to fail as before.
    fn refused(&self, host: &str) -> Option<RefusalRoute>;
}

/// Where a refused request goes, and what runs once it is answered there.
pub struct RefusalRoute {
    pub provider: ModelProvider,
    /// The other route's own concurrency permit, held while its request
    /// runs; `None` to take none.
    pub permit: Option<Arc<tokio::sync::Semaphore>>,
    /// Runs when the other provider's stream ends with a response: the
    /// fallback worked. Returns the notices the stream shows last.
    pub answered: Answered,
}

/// What the Messages request opened: the stream, or the refusal's route
/// with the error the request fails with if that route can't start.
#[expect(
    clippy::large_enum_variant,
    reason = "returned once per request and matched at once"
)]
pub(crate) enum Opened {
    Stream(AnthropicStream),
    Refused {
        error: ModelError,
        route: RefusalRoute,
    },
}

/// Whether a 503's body says the endpoint serves only Claude Code: a
/// refusal on its own, without a second 503.
fn says_claude_code_only(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    [
        "claude code only",
        "claude code clients only",
        "only claude code",
        "only accepts claude code",
        "restricted to claude code",
        "must use claude code",
        "requires claude code",
    ]
    .iter()
    .any(|phrase| text.contains(phrase))
}

/// How long a first 503 that may be a refusal waits before the direct
/// request is sent once more: a refusal answers it the same way, while a
/// brief outage, such as a cold start, often has cleared.
const REFUSAL_RECHECK: std::time::Duration = std::time::Duration::from_millis(500);

struct Shared {
    client: HttpClient,
    memory: Arc<EndpointMemory>,
    /// `ANTHROPIC_BETAS`.
    betas: Vec<String>,
}

/// Streams Claude over the Messages API. Clones share the connection pool
/// and the endpoint's memory.
#[derive(Clone)]
pub struct AnthropicProvider {
    shared: Arc<Shared>,
    settings: AnthropicSettings,
    fallback: Option<Arc<dyn RefusalFallback>>,
    /// The fallback's notices are shown; off for a summary or compaction.
    fallback_notices: bool,
}

impl fmt::Debug for AnthropicProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicProvider")
            .field("model", &self.settings.model)
            .field("client", &self.shared.client)
            .finish_non_exhaustive()
    }
}

impl AnthropicProvider {
    /// A provider for a resolved endpoint.
    pub fn new(endpoint: ClaudeEndpoint, settings: AnthropicSettings) -> Result<Self> {
        let ClaudeEndpoint {
            base_url,
            auth,
            headers,
            betas,
            transport,
            ..
        } = endpoint;
        Self::from_plan(
            HttpPlan::claude(base_url, auth, headers, transport),
            betas,
            settings,
        )
    }

    /// A provider for a plan built by the caller, such as one with more known
    /// secrets or a shorter idle timeout.
    pub fn from_plan(
        plan: HttpPlan,
        betas: Vec<String>,
        settings: AnthropicSettings,
    ) -> Result<Self> {
        Ok(Self {
            shared: Arc::new(Shared {
                client: HttpClient::new(plan)?,
                memory: Arc::new(EndpointMemory::default()),
                betas,
            }),
            settings,
            fallback: None,
            fallback_notices: true,
        })
    }

    /// Shares `memory`, the runtime's record for this endpoint key.
    pub fn with_memory(self, memory: Arc<EndpointMemory>) -> Self {
        Self {
            shared: Arc::new(Shared {
                client: self.shared.client.clone(),
                memory,
                betas: self.shared.betas.clone(),
            }),
            ..self
        }
    }

    /// The same endpoint with other per-route settings.
    pub fn with_settings(&self, settings: AnthropicSettings) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            settings,
            fallback: self.fallback.clone(),
            fallback_notices: self.fallback_notices,
        }
    }

    /// Sends a request this custom endpoint refuses to `fallback`, before
    /// anything of it was streamed. An explicit Claude Code restriction
    /// on a 503 is a refusal. For a gateway that has never served a direct
    /// request, recheck an ambiguous 503 once after 500 ms before using
    /// the fallback. Leave a reported outage to the executor's retry
    /// policy. Retry headers and the first-party API rule out fallback.
    pub fn with_fallback(self, fallback: Arc<dyn RefusalFallback>) -> Self {
        Self {
            fallback: Some(fallback),
            ..self
        }
    }

    /// Whether a refusal can send a request elsewhere.
    pub fn has_fallback(&self) -> bool {
        self.fallback.is_some()
    }

    /// The same provider whose fallback shows no notices, for a summary or
    /// compaction.
    pub fn without_fallback_notices(&self) -> Self {
        Self {
            fallback_notices: false,
            ..self.clone()
        }
    }

    /// Whether `failure` may be a refusal of Quip's direct requests:
    /// `Some(true)` when its body says so, `Some(false)` when only a second
    /// 503 in a row would make it one, `None` when it is not one.
    fn refusal_shape(&self, failure: &ErrorResponse, api: &ApiError) -> Option<bool> {
        let fallback = self.fallback.as_ref()?;
        if failure.status != 503
            || self.shared.client.plan().base().is_first_party()
            || failure.signals.retry_after_ms.is_some()
            || failure.signals.should_retry == Some(true)
        {
            return None;
        }
        if says_claude_code_only(&failure.body) {
            return Some(true);
        }
        // A gateway can report this even on its first request when the
        // upstream pool is throttled. A fast recheck would skip the
        // executor's backoff and could pin a session route for 24 hours.
        if api.error_type.as_deref() == Some("service_unavailable_error")
            || api.error_code.as_deref() == Some("service_unavailable_error")
        {
            return None;
        }
        (!self.shared.memory.has_answered() && !fallback.served_before()).then_some(false)
    }

    /// The refused request's route, when the fallback takes it.
    fn refusal(&self) -> Option<RefusalRoute> {
        let fallback = self.fallback.as_ref()?;
        let base = self.shared.client.plan().base();
        let mut route = fallback.refused(&base.host)?;
        if !self.fallback_notices {
            route.provider = route.provider.without_notices();
            let answered = route.answered;
            route.answered = Box::new(move || {
                answered();
                Vec::new()
            });
        }
        Some(route)
    }

    pub fn settings(&self) -> &AnthropicSettings {
        &self.settings
    }

    pub fn model(&self) -> &str {
        &self.settings.model
    }

    /// The endpoint's base URL.
    pub fn base_url(&self) -> &quip_external_config::claude::credentials::BaseUrl {
        self.shared.client.plan().base()
    }

    pub fn endpoint_key(&self) -> &EndpointKey {
        self.shared.client.plan().key()
    }

    /// The endpoint's credential values for the chat's redactor, in a set
    /// that gives none back ([`HttpPlan::redaction_credentials`]).
    pub fn redaction_credentials(&self) -> quip_secrets::Credentials {
        self.shared.client.plan().redaction_credentials()
    }

    pub fn memory(&self) -> &Arc<EndpointMemory> {
        &self.shared.memory
    }

    /// How the model's images are charged.
    pub fn image_tokens(&self) -> ImageTokenProfile {
        ImageTokenProfile::for_image_tier(self.settings.traits.image_tier)
            .unwrap_or(ImageTokenProfile::AnthropicHighRes)
    }

    /// The most output one request may ask for: the model's maximum capped
    /// by `CLAUDE_CODE_MAX_OUTPUT_TOKENS`.
    pub fn output_limit(&self) -> u64 {
        let maximum = self.settings.traits.max_output;
        self.settings
            .max_output_tokens
            .map_or(maximum, |cap| cap.min(maximum))
    }

    /// A request's `max_tokens` for an estimated input (EP §5.7): the output
    /// limit, capped so the input, the output and a 1,024-token margin fit
    /// the API window.
    pub fn request_max_tokens(&self, input_tokens: u64) -> u64 {
        let window = self
            .settings
            .api_window
            .or(self.settings.traits.api_window)
            .unwrap_or(UNKNOWN_API_WINDOW);
        request_max_tokens(self.output_limit(), window, input_tokens).max(1)
    }

    fn thinking(&self) -> Thinking {
        self.settings.traits.thinking(
            self.settings.effort.as_deref(),
            self.settings.effort_knob.as_ref(),
        )
    }

    pub(crate) fn build(
        &self,
        request: &CompletionRequest,
        thinking: &Thinking,
        strip_seals: bool,
    ) -> Result<MessagesRequest> {
        let max_tokens = request
            .max_output_tokens
            .map_or_else(|| self.output_limit(), u64::from)
            .clamp(1, self.output_limit().max(1));
        build(
            request,
            &RequestPlan {
                model: &self.settings.model,
                endpoint: self.endpoint_key(),
                thinking,
                display: self.settings.display,
                block_binding: self.settings.traits.preserved_thinking,
                context_management: self.settings.traits.context_management,
                cache: self.settings.cache,
                max_tokens,
                extra_betas: &self.shared.betas,
                strip_seals,
                seals: self.settings.seals.as_deref(),
                images: self.settings.traits.images,
                limits: &self.settings.limits,
            },
        )
    }

    /// The headers every Messages request carries before the credentials.
    pub(crate) fn headers(built: &MessagesRequest, stream: bool) -> Vec<(HeaderName, HeaderValue)> {
        let mut headers = vec![(
            reqwest::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )];
        if stream {
            headers.push((
                reqwest::header::ACCEPT,
                HeaderValue::from_static("text/event-stream"),
            ));
        }
        headers.push((
            HeaderName::from_static("anthropic-version"),
            HeaderValue::from_static(ANTHROPIC_VERSION),
        ));
        if let Some(betas) = built.beta_header()
            && let Ok(value) = HeaderValue::from_str(&betas)
        {
            headers.push((HeaderName::from_static("anthropic-beta"), value));
        }
        headers
    }

    /// Sends a request to a Messages path, adding `?beta=true` as the
    /// endpoint's memory says. At a custom base URL whose need is unknown, a
    /// 404 is retried once with the query, and the outcome is remembered
    /// (EP §9.1, §15 Q1).
    pub(crate) async fn send_messages(
        &self,
        make: impl Fn(Option<String>) -> HttpRequest,
    ) -> Result<Sent> {
        let client = &self.shared.client;
        let memory = &self.shared.memory;
        let state = memory.beta_query();
        let query = |beta: bool| beta.then(|| "beta=true".to_owned());
        let sent = client.send(make(query(state == BetaQuery::Needed))).await?;
        let custom = !client.plan().base().is_first_party();
        let not_found = matches!(&sent, Sent::Failure(failure) if failure.status == 404);
        if state != BetaQuery::Unknown {
            return Ok(sent);
        }
        if !(custom && not_found) {
            memory.set_beta_query(BetaQuery::NotNeeded);
            return Ok(sent);
        }
        let retried = client.send(make(query(true))).await?;
        memory.set_beta_query(match &retried {
            Sent::Failure(failure) if failure.status == 404 => BetaQuery::NotNeeded,
            _ => BetaQuery::Needed,
        });
        Ok(retried)
    }

    /// The model error for an error response.
    fn error(&self, failure: &ErrorResponse) -> ModelError {
        self.note_signals(&failure.signals);
        self.api_error(&ApiError::parse(failure.status, &failure.body), failure)
    }

    fn api_error(&self, api: &ApiError, failure: &ErrorResponse) -> ModelError {
        let client = &self.shared.client;
        let scrub = |text: &str| client.scrub(text);
        let credential = client.plan().credential_label();
        api.model_error(
            &failure.signals,
            &ErrorContext {
                model: &self.settings.model,
                host: &client.plan().base().host,
                credential: credential.as_deref(),
                scrub: &scrub,
            },
        )
    }

    pub(crate) fn note_signals(&self, signals: &ResponseSignals) {
        if signals.subscription {
            self.shared.memory.note_subscription();
        }
    }

    /// Streams a response. A 400 `invalid_request_error` about thinking or
    /// signatures ([`ApiError::rejects_seals`]) on a request that carried
    /// seals is retried once with every seal stripped; that retry is not a
    /// model-retry attempt, and the stream reports it through
    /// [`AnthropicStream::seals_stripped`].
    pub async fn stream(&self, request: CompletionRequest) -> Result<AnthropicStream> {
        match self.open_messages(&request, false).await? {
            Opened::Stream(stream) => Ok(stream),
            Opened::Refused { error, .. } => Err(error),
        }
    }

    /// [`Self::stream`], with a refusal handed to the fallback when
    /// `fallback` is set ([`Self::with_fallback`]).
    pub(crate) async fn open_messages(
        &self,
        request: &CompletionRequest,
        fallback: bool,
    ) -> Result<Opened> {
        let thinking = self.thinking();
        let mut strip = false;
        let mut rechecked = false;
        loop {
            let built = self.build(request, &thinking, strip)?;
            let body = built.encode(&self.settings.limits)?;
            let headers = Self::headers(&built, true);
            let sent = self
                .send_messages(|query| HttpRequest {
                    query,
                    headers: headers.clone(),
                    ..HttpRequest::post_json("/v1/messages", body.clone())
                })
                .await?;
            let failure = match sent {
                Sent::Success(response) => {
                    let first = !self.shared.memory.has_answered();
                    let stream = self.open(response, strip).await?;
                    if first && let Some(fallback) = &self.fallback {
                        fallback.served();
                    }
                    return Ok(Opened::Stream(stream));
                }
                Sent::Failure(failure) => failure,
            };
            self.note_signals(&failure.signals);
            let api = ApiError::parse(failure.status, &failure.body);
            if !strip && built.carries_seals && api.rejects_seals() {
                if let Some(seals) = &self.settings.seals {
                    seals.retire(&built.seals);
                }
                strip = true;
                continue;
            }
            let error = self.api_error(&api, &failure);
            match self.refusal_shape(&failure, &api).filter(|_| fallback) {
                // One 503 could be a brief outage: the same request goes
                // once more before it counts as a refusal.
                Some(false) if !rechecked => {
                    rechecked = true;
                    tokio::time::sleep(REFUSAL_RECHECK).await;
                    continue;
                }
                Some(_) => {
                    if let Some(route) = self.refusal() {
                        return Ok(Opened::Refused { error, route });
                    }
                }
                None => {}
            }
            return Err(error);
        }
    }

    /// Whether an estimator should ask this endpoint to count a request (EP
    /// §5.5 item 3): an endpoint that has answered before, or the
    /// first-party host until it refuses.
    pub fn counts_tokens(&self) -> bool {
        match self.shared.memory.count_tokens() {
            CountTokensSupport::Supported => true,
            CountTokensSupport::Unsupported => false,
            CountTokensSupport::Unknown => self.shared.client.plan().base().is_first_party(),
        }
    }

    /// Counts the request's input with `POST /v1/messages/count_tokens`:
    /// the Messages body without `max_tokens`, `stream` or the top-level
    /// cache breakpoint, within [`COUNT_TOKENS_TIMEOUT`] for the whole
    /// exchange once the credential commands have their values. A 404, 405
    /// or 501
    /// is remembered for the endpoint, and later calls answer
    /// [`ErrorKind::Unsupported`] without a request. The call never probes
    /// `?beta=true`; it sends the query when the Messages path needed it.
    pub async fn count_tokens(&self, request: &CompletionRequest) -> Result<TokenCount> {
        let memory = &self.shared.memory;
        let unsupported = || {
            ModelError::new(
                ErrorKind::Unsupported,
                format!(
                    "{} doesn't count tokens",
                    self.shared.client.plan().base().host
                ),
            )
        };
        if memory.count_tokens() == CountTokensSupport::Unsupported {
            return Err(unsupported());
        }
        let built = self.build(request, &self.thinking(), false)?;
        let body = built.count_tokens_body(&self.settings.limits)?;
        let request = HttpRequest {
            query: (memory.beta_query() == BetaQuery::Needed).then(|| "beta=true".to_owned()),
            headers: Self::headers(&built, false),
            timeout: Some(COUNT_TOKENS_TIMEOUT),
            ..HttpRequest::post_json("/v1/messages/count_tokens", body)
        };
        let body = self
            .shared
            .client
            .exchange(request, Some(COUNT_TOKENS_TIMEOUT), |sent| async move {
                let response = match sent {
                    Sent::Success(response) => response,
                    Sent::Failure(failure) if matches!(failure.status, 404 | 405 | 501) => {
                        self.note_signals(&failure.signals);
                        memory.set_count_tokens(CountTokensSupport::Unsupported);
                        return Err(unsupported());
                    }
                    Sent::Failure(failure) => return Err(self.error(&failure)),
                };
                self.note_signals(&response.signals);
                response.bytes(MAX_COUNT_BODY_BYTES).await
            })
            .await?;
        let input_tokens = serde_json::from_slice::<Value>(&body)
            .ok()
            .and_then(|value| value.get("input_tokens")?.as_u64())
            .ok_or_else(|| {
                ModelError::new(
                    ErrorKind::Protocol,
                    "count_tokens answered without input_tokens",
                )
            })?;
        memory.set_count_tokens(CountTokensSupport::Supported);
        Ok(TokenCount {
            input_tokens,
            backend_max_model_len: None,
            exactness: TokenCountExactness::ProviderCounted,
        })
    }

    /// The Models API listing (`GET /v1/models?limit=1000`), cached ten
    /// minutes in the endpoint's memory (EP §5.6.1). `Ok(None)` when the
    /// endpoint answers 401, 403 or 404: the normal gateway case, which
    /// falls back to the table and is cached too. Other failures are errors
    /// and are not cached.
    pub async fn discover(&self) -> Result<Option<Vec<DiscoveredModel>>> {
        let memory = &self.shared.memory;
        if let Some(models) = memory.models() {
            return Ok(models);
        }
        let request = HttpRequest {
            query: Some("limit=1000".into()),
            headers: vec![(
                HeaderName::from_static("anthropic-version"),
                HeaderValue::from_static(ANTHROPIC_VERSION),
            )],
            timeout: Some(DISCOVERY_TIMEOUT),
            ..HttpRequest::get("/v1/models")
        };
        let models = self
            .shared
            .client
            .exchange(request, Some(DISCOVERY_TIMEOUT), |sent| async move {
                match sent {
                    Sent::Success(response) => {
                        self.note_signals(&response.signals);
                        let body = response.bytes(MAX_MODELS_BODY_BYTES).await?;
                        Ok(Some(parse_models(&body)?))
                    }
                    Sent::Failure(failure) if matches!(failure.status, 401 | 403 | 404) => {
                        self.note_signals(&failure.signals);
                        Ok(None)
                    }
                    Sent::Failure(failure) => Err(self.error(&failure)),
                }
            })
            .await?;
        memory.set_models(models.clone());
        Ok(models)
    }

    /// Checks that the endpoint answers and accepts the credential with one
    /// free request, `GET /v1/models?limit=1`, within [`PROBE_TIMEOUT`]
    /// (EP §8.1). Nothing is cached, and the body is never read.
    pub async fn probe(&self) -> Result<Reachability> {
        let request = HttpRequest {
            query: Some("limit=1".into()),
            headers: vec![(
                HeaderName::from_static("anthropic-version"),
                HeaderValue::from_static(ANTHROPIC_VERSION),
            )],
            timeout: Some(PROBE_TIMEOUT),
            ..HttpRequest::get("/v1/models")
        };
        self.shared
            .client
            .exchange(request, Some(PROBE_TIMEOUT), |sent| async move {
                Ok(match sent {
                    Sent::Success(response) => {
                        self.note_signals(&response.signals);
                        Reachability::Listed(response.status.as_u16())
                    }
                    Sent::Failure(failure) => {
                        self.note_signals(&failure.signals);
                        match failure.status {
                            404 => Reachability::NoModelsApi,
                            401 | 403 => Reachability::Rejected(failure.status),
                            status => Reachability::Status(status),
                        }
                    }
                })
            })
            .await
    }

    async fn open(&self, response: HttpResponse, seals_stripped: bool) -> Result<AnthropicStream> {
        self.note_signals(&response.signals);
        if response.media_type() != Some("text/event-stream") {
            let status = response.status.as_u16();
            let signals = response.signals.clone();
            let body = response
                .bytes(crate::external::http::MAX_ERROR_BODY_BYTES)
                .await
                .unwrap_or_default();
            let api = ApiError::parse(status, &body);
            if api.error_type.is_some() {
                let failure = ErrorResponse {
                    status,
                    signals,
                    body,
                };
                return Err(self.api_error(&api, &failure));
            }
            return Err(ModelError::new(
                ErrorKind::Protocol,
                format!(
                    "{} did not answer with an event stream",
                    self.shared.client.plan().base().host
                ),
            ));
        }
        self.shared.memory.note_answered();
        let client = self.shared.client.clone();
        let mapper = EventMapper::new(
            &self.settings.model,
            self.endpoint_key().clone(),
            self.settings.limits.clone(),
        )
        .with_scrub(ProviderScrub::new(move |text| client.scrub(text)));
        Ok(AnthropicStream::new(
            response.into_body(),
            mapper,
            self.settings.limits.clone(),
            self.shared.client.clone(),
            seals_stripped,
        ))
    }
}
