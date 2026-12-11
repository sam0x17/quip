//! Responses error bodies and events to `ModelError`s (EP §9.1).
//!
//! An error body is `{"error": {"type", "code", "message", "param"}}`; a
//! `response.failed` event carries the same object at `response.error`,
//! and an `error` event either nests it at `error` (Codex's backend) or
//! puts `code` and `message` on the event itself (the public API).
//! Classification branches on the status, `error.type` and `error.code`,
//! as Codex 0.175 does (`codex-api/src/error.rs`, `api_bridge.rs`,
//! `sse/responses_error.rs`). The messages it reads are the item-cap error,
//! which has no code, the rate limit's "try again in" delay and, in a 403's
//! body, Cloudflare's block page. Codes Codex never retries, such as
//! `budget_reached` and `inference_hook_denied`, are terminal whether an
//! HTTP response or a failed stream carries them. Messages
//! shown are scrubbed and at most 500 characters; codes are scrubbed too,
//! and at most 64.

use crate::{
    ErrorKind, ModelError, TransientCause,
    external::http::{MAX_ERROR_MESSAGE_CHARS, ResponseSignals, bound_chars, provider_code},
    wire::common::{ProviderScrub, duration_words, now_ms, timestamp},
};
use quip_types::TimestampMs;
use serde_json::{Map, Value};
use std::fmt;

/// The longest "try again in" delay read from a message: ten minutes, as
/// for a `retry-after` header.
const MAX_MESSAGE_DELAY_MS: f64 = 600_000.0;

/// Codes for a request the provider's policy refused [V:src].
const POLICY_CODES: [&str; 5] = [
    "cyber_policy",
    "bio_policy",
    "invalid_prompt",
    "misalignment_policy_violation",
    "content_policy_violation",
];

/// Codes Codex 0.175 never retries that say the request itself can't be
/// served (`codex-api/src/error.rs`, `parse_terminal_provider_error`): an
/// access program the model or account lacks, or audio Quip never sends.
const TERMINAL_REQUEST_CODES: [&str; 9] = [
    "access_program_not_enabled",
    "invalid_access_program",
    "unsupported_access_program",
    "audio_too_large",
    "audio_too_short",
    "invalid_audio",
    "invalid_audio_data",
    "invalid_audio_format",
    "missing_audio_sample_rate",
];

/// What Codex shows for a 403 from Cloudflare's block page
/// (`api_bridge.rs`, `CLOUDFLARE_BLOCKED_MESSAGE`).
pub const CLOUDFLARE_BLOCKED_MESSAGE: &str =
    "Access blocked by Cloudflare. This usually happens when connecting from a restricted region";

/// An error the API reported, reduced to what Quip reads. Its `Debug`
/// leaves the unscrubbed message out.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ApiError {
    /// The HTTP status; `None` for a stream event.
    pub status: Option<u16>,
    /// `error.type`, such as `invalid_request_error` or
    /// `usage_limit_reached`.
    pub error_type: Option<String>,
    /// `error.code`, such as `server_is_overloaded`.
    pub error_code: Option<String>,
    /// `error.message`, unscrubbed: never shown before it is scrubbed.
    message: String,
    /// When a plan's usage limit resets, in Unix milliseconds.
    pub resets_at: Option<TimestampMs>,
    /// A 403 whose body names Cloudflare and says the request was blocked,
    /// as Codex tests it.
    pub cloudflare_blocked: bool,
}

impl fmt::Debug for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiError")
            .field("status", &self.status)
            .field("error_type", &self.error_type)
            .field("error_code", &self.error_code)
            .field("message_chars", &self.message.chars().count())
            .field("resets_at", &self.resets_at)
            .field("cloudflare_blocked", &self.cloudflare_blocked)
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
    /// OPENAI_API_KEY", for authentication errors.
    pub credential: Option<&'a str>,
    /// Scrubs provider text (the plan's [`crate::external::http::HttpClient::scrub`]).
    pub scrub: &'a dyn Fn(&str) -> String,
}

