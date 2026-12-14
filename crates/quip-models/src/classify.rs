//! Which model failures are transient, decided where each failure is observed.
//!
//! A transient cause only says that repeating the same request may succeed.
//! Invalid requests, authentication, quota and billing exhaustion, capacity
//! errors (which have their own compaction path), protocol and limit
//! violations, cancellation, and length truncation are never transient. The
//! retry wording follows the upstream 1.8 `RETRYABLE_PROVIDER_ERROR_PATTERN` and
//! `NON_RETRYABLE_PROVIDER_LIMIT_ERROR_PATTERN`. It is matched in the
//! lowercase diagnostic body with `-`, `_` and whitespace removed from both
//! sides, which stands in for the upstream separator-tolerant `.?`. Status numbers and
//! socket error codes match only as whole tokens. The body is
//! unredacted, at most 64 KiB, and never shown.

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
/// llama.cpp's `exceed_context_size_error` type, and its server's messages
/// say "request (N tokens) exceeds the available context size (M tokens)"
/// and "input (N tokens) is larger than the max context size".
const CONTEXT: &[&str] = &[
    "context_length_exceeded",
    "maximum context",
    "context window",
    "context length",
    "context overflow",
    "prompt too long",
    "exceed_context_size",
    "available context size",
    "max context size",
];

/// Quota, budget, and billing exhaustion: retrying cannot help. "usage limit"
/// also covers the upstream `GoUsageLimitError`, `FreeUsageLimitError`, and the Sign in
/// with ChatGPT `*_usage_limit_exceeded` codes.
const QUOTA: &[&str] = &[
    "insufficient quota",
    "quota exceeded",
    "out of budget",
    "billing",
    "usage limit",
    "available balance",
];

/// Zhipu's plan usage limit, sent as a 429 with code 1308.
const ZHIPU_USAGE_LIMIT: &str = "1308";

/// Generic server-error words. Enough for a status-less body, but a llama.cpp
/// 500 also needs [`TRANSIENT`] wording: llama.cpp reports any handler
/// exception, such as a template or parse failure, as a 500 `server_error`.
const SERVER: &[&str] = &[
    "server error",
    "internal error",
    "bad gateway",
    "gateway timeout",
];

/// Wording that names a transient condition, anchored as upstream anchors it. The upstream
/// bare `terminated` is not adopted, nor `retry delay`, which names the upstream
/// provider-level retry. "temporarily unavailable", "connection reset" and
/// "stream ended before" are a little broader than the upstream forms.
const TRANSIENT: &[&str] = &[
    "overloaded",
    "server busy",
    "servers are currently busy",
    "currently experiencing high demand",
    "model is at capacity",
    "admission ceiling",
    "rate limit",
    "too many requests",
    "rate increased too quickly",
    "temporarily unavailable",
    "service unavailable",
    "service is unavailable",
    "provider returned error",
    "provider returned an error",
    "exceeded request buffer limit while retrying upstream",
    "unable to forward upstream",
    "upstream connect",
    "upstream request failed",
    "upstream stream read error",
    "upstream sse stream failed",
    "stream was interrupted",
    "http2 stream failed",
    "http/2 stream failed",
    "network error",
    "connection error",
    "connection refused",
    "connection lost",
    "connection closed",
    "connection reset",
    "connection to the provider was reset",
    "other side closed",
    "fetch failed",
    "getaddrinfo",
    "enotfound",
    "eai_again",
    "reset before headers",
    "socket hang up",
    "socket connection was closed",
    "timed out",
    "timeout",
    "websocket closed",
    "websocket error",
    "websocket connection limit reached",
    "ended without",
    "stream ended before",
    "http2 request did not get a response",
    "provider finish_reason: error",
    "provider stopped with: error",
    "provider stopped with: malformed_response",
    "returned an empty response",
    "stopped before completing the response",
    "stream disconnected before completion",
    "cut short after the reply had begun",
    "ended the response before it was complete",
    "reported a failure while generating the response",
    "pending stream has been canceled",
    "you can retry your request",
    "try your request again",
    "please retry your request",
    "repeat the request later",
    "resource exhausted",
    "subscription_sharing_usage_unavailable",
    "subscription_sharing_user_unavailable",
];

/// Node socket error codes, matched as whole tokens.
const SOCKET_CODES: &[&str] = &[
    "econnreset",
    "econnaborted",
    "econnrefused",
    "etimedout",
    "epipe",
];

/// Statuses whose failures are retried unless their body says otherwise.
const RETRYABLE_STATUSES: &[u16] = &[500, 502, 503, 504, 520, 524, 525, 529];

