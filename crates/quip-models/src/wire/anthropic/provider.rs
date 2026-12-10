//! The Anthropic Messages provider (EP §5.2, §9.1).

use super::{
    error::{ApiError, ErrorContext},
    memory::{BetaQuery, EndpointMemory},
    model::{ModelTraits, Thinking, ThinkingDisplay},
    request::{ANTHROPIC_VERSION, MessagesRequest, RequestPlan, build},
    sse::EventMapper,
    stream::AnthropicStream,
};
use crate::{
    CompletionRequest, ErrorKind, ModelError, Result, StreamLimits,
    external::http::{
        EndpointKey, ErrorResponse, HttpClient, HttpPlan, HttpRequest, HttpResponse, Sent,
    },
    vision::ImageTokenProfile,
};
use quip_external_config::claude::{
    credentials::ClaudeEndpoint,
    knobs::{CacheTtl, EffortKnob, request_max_tokens},
};
use reqwest::header::{HeaderName, HeaderValue};
use std::{fmt, sync::Arc};

/// The input window assumed for a model whose window is unknown (EP
/// §5.6.1).
pub const UNKNOWN_API_WINDOW: u64 = 200_000;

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
        }
    }
}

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
            settings: self.settings,
        }
    }

    /// The same endpoint with other per-route settings.
    pub fn with_settings(&self, settings: AnthropicSettings) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            settings,
        }
    }

    pub fn settings(&self) -> &AnthropicSettings {
        &self.settings
    }

    pub fn model(&self) -> &str {
        &self.settings.model
    }

    pub fn endpoint_key(&self) -> &EndpointKey {
        self.shared.client.plan().key()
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

    /// The private-chat variant: no prompt-cache breakpoints.
    pub fn without_cache_store(mut self) -> Self {
        self.settings.cache = None;
        self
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

    pub(crate) fn note_signals(&self, signals: &crate::external::http::ResponseSignals) {
        if signals.subscription {
            self.shared.memory.note_subscription();
        }
    }

    /// Streams a response. A 400 `invalid_request_error` on a request that
    /// carried seals is retried once with every seal stripped; that retry
    /// is not a model-retry attempt, and the stream reports it through
    /// [`AnthropicStream::seals_stripped`].
    pub async fn stream(&self, request: CompletionRequest) -> Result<AnthropicStream> {
        let thinking = self.thinking();
        let mut strip = false;
        loop {
            let built = self.build(&request, &thinking, strip)?;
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
                Sent::Success(response) => return self.open(response, strip).await,
                Sent::Failure(failure) => failure,
            };
            self.note_signals(&failure.signals);
            let api = ApiError::parse(failure.status, &failure.body);
            if !strip && built.carries_seals && api.is_invalid_request() {
                strip = true;
                continue;
            }
            return Err(self.api_error(&api, &failure));
        }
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
        let mapper = EventMapper::new(
            &self.settings.model,
            self.endpoint_key().clone(),
            self.settings.limits.clone(),
        );
        Ok(AnthropicStream::new(
            response.into_body(),
            mapper,
            self.settings.limits.clone(),
            self.shared.client.clone(),
            seals_stripped,
        ))
    }
}
