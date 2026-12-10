//! Anthropic error bodies and events to `ModelError`s (EP §9.1).
//!
//! An error body is `{"type": "error", "error": {"type", "message",
//! "details"?}, "request_id"}`; an SSE `error` event has the same `error`
//! object. Classification branches on the status, `error.type` and
//! `error.details.error_code`. The one message it matches is "prompt is too
//! long", for which the API has no code, and the data-retention wording of
//! the Fable models. Messages shown are scrubbed and at most 500
//! characters; codes are scrubbed too, and at most 64.

use crate::{
    ErrorKind, ModelError, TransientCause,
    external::http::{MAX_ERROR_MESSAGE_CHARS, ResponseSignals, bound_chars, provider_code},
};
use quip_types::TimestampMs;
use serde_json::{Map, Value};
use std::{
    fmt,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

/// Scrubs provider text before it is cut or shown. The direct provider's
/// scrubber knows the endpoint's secrets
/// ([`crate::external::http::HttpClient::scrub`]); [`ProviderScrub::patterns`]
/// knows only the credential shapes.
#[derive(Clone)]
pub struct ProviderScrub(Arc<dyn Fn(&str) -> String + Send + Sync>);

impl ProviderScrub {
    pub fn new(scrub: impl Fn(&str) -> String + Send + Sync + 'static) -> Self {
        Self(Arc::new(scrub))
    }

    /// The credential-shape patterns alone.
    pub fn patterns() -> Self {
        Self::new(|text| quip_external_config::scrub::scrub(text, &[]))
    }

    pub fn scrub(&self, text: &str) -> String {
        (self.0)(text)
    }
}

impl Default for ProviderScrub {
    fn default() -> Self {
        Self::patterns()
    }
}

impl fmt::Debug for ProviderScrub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ProviderScrub")
    }
}

/// An error the API reported, reduced to what Quip reads. Its `Debug`
/// leaves the unscrubbed message out.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ApiError {
    /// The HTTP status; `None` for an SSE `error` event.
    pub status: Option<u16>,
    /// `error.type`, such as `overloaded_error`.
    pub error_type: Option<String>,
    /// `error.details.error_code`, such as `enforced_spend_limit_reached`.
    pub error_code: Option<String>,
    /// `error.message`, unscrubbed: never shown before
    /// [`ApiError::model_error`] scrubs it.
    message: String,
    pub request_id: Option<String>,
    /// When a plan's usage limit resets, in Unix milliseconds.
    pub resets_at: Option<TimestampMs>,
}

impl fmt::Debug for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiError")
            .field("status", &self.status)
            .field("error_type", &self.error_type)
            .field("error_code", &self.error_code)
            .field("message_chars", &self.message.chars().count())
            .field("request_id", &self.request_id)
            .field("resets_at", &self.resets_at)
            .finish()
    }
}

/// What classification needs beyond the body.
pub struct ErrorContext<'a> {
    /// The wire model id of the request.
    pub model: &'a str,
    /// The endpoint's host, for messages.
    pub host: &'a str,
    /// Which credential the request carried, such as "the Bearer token from
    /// ANTHROPIC_AUTH_TOKEN from the environment", for authentication errors.
    pub credential: Option<&'a str>,
    /// Scrubs provider text (the plan's [`crate::external::http::HttpClient::scrub`]).
    pub scrub: &'a dyn Fn(&str) -> String,
}

impl ApiError {
    /// Parses an error response body, at most 64 KiB of it. A body that
    /// isn't the API's error JSON keeps only the status.
    pub fn parse(status: u16, body: &[u8]) -> Self {
        let value: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let mut error = match value.get("error").and_then(Value::as_object) {
            Some(object) => Self::from_error_object(object),
            None => Self::default(),
        };
        error.status = Some(status);
        error.request_id = value
            .get("request_id")
            .and_then(Value::as_str)
            .and_then(provider_code);
        if error.message.is_empty() && error.error_type.is_none() {
            // A gateway's plain-text error: kept for scrubbing and display.
            error.message = String::from_utf8_lossy(&body[..body.len().min(4 * 1024)])
                .trim()
                .to_owned();
        }
        error
    }

    /// The `error` object of an SSE `error` event.
    pub fn from_event(event: &Map<String, Value>) -> Self {
        event
            .get("error")
            .and_then(Value::as_object)
            .map(Self::from_error_object)
            .unwrap_or_default()
    }