/// Status numbers that a status-less body's wording may name, as upstream lists them.
const STATUS_TOKENS: &[&str] = &["429", "500", "502", "503", "504", "520", "524", "525"];

/// The fields of a backend error body, from `{"error": {...}}`, a bare error
/// object, a bare error string, or plain text.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ErrorBody {
    pub code: String,
    pub error_type: String,
    pub message: String,
    /// A numeric `code` from 400 to 599, which repeats the HTTP status:
    /// llama.cpp's integer, or a gateway's string. Lower codes say nothing
    /// about a failure.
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
        let code = object
            .and_then(|error| error.get("code"))
            .and_then(Value::as_u64)
            .map_or_else(|| field("code"), |code| code.to_string());
        let message = object
            .and_then(|error| {
                error
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| error.as_str())
            })
            .map(str::to_owned)
            .unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned());
        let status = code
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|code| (400..600).contains(code));
        Self {
            code,
            error_type: field("type"),
            message,
            status,
        }
    }
}

/// Classify a backend error. `status` is the HTTP status when a response
/// carried one; otherwise a body code from 400 to 599 stands in for it. The
/// body is the unredacted diagnostic, at most 64 KiB: it is matched, never
/// shown.
pub(crate) fn backend(
    status: Option<u16>,
    body: &ErrorBody,
    protocol: ProviderProtocol,
) -> (ErrorKind, Option<TransientCause>) {
    let status = status.or(body.status);
    let text = format!("{} {} {}", body.code, body.error_type, body.message).to_ascii_lowercase();
    let squashed = squash(&text);
    let exact = |words: &[&str]| words.iter().any(|word| text.contains(word));
    let has = |words: &[&str]| words.iter().any(|word| squashed.contains(&squash(word)));
    if matches!(status, Some(401 | 403)) {
        return (ErrorKind::Authentication, None);
    }
    // The shared pool can run out even though this request is within
    // its own window. A fixed slot overflow has a different, typed 400.
    if protocol == ProviderProtocol::LlamaCpp
        && status == Some(500)
        && body
            .message
            .trim()
            .eq_ignore_ascii_case("Context size has been exceeded.")
    {
        return (ErrorKind::PoolExhausted, None);
    }
    // oMLX answers 507 when the model cannot load, or stay loaded, in the
    // memory free now: other processes hold it, as a build does. That
    // passes, and a shorter prompt would not help, so it is waited for. A
    // prompt the memory guard refuses comes with another status and takes
    // the capacity path.
    if status == Some(507) && text.contains("memory") {
        return (ErrorKind::MemoryAdmission, Some(TransientCause::Memory));
    }
    if exact(MEMORY) {
        return (ErrorKind::MemoryAdmission, None);
    }
    if exact(CONTEXT) {
        return (ErrorKind::ContextOverflow, None);
    }
    let quota =
        has(QUOTA) || json_code(&squashed, ZHIPU_USAGE_LIMIT) || body.code == ZHIPU_USAGE_LIMIT;
    // oMLX's `ModelLoadingError` default text and llama.cpp's 503
    // `unavailable_error` ("Loading model"). Other load wording, such as
    // llama.cpp's "error loading model: ...", is a lasting failure.
    let loading = text.contains("is already being loaded")
        || body.error_type.eq_ignore_ascii_case("unavailable_error")
        || body.message.trim().eq_ignore_ascii_case("loading model");
    let transient = has(TRANSIENT)
        || SOCKET_CODES.iter().any(|code| token(&text, code, true))
        || body
            .message
            .trim_start()
            .to_ascii_lowercase()
            .starts_with("throttling error:")
        || request_failed(&text);
    match status {
        Some(429) if quota => (ErrorKind::RateLimited, None),
        Some(429) => (ErrorKind::RateLimited, Some(TransientCause::RateLimited)),
        Some(409) if !quota && text.contains("is already being loaded") => {
            (ErrorKind::Backend, Some(TransientCause::EngineBusy))
        }
        // The server gave up waiting for the request.
        Some(408) if !quota => (ErrorKind::Backend, Some(TransientCause::Timeout)),
        Some(400..=499) => (ErrorKind::InvalidRequest, None),
        _ if quota => (ErrorKind::Backend, None),
        Some(503) | None if loading => (ErrorKind::Backend, Some(TransientCause::EngineBusy)),
        Some(500) if protocol == ProviderProtocol::LlamaCpp => (
            ErrorKind::Backend,
            transient.then_some(TransientCause::ServerError),
        ),
        Some(status) if RETRYABLE_STATUSES.contains(&status) => {
            (ErrorKind::Backend, Some(TransientCause::ServerError))
        }
        Some(_) => (ErrorKind::Backend, None),
        None => (
            ErrorKind::Backend,
            (transient
                || has(SERVER)
                || body.error_type == "api_error"
                || squashed.contains("\"type\":\"apierror\"")
                || STATUS_TOKENS
                    .iter()
                    .any(|status| token(&text, status, false)))
            .then_some(TransientCause::ServerError),
        ),
    }
}