impl ApiError {
    /// Parses an error response body, at most 64 KiB of it. A body that
    /// isn't the API's error JSON keeps only the status and its text.
    pub fn parse(status: u16, body: &[u8]) -> Self {
        let value: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let mut error = match value.get("error").and_then(Value::as_object) {
            Some(object) => Self::from_error_object(object),
            None => Self::default(),
        };
        error.status = Some(status);
        // Codex reads the whole body; Cloudflare's block page is HTML.
        error.cloudflare_blocked = status == 403 && {
            let text = String::from_utf8_lossy(body);
            text.contains("Cloudflare") && text.contains("blocked")
        };
        if error.message.is_empty() && error.error_type.is_none() && error.error_code.is_none() {
            // A gateway's plain-text error: kept for scrubbing and display.
            error.message = String::from_utf8_lossy(&body[..body.len().min(4 * 1024)])
                .trim()
                .to_owned();
        }
        error
    }

    /// The error of a `response.failed` event: `response.error`.
    pub fn from_failed(event: &Map<String, Value>) -> Self {
        event
            .get("response")
            .and_then(|response| response.get("error"))
            .and_then(Value::as_object)
            .map(Self::from_error_object)
            .unwrap_or_default()
    }

    /// The error of an `error` event: its `error` object, or the event's
    /// own `code` and `message`.
    pub fn from_event(event: &Map<String, Value>) -> Self {
        match event.get("error").and_then(Value::as_object) {
            Some(object) => Self::from_error_object(object),
            None => Self::from_error_object(event),
        }
    }

    fn from_error_object(object: &Map<String, Value>) -> Self {
        let text = |name: &str| object.get(name).and_then(Value::as_str);
        let resets_at = object.get("resets_at").and_then(timestamp).or_else(|| {
            object
                .get("resets_in_seconds")
                .and_then(Value::as_u64)
                .map(|seconds| now_ms().saturating_add(seconds.saturating_mul(1_000)))
        });
        let error_type = text("type")
            .filter(|kind| *kind != "error")
            .and_then(provider_code);
        Self {
            status: None,
            error_type,
            error_code: text("code").and_then(provider_code),
            message: text("message").unwrap_or_default().to_owned(),
            resets_at,
            cloudflare_blocked: false,
        }
    }

    fn is(&self, name: &str) -> bool {
        self.error_type.as_deref() == Some(name) || self.error_code.as_deref() == Some(name)
    }

    fn is_any(&self, names: &[&str]) -> bool {
        names.iter().any(|name| self.is(name))
    }

    /// The code shown in parentheses, before scrubbing: `error.code`, else
    /// `error.type`.
    pub fn code(&self) -> Option<&str> {
        self.error_code.as_deref().or(self.error_type.as_deref())
    }

    /// A 400 about replayed reasoning, which a request carrying seals
    /// retries once without them (EP §5.4.3): `invalid_encrypted_content`,
    /// or a message about the encrypted content or a reasoning item. A 400
    /// that mentions neither, such as a bad image or an unsupported effort,
    /// is final at once instead of costing a second request. A context
    /// overflow and a policy refusal never are.
    pub fn rejects_seals(&self) -> bool {
        let message = self.message.to_ascii_lowercase();
        self.status == Some(400)
            && (self.is("invalid_encrypted_content")
                || message.contains("encrypted")
                || (message.contains("reasoning") && message.contains("item")))
            && !self.is_context_overflow()
            && !self.is_any(&POLICY_CODES)
    }

    /// `context_length_exceeded`, or the item cap: "Invalid 'input': array
    /// too long", which has no code of its own.
    fn is_context_overflow(&self) -> bool {
        let message = self.message.to_ascii_lowercase();
        self.is("context_length_exceeded")
            || (message.contains("array too long") && message.contains("'input'"))
    }

    /// Whether the message names `model`, as a 404 for an unavailable model
    /// does.
    pub fn names_model(&self, model: &str) -> bool {
        !model.is_empty() && self.message.contains(model)
    }

    /// The delay a rate-limit message asks for: "try again in 1.5s", "in
    /// 20ms" or "in 3 seconds", as Codex reads it [V:src
    /// `sse/responses_error.rs`].
    pub fn message_delay_ms(&self) -> Option<u64> {
        try_again_in(&self.message)
    }

