//! The OpenAI Responses provider (EP §5.3, §9.1).

use super::{
    error::{ApiError, ErrorContext},
    request::{MAX_INPUT_ITEMS, RequestPlan, ResponsesRequest, build, count_items},
    sse::EventMapper,
};
use crate::{
    CompletionRequest, ErrorKind, ModelError, Result, StreamLimits, TransientCause,
    external::http::{
        EndpointKey, ErrorResponse, HttpClient, HttpPlan, HttpRequest, HttpResponse,
        ResponseSignals, ResponsesEndpoint, Sent,
    },
    vision::ImageTokenProfile,
    wire::{
        anthropic::{PROBE_TIMEOUT, Reachability},
        common::ProviderScrub,
        seals::SealMemory,
        stream::SseStream,
    },
};
use reqwest::header::{HeaderName, HeaderValue};
use std::{fmt, sync::Arc, sync::Mutex};

/// The path a request is posted to, under the base URL, as Codex does.
pub const RESPONSES_PATH: &str = "/responses";

/// A streamed Responses response.
pub type ResponsesStream = SseStream<EventMapper>;

/// The per-route choices a provider is built with.
#[derive(Clone, Debug)]
pub struct ResponsesSettings {
    /// The wire model id.
    pub model: String,
    /// `reasoning.effort`, such as `medium`; none is sent when `None`.
    pub effort: Option<String>,
    /// `reasoning.summary`, such as `auto`; none is sent when `None`.
    pub summary: Option<String>,
    /// `text.verbosity`, when the model takes it and it is configured.
    pub verbosity: Option<String>,
    /// Whether the model takes images.
    pub images: bool,
    /// `prompt_cache_key`: the chat's session id.
    pub prompt_cache_key: Option<String>,
    pub limits: StreamLimits,
    /// The id messages from this route carry, such as `codex/gpt-5.5`; the
    /// wire model when `None`.
    pub id: Option<String>,
    /// The chat's rejected seals; `None` keeps none across requests.
    pub seals: Option<Arc<SealMemory>>,
}

impl ResponsesSettings {
    /// Settings with no reasoning, summary or verbosity sent, images on and
    /// no cache key.
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            effort: None,
            summary: None,
            verbosity: None,
            images: true,
            prompt_cache_key: None,
            limits: StreamLimits::default(),
            id: None,
            seals: None,
        }
    }
}

/// What one Responses endpoint has shown, shared by every provider for its
/// endpoint key: whether it sent a subscription signal not yet shown.
#[derive(Debug, Default)]
pub struct ResponsesMemory {
    state: Mutex<(bool, bool)>,
}

impl ResponsesMemory {
    fn note_subscription(&self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0 = true;
    }

    /// True once after a non-first-party response carried
    /// `x-codex-primary-*` or `x-codex-secondary-*` headers: the runtime
    /// shows its one notice (`codex.subscription_gateway`) then.
    pub fn take_subscription_notice(&self) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (seen, shown) = &mut *state;
        if *seen && !*shown {
            *shown = true;
            true
        } else {
            false
        }
    }
}

struct Shared {
    client: HttpClient,
    memory: Arc<ResponsesMemory>,
}

/// Streams a model over the Responses API. Clones share the connection
/// pool and the endpoint's memory.
#[derive(Clone)]
pub struct ResponsesProvider {
    shared: Arc<Shared>,
    settings: ResponsesSettings,
}

impl fmt::Debug for ResponsesProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResponsesProvider")
            .field("model", &self.settings.model)
            .field("client", &self.shared.client)
            .finish_non_exhaustive()
    }
}

impl ResponsesProvider {
    /// A provider for a resolved endpoint, behind the ChatGPT backend and
    /// token guards ([`HttpPlan::responses`]).
    pub fn new(endpoint: ResponsesEndpoint, settings: ResponsesSettings) -> Result<Self> {
        Self::from_plan(HttpPlan::responses(endpoint), settings)
    }

    /// A provider for a plan built by the caller, such as one with more known
    /// secrets or a shorter idle timeout.
    pub fn from_plan(plan: HttpPlan, settings: ResponsesSettings) -> Result<Self> {
        Ok(Self {
            shared: Arc::new(Shared {
                client: HttpClient::new(plan)?,
                memory: Arc::new(ResponsesMemory::default()),
            }),
            settings,
        })
    }

    /// Shares `memory`, the runtime's record for this endpoint key.
    pub fn with_memory(self, memory: Arc<ResponsesMemory>) -> Self {
        Self {
            shared: Arc::new(Shared {
                client: self.shared.client.clone(),
                memory,
            }),
            settings: self.settings,
        }
    }