    fn from_error_object(object: &Map<String, Value>) -> Self {
        let text = |value: Option<&Value>| value.and_then(Value::as_str).map(str::to_owned);
        let details = object.get("details").and_then(Value::as_object);
        let resets_at = object
            .get("resets_at")
            .or_else(|| details.and_then(|details| details.get("resets_at")))
            .and_then(timestamp)
            .or_else(|| {
                object
                    .get("resets_in_seconds")
                    .or_else(|| details.and_then(|details| details.get("resets_in_seconds")))
                    .and_then(Value::as_u64)
                    .map(|seconds| now_ms().saturating_add(seconds.saturating_mul(1_000)))
            });
        Self {
            status: None,
            error_type: text(object.get("type")).as_deref().and_then(provider_code),
            error_code: text(details.and_then(|details| details.get("error_code")))
                .or_else(|| text(object.get("code")))
                .as_deref()
                .and_then(provider_code),
            message: text(object.get("message")).unwrap_or_default(),
            request_id: None,
            resets_at,
        }
    }

    fn is(&self, name: &str) -> bool {
        self.error_type.as_deref() == Some(name) || self.error_code.as_deref() == Some(name)
    }

    /// The code shown in parentheses, before scrubbing: the detail code,
    /// else the type.
    pub fn code(&self) -> Option<&str> {
        self.error_code.as_deref().or(self.error_type.as_deref())
    }

    /// A 400 `invalid_request_error` about thinking blocks or their
    /// signatures, which a request carrying seals retries once without them
    /// (EP §5.4.3). The API names the block and the field (``Invalid
    /// `signature` in `thinking` block``), so a message that mentions
    /// neither, such as an oversized `max_tokens` or a bad image, is final
    /// at once instead of costing a second request. A context overflow and
    /// the retention error never are.
    pub fn rejects_seals(&self) -> bool {
        let message = self.message.to_ascii_lowercase();
        self.status == Some(400)
            && self.error_type.as_deref() == Some("invalid_request_error")
            && (message.contains("signature") || message.contains("thinking"))
            && !self.is_context_overflow()
            && !self.is_retention()
    }

    fn is_context_overflow(&self) -> bool {
        self.is("model_context_window_exceeded")
            || self
                .message
                .to_ascii_lowercase()
                .contains("prompt is too long")
    }

    fn is_retention(&self) -> bool {
        self.message.to_ascii_lowercase().contains("data retention")
    }

    /// Whether the message names `model`, as a 404 for an unavailable model
    /// does.
    pub fn names_model(&self, model: &str) -> bool {
        !model.is_empty() && self.message.contains(model)
    }

    /// The error for a failed stream: an SSE `error` event, after output
    /// began (`started`) or before. `scrub` runs over the whole provider
    /// message before it is cut to 500 characters, so a secret across the
    /// cut is never left in part.
    pub fn stream_error(&self, started: bool, scrub: &ProviderScrub) -> ModelError {
        let mut error = self.classify(&ResponseSignals::default(), &|text| scrub.scrub(text), None);
        if started && error.kind == ErrorKind::Transport {
            error.kind = ErrorKind::UncertainResponse;
        }
        error
    }

    /// The model error for this API error, with the response's signals
    /// applied and provider text scrubbed.
    pub fn model_error(&self, signals: &ResponseSignals, context: &ErrorContext<'_>) -> ModelError {
        self.classify(signals, context.scrub, Some(context))
    }