/// Lowercase text without `-`, `_` or whitespace.
fn squash(text: &str) -> String {
    text.chars()
        .filter(|c| !matches!(c, '-' | '_') && !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Whether `text` holds `word` with no ASCII letter or digit on either side,
/// nor an underscore when `underscore` is set.
fn token(text: &str, word: &str, underscore: bool) -> bool {
    let bytes = text.as_bytes();
    let joins = |byte: u8| byte.is_ascii_alphanumeric() || (underscore && byte == b'_');
    text.match_indices(word).any(|(start, _)| {
        let end = start + word.len();
        (start == 0 || !joins(bytes[start - 1])) && (end == bytes.len() || !joins(bytes[end]))
    })
}

/// The upstream `"code"\s*:\s*"?<code>(?![0-9])`, on squashed text.
fn json_code(squashed: &str, code: &str) -> bool {
    ["\"code\":", "\"code\":\""].iter().any(|prefix| {
        let needle = format!("{prefix}{code}");
        squashed.match_indices(&needle).any(|(start, _)| {
            !squashed[start + needle.len()..].starts_with(|c: char| c.is_ascii_digit())
        })
    })
}

/// Node's fetch failure, the upstream `request to \S+ failed, reason:`.
fn request_failed(text: &str) -> bool {
    text.match_indices("request to ").any(|(start, prefix)| {
        let rest = &text[start + prefix.len()..];
        let target = rest.find(char::is_whitespace).unwrap_or(rest.len());
        target > 0 && rest[target..].starts_with(" failed, reason:")
    })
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
        backend(status, &ErrorBody::parse(body.as_bytes()), protocol)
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
            (408, (Backend, Some(Cause::Timeout))),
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
    fn only_llama_pool_exhaustion_has_a_distinct_capacity_failure() {
        let exhausted = message("Context size has been exceeded.");
        assert_eq!(llama(Some(500), &exhausted), (PoolExhausted, None));
        assert_eq!(
            omlx(Some(500), &exhausted),
            (Backend, Some(Cause::ServerError))
        );
        assert_eq!(llama(Some(400), &exhausted), (InvalidRequest, None));
        assert_eq!(
            omlx(
                Some(507),
                &message(
                    "Request aborted before scheduling because process memory pressure requested this model to unload. Retry with a shorter context or after memory pressure drops."
                )
            ),
            (MemoryAdmission, Some(Cause::Memory))
        );
    }

    #[test]
    fn capacity_and_quota_wording_are_never_transient() {
        // Except oMLX's 507: the model does not fit in the memory free now,
        // which waiting can change and compaction cannot.
        assert_eq!(
            omlx(
                Some(507),
                &message("Model 'qwen' does not fit under the memory ceiling")
            ),
            (MemoryAdmission, Some(Cause::Memory))
        );
        assert_eq!(
            omlx(
                Some(507),
                &message("Model 'qwen' ran out of GPU memory while loading")
            ),
            (MemoryAdmission, Some(Cause::Memory))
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
    fn status_less_bodies_use_upstream_anchored_wording() {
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
        // A gateway's string code stands in for a status like llama.cpp's
        // integer, but only from 400 to 599.
        for (body, status) in [
            (r#"{"error":{"code":"503","message":"busy"}}"#, Some(503)),
            (r#"{"error":{"code":" 429 ","message":"slow"}}"#, Some(429)),
            (r#"{"error":{"code":200,"message":"overloaded"}}"#, None),
            (r#"{"error":{"code":"399","message":"odd"}}"#, None),
            (r#"{"error":{"code":"600","message":"odd"}}"#, None),
            (r#"{"error":{"code":"5o3","message":"odd"}}"#, None),
        ] {
            assert_eq!(ErrorBody::parse(body.as_bytes()).status, status, "{body}");
        }
    }

    #[test]
    fn status_less_wording_matches_upstream_separators_tokens_and_phrases() {
        for transient in [
            // A string code is a status, and a low code says nothing.
            r#"{"error":{"code":"503","message":"busy"}}"#,
            r#"{"error":{"code":"502"}}"#,
            r#"{"error":{"code":200,"message":"The server is overloaded"}}"#,
            r#"{"error":{"code":"204","message":"Service Unavailable"}}"#,
            // The upstream status tokens.
            r#"{"error":{"message":"upstream returned HTTP 503"}}"#,
            r#"{"error":{"message":"gateway error (status=429)"}}"#,
            r#"{"error":{"code":"upstream_525","message":"handshake"}}"#,
            // The upstream `.?` separators.
            r#"{"error":{"message":"Request was rate-limited"}}"#,
            r#"{"error":{"message":"ServiceUnavailable"}}"#,
            r#"{"error":{"message":"Internal-Error while sampling"}}"#,
            r#"{"error":{"message":"operation time-out"}}"#,
            r#"{"error":{"message":"upstream_request_failed"}}"#,
            // The upstream phrases.
            r#"{"error":{"message":"The connection to the provider was reset."}}"#,
            r#"{"error":{"message":"The provider reported a failure while generating the response."}}"#,
            r#"{"error":{"message":"TypeError: fetch failed"}}"#,
            r#"{"error":{"message":"The socket connection was closed unexpectedly."}}"#,
            r#"{"error":{"message":"getaddrinfo ENOTFOUND api.example"}}"#,
            r#"{"error":{"message":"Responses websocket connection limit reached"}}"#,
            r#"{"error":{"message":"Claude Code's stream from Anthropic was cut short after the reply had begun"}}"#,
            r#"{"error":{"message":"Exceeded request buffer limit while retrying upstream"}}"#,
            r#"{"error":{"message":"Provider stopped with: malformed_response"}}"#,
            r#"{"error":{"message":"subscription_sharing_usage_unavailable"}}"#,
            r#"{"error":{"message":"request to https://api.example/v1/chat failed, reason: "}}"#,
            r#"{"error":{"message":"Throttling error: Too many tokens, please wait."}}"#,
            r#"{"error":{"message":"relay failed: {"type": "api_error", "message": "x"}"}}"#,
            // Socket codes as whole tokens.
            r#"{"error":{"message":"write EPIPE"}}"#,
            r#"{"error":{"message":"read ECONNRESET"}}"#,
            r#"{"error":{"message":"connect ETIMEDOUT 10.0.0.1:443"}}"#,
        ] {
            assert_eq!(
                omlx(None, transient),
                (Backend, Some(Cause::ServerError)),
                "{transient}"
            );
        }
        for permanent in [
            // A status number inside a longer number or word is not a token.
            r#"{"error":{"message":"request id 15030 rejected"}}"#,
            r#"{"error":{"message":"error code e503x"}}"#,
            r#"{"error":{"message":"tool recipe pipeline rejected"}}"#,
            r#"{"error":{"message":"invalid parameter econnreset_handler"}}"#,
            // Another load failure is lasting, not a model that is loading.
            r#"{"error":{"message":"error loading model: missing tensor 'blk.0.attn_q'"}}"#,
            r#"{"error":{"message":"request to the tool failed"}}"#,
            r#"{"error":{"message":"The process terminated"}}"#,
        ] {
            assert_eq!(omlx(None, permanent), (Backend, None), "{permanent}");
        }
        let load_failure = message("error loading model: missing tensor 'blk.0.attn_q'");
        assert_eq!(
            omlx(Some(503), &load_failure),
            (Backend, Some(Cause::ServerError))
        );
        assert_eq!(llama(None, &load_failure), (Backend, None));
        assert_eq!(llama(Some(500), &load_failure), (Backend, None));
        // A 4xx status decides, apart from 408, even with transient wording.
        assert_eq!(
            omlx(Some(400), &message("upstream returned HTTP 503")),
            (InvalidRequest, None)
        );
        assert_eq!(
            omlx(Some(408), &message("Request Timeout")),
            (Backend, Some(Cause::Timeout))
        );
        assert_eq!(
            omlx(Some(408), &message("Monthly usage limit reached")),
            (InvalidRequest, None)
        );
    }

    #[test]
    fn upstream_limit_wording_is_never_transient() {
        for body in [
            r#"{"error":{"code":1308,"message":"plan limit reached"}}"#,
            r#"{"error":{"code":"1308","message":"plan limit reached"}}"#,
            r#"{"error":{"message":"upstream said {"code": "1308", "msg": "plan limit"}"}}"#,
            r#"{"error":{"type":"GoUsageLimitError","message":"Rate limit"}}"#,
            r#"{"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"Rate limit"}}"#,
            r#"{"error":{"message":"Insufficient-Quota: rate limit"}}"#,
        ] {
            assert_eq!(omlx(Some(429), body), (RateLimited, None), "{body}");
            assert_eq!(omlx(None, body), (Backend, None), "{body}");
        }
        // A longer code is not Zhipu's.
        assert_eq!(
            omlx(
                Some(429),
                r#"{"error":{"message":"upstream said {"code":13080}"}}"#
            ),
            (RateLimited, Some(Cause::RateLimited))
        );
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