    /// The same endpoint with other per-route settings.
    pub fn with_settings(&self, settings: ResponsesSettings) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            settings,
        }
    }

    pub fn settings(&self) -> &ResponsesSettings {
        &self.settings
    }

    pub fn model(&self) -> &str {
        &self.settings.model
    }

    pub fn endpoint_key(&self) -> &EndpointKey {
        self.shared.client.plan().key()
    }

    /// The endpoint's credential values for the chat's redactor, in a set
    /// that gives none back ([`HttpPlan::redaction_credentials`]).
    pub fn redaction_credentials(&self) -> quip_secrets::Credentials {
        self.shared.client.plan().redaction_credentials()
    }

    pub fn memory(&self) -> &Arc<ResponsesMemory> {
        &self.shared.memory
    }

    /// How the model's images are charged.
    pub fn image_tokens(&self) -> ImageTokenProfile {
        ImageTokenProfile::OpenAiResponses
    }

    fn plan(&self, strip_seals: bool) -> RequestPlan<'_> {
        let settings = &self.settings;
        RequestPlan {
            model: &settings.model,
            endpoint: self.endpoint_key(),
            effort: settings.effort.as_deref(),
            summary: settings.summary.as_deref(),
            verbosity: settings.verbosity.as_deref(),
            prompt_cache_key: settings.prompt_cache_key.as_deref(),
            strip_seals,
            seals: settings.seals.as_deref(),
            images: settings.images,
            limits: &settings.limits,
        }
    }

    pub(crate) fn build(
        &self,
        request: &CompletionRequest,
        strip_seals: bool,
    ) -> Result<ResponsesRequest> {
        build(request, &self.plan(strip_seals))
    }

    /// How many `input` items the request would send, for the item trigger
    /// of compaction (EP §7.4).
    pub fn count_items(&self, request: &CompletionRequest) -> usize {
        count_items(request, &self.plan(false))
    }

    fn headers() -> Vec<(HeaderName, HeaderValue)> {
        vec![
            (
                reqwest::header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            ),
            (
                reqwest::header::ACCEPT,
                HeaderValue::from_static("text/event-stream"),
            ),
        ]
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

    fn note_signals(&self, signals: &ResponseSignals) {
        if signals.subscription {
            self.shared.memory.note_subscription();
        }
    }

    /// Whether the endpoint answers and accepts the credential, with one
    /// free `GET <base>/models` within [`PROBE_TIMEOUT`] (EP §8.1): 2xx
    /// lists models, 404 is reachable without a models list, and 401 or
    /// 403 rejects the credential.
    pub async fn probe(&self) -> Result<Reachability> {
        let exchange = async {
            let sent = self
                .shared
                .client
                .send(HttpRequest {
                    timeout: Some(PROBE_TIMEOUT),
                    ..HttpRequest::get("/models")
                })
                .await?;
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
        };
        tokio::time::timeout(PROBE_TIMEOUT, exchange)
            .await
            .unwrap_or_else(|_| {
                Err(ModelError::transient(
                    ErrorKind::Transport,
                    format!(
                        "{} didn't answer within the timeout",
                        self.shared.client.plan().base().host
                    ),
                    TransientCause::Timeout,
                ))
            })
    }

    /// Streams a response. A request over the API's 16,384 input items
    /// fails `ContextOverflow` before it is sent, so the compact-once path
    /// runs. A 400 about replayed reasoning ([`ApiError::rejects_seals`])
    /// on a request that carried seals is retried once with every seal
    /// stripped; that retry is not a model-retry attempt, and the stream
    /// reports it through [`ResponsesStream::seals_stripped`].
    pub async fn stream(&self, request: CompletionRequest) -> Result<ResponsesStream> {
        let mut strip = false;
        loop {
            let built = self.build(&request, strip)?;
            if built.items > MAX_INPUT_ITEMS {
                return Err(ModelError {
                    provider_code: Some("too_many_input_items".into()),
                    ..ModelError::new(
                        ErrorKind::ContextOverflow,
                        format!(
                            "The conversation has {} input items; the Responses API takes at most {MAX_INPUT_ITEMS}",
                            built.items
                        ),
                    )
                });
            }
            let body = built.encode(&self.settings.limits)?;
            let sent = self
                .shared
                .client
                .send(HttpRequest {
                    headers: Self::headers(),
                    ..HttpRequest::post_json(RESPONSES_PATH, body)
                })
                .await?;
            let failure = match sent {
                Sent::Success(response) => return self.open(response, strip).await,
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
            return Err(self.api_error(&api, &failure));
        }
    }

    async fn open(&self, response: HttpResponse, seals_stripped: bool) -> Result<ResponsesStream> {
        self.note_signals(&response.signals);
        if response.media_type() != Some("text/event-stream") {
            let status = response.status.as_u16();
            let signals = response.signals.clone();
            let body = response
                .bytes(crate::external::http::MAX_ERROR_BODY_BYTES)
                .await
                .unwrap_or_default();
            let api = ApiError::parse(status, &body);
            if api.error_code.is_some() || api.error_type.is_some() {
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
        let client = self.shared.client.clone();
        let mapper = EventMapper::new(
            &self.settings.model,
            self.endpoint_key().clone(),
            self.settings.limits.clone(),
        )
        .with_scrub(ProviderScrub::new(move |text| client.scrub(text)));
        Ok(ResponsesStream::new(
            response.into_body(),
            mapper,
            self.settings.limits.clone(),
            self.shared.client.clone(),
            seals_stripped,
        ))
    }
}