    /// The error for a failed stream: a `response.failed` or `error` event,
    /// after output began (`started`) or before. `scrub` runs over the
    /// whole provider message before it is cut to 500 characters.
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
        // The provider's message after `summary`, or `fallback` (Codex's
        // text for the code) when it sent none.
        let with_detail_or = |summary: &str, fallback: &str| {
            let detail = scrubbed();
            let detail = if detail.trim().is_empty() {
                fallback
            } else {
                detail.as_str()
            };
            if detail.is_empty() {
                summary.to_owned()
            } else {
                format!("{summary}: {detail}")
            }
        };
        let with_detail = |summary: &str| with_detail_or(summary, "");
        let host = context.map_or("the endpoint", |context| context.host);
        let model = context.map_or("", |context| context.model);
        let status = self.status;
        let mut retry_after_ms = signals.retry_after_ms;
        // Codes Codex never retries, which `x-should-retry` can't make
        // transient either.
        let terminal = self.is_any(&["budget_reached", "inference_hook_denied"])
            || self.is_any(&TERMINAL_REQUEST_CODES)
            || self.cloudflare_blocked;
        let (kind, message, transient): (ErrorKind, String, Option<TransientCause>) = if self
            .is("usage_limit_reached")
        {
            let message = match self.resets_at {
                Some(at) => format!(
                    "Usage limit reached; resets in {}.",
                    duration_words(at.saturating_sub(now_ms()))
                ),
                None => "Usage limit reached.".into(),
            };
            (ErrorKind::QuotaExhausted, message, None)
        } else if self.is("usage_not_included") {
            (
                ErrorKind::QuotaExhausted,
                "This plan doesn't include Codex usage.".into(),
                None,
            )
        } else if self.is_any(&[
            "insufficient_quota",
            "credit_balance_exhausted",
            "organization_usage_limit_exceeded",
        ]) {
            (
                ErrorKind::QuotaExhausted,
                format!("Quota exhausted at {host}; check the plan and billing."),
                None,
            )
        } else if let Some(scope) = self.spend_limit_scope() {
            (
                ErrorKind::QuotaExhausted,
                format!("Spend limit reached for this API {scope}."),
                None,
            )
        } else if self.is("budget_reached") {
            (
                ErrorKind::QuotaExhausted,
                with_detail("Codex budget reached"),
                None,
            )
        } else if self.is("inference_hook_denied") {
            (
                ErrorKind::Refused,
                with_detail_or(
                    "Codex refused the request",
                    "Your workspace inference hook blocked this request.",
                ),
                None,
            )
        } else if self.is_any(&TERMINAL_REQUEST_CODES) {
            let fallback = if self.is("access_program_not_enabled") {
                "The requested access program is not enabled."
            } else if self.is_any(&["invalid_access_program", "unsupported_access_program"]) {
                "The requested access program cannot be used with this model."
            } else {
                "Invalid audio input."
            };
            (
                ErrorKind::InvalidRequest,
                with_detail_or("Codex rejected the request", fallback),
                None,
            )
        } else if self.cloudflare_blocked {
            (
                ErrorKind::Refused,
                format!("{CLOUDFLARE_BLOCKED_MESSAGE} (HTTP 403 from {host})."),
                None,
            )
        } else if self.is_any(&["server_is_overloaded", "policy_capacity_unavailable"]) {
            (
                ErrorKind::Backend,
                "Codex servers are overloaded".into(),
                Some(TransientCause::Overloaded),
            )
        } else if self.is_any(&["rate_limit_exceeded", "slow_down"]) || status == Some(429) {
            retry_after_ms = retry_after_ms.or_else(|| self.message_delay_ms());
            (
                ErrorKind::RateLimited,
                "Codex rate limit".into(),
                Some(TransientCause::RateLimited),
            )
        } else if self.is_any(&POLICY_CODES) {
            (
                ErrorKind::Refused,
                with_detail("Codex refused the request"),
                None,
            )
        } else if self.is_context_overflow() {
            (
                ErrorKind::ContextOverflow,
                "The conversation is too long for the model's context window".into(),
                None,
            )
        } else if self.is("model_not_found") || (status == Some(404) && self.names_model(model)) {
            let message = if model.is_empty() {
                with_detail("The model isn't available")
            } else {
                format!("{model} isn't available at {host}.")
            };
            (ErrorKind::InvalidRequest, message, None)
        } else if matches!(status, Some(401 | 403))
            || self.is_any(&[
                "invalid_api_key",
                "authentication_error",
                "permission_error",
            ])
        {
            let credential = context
                .and_then(|context| context.credential)
                .unwrap_or("the request's credential");
            let status = status.map_or(String::new(), |status| format!(" (HTTP {status})"));
            (
                ErrorKind::Authentication,
                format!("Codex rejected {credential} at {host}{status}."),
                None,
            )
        } else if status == Some(413) {
            (
                ErrorKind::LimitExceeded,
                with_detail("The request is too large for the endpoint"),
                None,
            )
        } else if status == Some(404) {
            (
                ErrorKind::InvalidRequest,
                with_detail(&format!(
                    "{host} has no Responses API at this path (HTTP 404)"
                )),
                None,
            )
        } else if status == Some(504) {
            (
                ErrorKind::Backend,
                "Codex timed out".into(),
                Some(TransientCause::Timeout),
            )
        } else if status == Some(408) {
            (
                ErrorKind::Backend,
                "the request timed out".into(),
                Some(TransientCause::Timeout),
            )
        } else if status.is_some_and(|status| status >= 500) || self.is("server_error") {
            (
                ErrorKind::Backend,
                with_detail("Codex had a server error"),
                Some(TransientCause::ServerError),
            )
        } else if status.is_none() {
            // A failed response with any other code: Codex retries it
            // [V:src `parse_failed_response`].
            (
                ErrorKind::Backend,
                with_detail("Codex failed the response"),
                Some(TransientCause::ServerError),
            )
        } else {
            (
                ErrorKind::InvalidRequest,
                with_detail("Codex rejected the request"),
                None,
            )
        };
        // `x-should-retry` overrides the row, except that quota,
        // authentication, refusals and Codex's terminal codes are never
        // transient (EP §9.2).
        let transient = match signals.should_retry {
            _ if terminal => None,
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
            retry_after_ms,
            resets_at: if kind == ErrorKind::QuotaExhausted {
                self.resets_at
            } else {
                None
            },
            // The code is provider text too: a gateway can put anything in
            // `error.code`.
            provider_code: self.code().and_then(|code| provider_code(&scrub(code))),
            // Only a local engine's memory guard sends those numbers.
            memory: None,
        }
    }

    /// `api_key`, `project` or `organization` for a `*_spend_limit_exceeded`
    /// code.
    fn spend_limit_scope(&self) -> Option<&'static str> {
        [
            ("api_key_spend_limit_exceeded", "key"),
            ("project_spend_limit_exceeded", "project"),
            ("organization_spend_limit_exceeded", "organization"),
        ]
        .into_iter()
        .find_map(|(code, scope)| self.is(code).then_some(scope))
    }
}

