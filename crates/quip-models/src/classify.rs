//! Which model failures are transient, decided where each failure is observed.
//!
//! A transient cause only says that repeating the same request may succeed.
//! Invalid requests, authentication, quota and billing exhaustion, capacity
//! errors (which have their own compaction path), protocol and limit
//! violations, cancellation, and length truncation are never transient. The
//! retry wording follows Pi 1.8's `RETRYABLE_PROVIDER_ERROR_PATTERN` and
//! `NON_RETRYABLE_PROVIDER_LIMIT_ERROR_PATTERN`, matched as lowercase substrings
//! of the redacted, bounded diagnostic.

use crate::{ErrorKind, ProviderProtocol};
use quip_types::TransientCause;
use serde_json::Value;

/// The longest `Retry-After` delay honored, in milliseconds.
pub const MAX_RETRY_AFTER_MS: u64 = 600_000;

/// Memory admission failures take the capacity path.
const MEMORY: &[&str] = &[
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
];

/// Context overflows take the capacity path. `exceed_context_size` is
/// llama.cpp's `exceed_context_size_error` type.
const CONTEXT: &[&str] = &[
    "context_length_exceeded",
    "maximum context",
    "context window",
    "context length",
    "context overflow",
    "prompt too long",
    "exceed_context_size",
];

/// Quota, budget, and billing exhaustion: retrying cannot help.
const QUOTA: &[&str] = &[
    "insufficient_quota",
    "quota exceeded",
    "quota_exceeded",
    "out of budget",
    "billing",
    "usage limit",
    "usage_limit",
    "usagelimit",
    "available balance",
];

/// The engine is loading the model: oMLX's `ModelLoadingError` default text and
/// llama.cpp's 503 `unavailable_error` ("Loading model"). oMLX 409s for a cached
/// load failure ("is unavailable"), a deliberate unload ("being unloaded"), or
/// an unload of a model in use ("is busy") are not transient.
const ENGINE_LOADING: &[&str] = &[
    "is already being loaded",
    "unavailable_error",
    "loading model",
];

/// Generic server-error words. Enough for a status-less body, but a llama.cpp
/// 500 also needs [`TRANSIENT`] wording: llama.cpp reports any handler
/// exception, such as a template or parse failure, as a 500 `server_error`.
const SERVER: &[&str] = &[
    "server_error",
    "server error",
    "internal_error",
    "internal error",
    "bad gateway",
    "bad_gateway",
    "gateway timeout",
    "gateway_timeout",
];

/// Wording that names a transient condition, anchored as Pi anchors it.
const TRANSIENT: &[&str] = &[
    "overloaded",
    "server_busy",
    "servers are currently busy",
    "currently experiencing high demand",
    "model is at capacity",
    "admission ceiling",
    "rate limit",
    "rate_limit",
    "ratelimit",
    "too many requests",
    "rate increased too quickly",
    "temporarily unavailable",
    "temporarily_unavailable",
    "service unavailable",
    "service_unavailable",
    "service is unavailable",
    "provider returned error",
    "provider returned an error",
    "unable to forward upstream",
    "upstream connect",
    "upstream request failed",
    "upstream_request_failed",
    "upstream_stream_read_error",
    "upstream sse stream failed",
    "stream was interrupted",
    "http2 stream failed",
    "http/2 stream failed",
    "network error",
    "network_error",
    "connection error",
    "connection_error",
    "connection refused",
    "connection lost",
    "connection closed",
    "connection reset",
    "other side closed",
    "reset before headers",
    "socket hang up",
    "econnreset",
    "econnrefused",
    "econnaborted",
    "etimedout",
    "timed out",
    "timeout",
    "ended without",
    "stream ended before",
    "ended the response before it was complete",
    "stopped before completing the response",
    "returned an empty response",
    "stream disconnected before completion",
    "you can retry your request",
    "try your request again",
    "please retry your request",
    "repeat the request later",
    "resource exhausted",
    "resource_exhausted",
    "resourceexhausted",
];

/// Statuses whose failures are retried unless their body says otherwise.
const RETRYABLE_STATUSES: &[u16] = &[500, 502, 503, 504, 520, 524, 525, 529];

/// The fields of a backend error body, from `{"error": {...}}`, a bare error
/// object, a bare error string, or plain text.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ErrorBody {
    pub code: String,
    pub error_type: String,
    pub message: String,
    /// llama.cpp's integer `code`, which repeats its HTTP status.
    pub status: Option<u16>,
}