    /// Classifies the error. Provider text is scrubbed whole, then cut.
    fn classify(
        &self,
        signals: &ResponseSignals,
        scrub: &dyn Fn(&str) -> String,
        context: Option<&ErrorContext<'_>>,
    ) -> ModelError {
        let scrubbed = || bound_chars(&scrub(&self.message), MAX_ERROR_MESSAGE_CHARS);
        let with_detail = |summary: &str| {
            let detail = scrubbed();
            if detail.is_empty() {
                summary.to_owned()
            } else {
                format!("{summary}: {detail}")
            }
        };
        let host = context.map_or("the endpoint", |context| context.host);
        let model = context.map_or("", |context| context.model);
        let status = self.status;
        let (kind, message, transient): (ErrorKind, String, Option<TransientCause>) = if status
            == Some(529)
            || self.is("overloaded_error")
        {
            (
                ErrorKind::Backend,
                "Claude is overloaded".into(),
                Some(TransientCause::Overloaded),
            )
        } else if self.is("enforced_spend_limit_reached") {
            (
                ErrorKind::QuotaExhausted,
                "Spend limit reached for this API organization.".into(),
                None,
            )
        } else if self.is("usage_limit_reached") {
            let message = match self.resets_at {
                Some(at) => format!(
                    "Usage limit reached; resets in {}.",
                    duration_words(at.saturating_sub(now_ms()))
                ),
                None => "Usage limit reached.".into(),
            };
            (ErrorKind::QuotaExhausted, message, None)
        } else if status == Some(402) || self.is("billing_error") {
            (
                ErrorKind::QuotaExhausted,
                with_detail("Claude refused the request for a billing reason"),
                None,
            )
        } else if status == Some(429) || self.is("rate_limit_error") {
            (
                ErrorKind::RateLimited,
                "Claude rate limit".into(),
                Some(TransientCause::RateLimited),
            )
        } else if matches!(status, Some(401 | 403))
            || self.is("authentication_error")
            || self.is("permission_error")
        {
            let credential = context
                .and_then(|context| context.credential)
                .unwrap_or("the request's credential");
            let status = status.map_or(String::new(), |status| format!(" (HTTP {status})"));
            (
                ErrorKind::Authentication,
                format!(
                    "Claude rejected {credential} at {host}{status}. Check it with `claude auth status`."
                ),
                None,
            )
        } else if status == Some(413) || self.is("request_too_large") {
            (
                ErrorKind::LimitExceeded,
                with_detail("The request is too large for Claude"),
                None,
            )
        } else if self.is_context_overflow() {
            (
                ErrorKind::ContextOverflow,
                "The conversation is too long for the model's context window".into(),
                None,
            )
        } else if status == Some(404) || self.is("not_found_error") {
            let message = if self.names_model(model) {
                format!("{model} isn't available at {host}.")
            } else {
                with_detail(&format!(
                    "{host} has no Messages API at this path (HTTP 404)"
                ))
            };
            (ErrorKind::InvalidRequest, message, None)
        } else if self.is_retention() {
            (
                ErrorKind::InvalidRequest,
                "This model needs 30-day data retention on the organization.".into(),
                None,
            )
        } else if status == Some(504) || self.is("timeout_error") {
            (
                ErrorKind::Backend,
                "Claude timed out".into(),
                Some(TransientCause::Timeout),
            )
        } else if status == Some(408) {
            (
                ErrorKind::Backend,
                "the request timed out".into(),
                Some(TransientCause::Timeout),
            )
        } else if status.is_some_and(|status| status >= 500) || self.is("api_error") {
            (
                ErrorKind::Backend,
                with_detail("Claude had a server error"),
                Some(TransientCause::ServerError),
            )
        } else if status.is_none() && self.error_type.is_none() {
            (
                ErrorKind::Protocol,
                "the stream reported an error without a type".into(),
                None,
            )
        } else {
            (
                ErrorKind::InvalidRequest,
                with_detail("Claude rejected the request"),
                None,
            )
        };
        // `x-should-retry` overrides the row, except that quota,
        // authentication and refusals are never transient (EP §9.2).
        let transient = match signals.should_retry {
            Some(false) => None,
            Some(true)
                if !matches!(
                    kind,
                    ErrorKind::QuotaExhausted | ErrorKind::Authentication | ErrorKind::Refused
                ) =>
            {
                transient.or(Some(TransientCause::ServerError))
            }
            _ => transient,
        };
        ModelError {
            kind,
            message,
            status,
            transient,
            retry_after_ms: signals.retry_after_ms,
            resets_at: if kind == ErrorKind::QuotaExhausted {
                self.resets_at
            } else {
                None
            },
            // The code is provider text too: a gateway can put anything in
            // `error.code`.
            provider_code: self.code().and_then(|code| provider_code(&scrub(code))),
        }
    }
}

/// A `resets_at` value: Unix seconds, or milliseconds when it is that large.
fn timestamp(value: &Value) -> Option<TimestampMs> {
    let number = value
        .as_u64()
        .or_else(|| value.as_str()?.trim().parse().ok())?;
    Some(if number > 100_000_000_000 {
        number
    } else {
        number.saturating_mul(1_000)
    })
}

fn now_ms() -> TimestampMs {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// "2 h 5 min", "40 min", "under a minute".
fn duration_words(ms: u64) -> String {
    let minutes = ms.div_ceil(60_000);
    match (minutes / 60, minutes % 60) {
        (0, 0) => "under a minute".into(),
        (0, minutes) => format!("{minutes} min"),
        (hours, 0) => format!("{hours} h"),
        (hours, minutes) => format!("{hours} h {minutes} min"),
    }
}

#[cfg(test)]
mod tests;