/// `(?i)try again in\s*(\d+(?:\.\d+)?)\s*(s|ms|seconds?)`, in
/// milliseconds.
pub(crate) fn try_again_in(message: &str) -> Option<u64> {
    const PHRASE: &str = "try again in";
    let lower = message.to_ascii_lowercase();
    let mut from = 0;
    while let Some(found) = lower[from..].find(PHRASE) {
        let start = from + found + PHRASE.len();
        from = start;
        let rest = lower[start..].trim_start();
        let digits = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let number = &rest[..digits];
        let Some(value) = parse_decimal(number) else {
            continue;
        };
        let unit = rest[digits..].trim_start();
        let millis = if unit.starts_with("ms") {
            value
        } else if unit.starts_with('s') {
            value * 1_000.0
        } else {
            continue;
        };
        return Some(millis.clamp(0.0, MAX_MESSAGE_DELAY_MS).ceil() as u64);
    }
    None
}

/// `\d+(?:\.\d+)?` exactly.
fn parse_decimal(text: &str) -> Option<f64> {
    let (whole, fraction) = match text.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (text, None),
    };
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    if !digits(whole) || fraction.is_some_and(|fraction| !digits(fraction)) {
        return None;
    }
    text.parse().ok()
}

#[cfg(test)]
mod tests;