impl ErrorBody {
    pub(crate) fn parse(bytes: &[u8]) -> Self {
        let value = serde_json::from_slice::<Value>(bytes).ok();
        let object = value
            .as_ref()
            .and_then(|value| value.get("error"))
            .or(value.as_ref());
        let field = |name: &str| {
            object
                .and_then(|error| error.get(name))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        let numeric = object
            .and_then(|error| error.get("code"))
            .and_then(Value::as_u64);
        let message = object
            .and_then(|error| {
                error
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| error.as_str())
            })
            .map(str::to_owned)
            .unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned());
        Self {
            code: numeric.map_or_else(|| field("code"), |code| code.to_string()),
            error_type: field("type"),
            message,
            status: numeric
                .filter(|code| (100..600).contains(code))
                .map(|code| code as u16),
        }
    }
}

/// Classify a backend error. `status` is the HTTP status when a response
/// carried one; otherwise the body's integer code stands in for it.
/// `message` is the redacted, bounded message that the error will show.
pub(crate) fn backend(
    status: Option<u16>,
    body: &ErrorBody,
    message: &str,
    protocol: ProviderProtocol,
) -> (ErrorKind, Option<TransientCause>) {
    let status = status.or(body.status);
    let text = format!("{} {} {message}", body.code, body.error_type).to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| text.contains(word));
    if matches!(status, Some(401 | 403)) {
        return (ErrorKind::Authentication, None);
    }
    if has(MEMORY) {
        return (ErrorKind::MemoryAdmission, None);
    }
    if has(CONTEXT) {
        return (ErrorKind::ContextOverflow, None);
    }
    let quota = has(QUOTA);
    match status {
        Some(429) if quota => (ErrorKind::RateLimited, None),
        Some(429) => (ErrorKind::RateLimited, Some(TransientCause::RateLimited)),
        Some(409) if !quota && text.contains("is already being loaded") => {
            (ErrorKind::Backend, Some(TransientCause::EngineBusy))
        }
        Some(400..=499) => (ErrorKind::InvalidRequest, None),
        _ if quota => (ErrorKind::Backend, None),
        Some(503) | None if has(ENGINE_LOADING) => {
            (ErrorKind::Backend, Some(TransientCause::EngineBusy))
        }
        Some(500) if protocol == ProviderProtocol::LlamaCpp => (
            ErrorKind::Backend,
            has(TRANSIENT).then_some(TransientCause::ServerError),
        ),
        Some(status) if RETRYABLE_STATUSES.contains(&status) => {
            (ErrorKind::Backend, Some(TransientCause::ServerError))
        }
        Some(_) => (ErrorKind::Backend, None),
        None => (
            ErrorKind::Backend,
            (has(SERVER) || has(TRANSIENT) || body.error_type == "api_error")
                .then_some(TransientCause::ServerError),
        ),
    }
}

/// A `Retry-After` delay in delta-seconds, capped at [`MAX_RETRY_AFTER_MS`].
/// HTTP dates and malformed values are ignored.
pub(crate) fn retry_after_ms(value: &str) -> Option<u64> {
    let value = value.trim();
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(
        value
            .parse::<u64>()
            .unwrap_or(u64::MAX)
            .saturating_mul(1000)
            .min(MAX_RETRY_AFTER_MS),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ErrorKind::*;
    use TransientCause as Cause;

    fn classify(
        status: Option<u16>,
        body: &str,
        protocol: ProviderProtocol,
    ) -> (ErrorKind, Option<TransientCause>) {
        let parsed = ErrorBody::parse(body.as_bytes());
        backend(status, &parsed, &parsed.message, protocol)
    }

    fn omlx(status: Option<u16>, body: &str) -> (ErrorKind, Option<TransientCause>) {
        classify(status, body, ProviderProtocol::OpenAi)
    }

    fn llama(status: Option<u16>, body: &str) -> (ErrorKind, Option<TransientCause>) {
        classify(status, body, ProviderProtocol::LlamaCpp)
    }

    fn message(text: &str) -> String {
        serde_json::json!({"error": {"message": text}}).to_string()
    }

    #[test]
    fn http_statuses_follow_the_table() {
        let plain = message("upstream said no");
        for (status, expected) in [
            (401, (Authentication, None)),
            (403, (Authentication, None)),
            (400, (InvalidRequest, None)),
            (404, (InvalidRequest, None)),
            (429, (RateLimited, Some(Cause::RateLimited))),
            (500, (Backend, Some(Cause::ServerError))),
            (502, (Backend, Some(Cause::ServerError))),
            (503, (Backend, Some(Cause::ServerError))),
            (504, (Backend, Some(Cause::ServerError))),
            (520, (Backend, Some(Cause::ServerError))),
            (524, (Backend, Some(Cause::ServerError))),
            (525, (Backend, Some(Cause::ServerError))),
            (529, (Backend, Some(Cause::ServerError))),
            (501, (Backend, None)),
            (505, (Backend, None)),
            (507, (Backend, None)),
        ] {
            assert_eq!(omlx(Some(status), &plain), expected, "{status}");
        }
        // Authentication wins over every body.
        assert_eq!(
            omlx(Some(401), &message("server overloaded")),
            (Authentication, None)
        );
    }

    #[test]
    fn capacity_and_quota_wording_are_never_transient() {
        assert_eq!(
            omlx(
                Some(507),
                &message("Model 'qwen' does not fit under the memory ceiling")
            ),
            (MemoryAdmission, None)
        );
        assert_eq!(
            omlx(
                Some(500),
                r#"{"error":{"code":"prefill_memory_aborted","message":"retry later"}}"#
            ),
            (MemoryAdmission, None)
        );
        assert_eq!(
            omlx(
                Some(400),
                &message("This model's maximum context length is 8192")
            ),
            (ContextOverflow, None)
        );
        for quota in [
            r#"{"error":{"code":"insufficient_quota","message":"You exceeded your current quota"}}"#,
            r#"{"error":{"message":"Monthly usage limit reached"}}"#,
            r#"{"error":{"type":"billing","message":"Payment required"}}"#,
            r#"{"error":{"message":"quota exceeded; out of budget"}}"#,
            r#"{"error":{"code":"usage_limit_reached","message":"try again later"}}"#,
        ] {
            assert_eq!(omlx(Some(429), quota), (RateLimited, None), "{quota}");
            assert_eq!(omlx(Some(503), quota), (Backend, None), "{quota}");
            assert_eq!(omlx(None, quota), (Backend, None), "{quota}");
        }
    }

    #[test]
    fn only_a_model_that_is_being_loaded_is_a_transient_omlx_409() {
        // oMLX ModelLoadingError: retried, and no longer an invalid request.
        assert_eq!(
            omlx(
                Some(409),
                r#"{"detail":"Model 'qwen' is already being loaded"}"#
            ),
            (Backend, Some(Cause::EngineBusy))
        );
        assert_eq!(
            omlx(Some(409), &message("Model 'qwen' is already being loaded")),
            (Backend, Some(Cause::EngineBusy))
        );
        // A cached load failure, a deliberate unload, a busy model, or a failed
        // load stays a non-transient invalid request (critique C3).
        for permanent in [
            "Model 'qwen' is unavailable",
            "Model 'qwen' failed to load: missing weights. Reload models after fixing the files to retry.",
            "Request aborted because this model is being unloaded.",
            "Model 'qwen' is busy; cannot unload until active requests finish or are aborted",
            "Model still loading: qwen",
        ] {
            assert_eq!(
                omlx(Some(409), &message(permanent)),
                (InvalidRequest, None),
                "{permanent}"
            );
        }
    }

    #[test]
    fn llama_cpp_integer_codes_stand_in_for_a_missing_status() {
        let loading =
            r#"{"error":{"code":503,"message":"Loading model","type":"unavailable_error"}}"#;
        assert_eq!(llama(None, loading), (Backend, Some(Cause::EngineBusy)));
        assert_eq!(
            llama(Some(503), loading),
            (Backend, Some(Cause::EngineBusy))
        );
        assert_eq!(
            llama(
                None,
                r#"{"error":{"code":503,"message":"no slot available","type":"unavailable_error"}}"#
            ),
            (Backend, Some(Cause::EngineBusy))
        );
        assert_eq!(
            llama(
                None,
                r#"{"error":{"code":400,"message":"request (9000 tokens) exceeds the available context size (8192 tokens)","type":"exceed_context_size_error"}}"#
            ),
            (ContextOverflow, None)
        );
        assert_eq!(
            llama(
                None,
                r#"{"error":{"code":401,"message":"Invalid API Key","type":"authentication_error"}}"#
            ),
            (Authentication, None)
        );
        assert_eq!(
            llama(
                None,
                r#"{"error":{"code":501,"message":"tokenizer endpoint is not supported","type":"not_supported_error"}}"#
            ),
            (Backend, None)
        );
        let parsed = ErrorBody::parse(loading.as_bytes());
        assert_eq!(parsed.status, Some(503));
        assert_eq!(parsed.code, "503");
        assert_eq!(parsed.error_type, "unavailable_error");
        assert_eq!(parsed.message, "Loading model");
    }

    #[test]
    fn a_llama_cpp_500_needs_transient_wording() {
        // Any handler exception is a llama.cpp 500, so the status alone would
        // repeat a deterministic failure (critique C12).
        for deterministic in [
            r#"{"error":{"code":500,"message":"Failed to parse tool call arguments as JSON","type":"server_error"}}"#,
            r#"{"error":{"code":500,"message":"tool call id must not be null","type":"server_error"}}"#,
        ] {
            assert_eq!(llama(None, deterministic), (Backend, None));
            assert_eq!(llama(Some(500), deterministic), (Backend, None));
            // The same body from an OpenAI-compatible server is a retryable 500.
            assert_eq!(
                omlx(Some(500), deterministic),
                (Backend, Some(Cause::ServerError))
            );
        }
        assert_eq!(
            llama(
                Some(500),
                r#"{"error":{"code":500,"message":"upstream request failed: connection reset by peer","type":"server_error"}}"#
            ),
            (Backend, Some(Cause::ServerError))
        );
        // Other llama.cpp 5xx statuses keep the status rule.
        assert_eq!(
            llama(Some(502), &message("bad gateway")),
            (Backend, Some(Cause::ServerError))
        );
    }

    #[test]
    fn status_less_bodies_use_pi_anchored_wording() {
        for transient in [
            r#"{"error":{"message":"generation failed","type":"server_error"}}"#,
            r#"{"type":"server_error"}"#,
            r#"{"error":{"message":"Internal Server Error"}}"#,
            r#"{"error":{"message":"The server is overloaded"}}"#,
            r#"{"error":{"message":"Service Unavailable"}}"#,
            r#"{"error":{"message":"The provider is temporarily unavailable. Retry shortly."}}"#,
            r#"{"error":{"message":"upstream connect error or disconnect/reset before headers"}}"#,
            r#"{"error":{"message":"Upstream request failed"}}"#,
            r#"{"error":{"message":"Connection reset by peer"}}"#,
            r#"{"error":{"message":"Connection closed."}}"#,
            r#"{"error":{"message":"request timed out"}}"#,
            r#"{"error":{"message":"The stream was interrupted"}}"#,
            r#"{"error":{"message":"An error occurred. You can retry your request."}}"#,
            r#"{"error":{"message":"Unable to process request. Repeat the request later."}}"#,
            r#"{"error":{"message":"ResourceExhausted: slow down"}}"#,
            r#"{"error":{"message":"Rate limit reached for requests"}}"#,
            r#"{"error":{"message":"Too Many Requests"}}"#,
            r#"{"error":{"type":"api_error","message":"Unable to complete this request right now."}}"#,
        ] {
            assert_eq!(
                omlx(None, transient),
                (Backend, Some(Cause::ServerError)),
                "{transient}"
            );
        }
        assert_eq!(
            omlx(
                None,
                r#"{"error":{"message":"Model 'qwen' is already being loaded"}}"#
            ),
            (Backend, Some(Cause::EngineBusy))
        );
        // Bare "upstream" or "try again" no longer qualify (critique C12).
        for permanent in [
            r#"{"error":{"message":"upstream rejected the tool schema"}}"#,
            r#"{"error":{"message":"invalid grammar, try again with a valid schema"}}"#,
            r#"{"error":{"message":"the provider is unavailable for this model"}}"#,
            r#"{"error":{"message":"unknown failure"}}"#,
            "not even JSON",
            "",
        ] {
            assert_eq!(omlx(None, permanent), (Backend, None), "{permanent:?}");
        }
    }

    #[test]
    fn bodies_parse_from_every_supported_shape() {
        assert_eq!(
            ErrorBody::parse(br#"{"error":"plain string"}"#),
            ErrorBody {
                message: "plain string".into(),
                ..ErrorBody::default()
            }
        );
        assert_eq!(
            ErrorBody::parse(br#"{"code":"rate_limit_exceeded","message":"slow"}"#),
            ErrorBody {
                code: "rate_limit_exceeded".into(),
                message: "slow".into(),
                ..ErrorBody::default()
            }
        );
        assert_eq!(
            ErrorBody::parse(br#"{"error":{"code":99999,"message":"odd"}}"#),
            ErrorBody {
                code: "99999".into(),
                message: "odd".into(),
                ..ErrorBody::default()
            }
        );
        assert_eq!(ErrorBody::parse(b"not json").message, "not json");
    }

    #[test]
    fn retry_after_accepts_delta_seconds_and_caps_them() {
        assert_eq!(retry_after_ms("1"), Some(1_000));
        assert_eq!(retry_after_ms(" 2 "), Some(2_000));
        assert_eq!(retry_after_ms("0"), Some(0));
        assert_eq!(retry_after_ms("600"), Some(MAX_RETRY_AFTER_MS));
        assert_eq!(retry_after_ms("999999999"), Some(MAX_RETRY_AFTER_MS));
        assert_eq!(
            retry_after_ms("99999999999999999999999999"),
            Some(MAX_RETRY_AFTER_MS)
        );
        for ignored in [
            "Wed, 21 Oct 2026 07:28:00 GMT",
            "-1",
            "+1",
            "1.5",
            "",
            "soon",
        ] {
            assert_eq!(retry_after_ms(ignored), None, "{ignored:?}");
        }
    }
}
