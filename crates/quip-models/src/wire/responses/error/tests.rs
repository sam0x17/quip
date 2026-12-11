use super::*;
use serde_json::json;

const SECRET: &str = "QUIP-UNIT-SECRET-0123456789";

fn body(kind: Option<&str>, code: Option<&str>, message: &str) -> Vec<u8> {
    json!({"error": {"type": kind, "code": code, "message": message, "param": null}})
        .to_string()
        .into_bytes()
}

fn classify(status: u16, body: &[u8], signals: &ResponseSignals) -> ModelError {
    let scrub = |text: &str| quip_external_config::scrub::scrub(text, &[SECRET]);
    ApiError::parse(status, body).model_error(
        signals,
        &ErrorContext {
            model: "gpt-5.5",
            host: "gateway.example.com",
            credential: Some("the Bearer token from OPENAI_API_KEY"),
            scrub: &scrub,
        },
    )
}

fn plain(status: u16, code: &str, message: &str) -> ModelError {
    classify(
        status,
        &body(Some("invalid_request_error"), Some(code), message),
        &ResponseSignals::default(),
    )
}

fn failed(code: &str, message: &str) -> ModelError {
    let event = json!({"type": "response.failed",
                       "response": {"status": "failed", "error": {"code": code, "message": message}}});
    ApiError::from_failed(event.as_object().unwrap()).stream_error(
        false,
        &ProviderScrub::new(|text| text.replace(SECRET, "[redacted]")),
    )
}

#[test]
fn overload_is_transient_from_a_503_or_a_failed_response() {
    for error in [
        plain(503, "server_is_overloaded", "Overloaded"),
        plain(503, "policy_capacity_unavailable", ""),
        failed("server_is_overloaded", "busy"),
        failed("policy_capacity_unavailable", "busy"),
    ] {
        assert_eq!(
            (error.kind, error.transient, error.message.as_str()),
            (
                ErrorKind::Backend,
                Some(TransientCause::Overloaded),
                "Codex servers are overloaded"
            )
        );
    }
    let http = plain(503, "server_is_overloaded", "Overloaded");
    assert_eq!(http.status, Some(503));
    assert_eq!(http.provider_code.as_deref(), Some("server_is_overloaded"));
    assert_eq!(failed("server_is_overloaded", "").status, None);
}

#[test]
fn a_rate_limit_reads_its_delay_from_the_header_or_the_message() {
    let message = "Rate limit reached for gpt-5.5 in organization org-AAA on tokens per min \
                   (TPM): Limit 30000, Used 22999, Requested 12528. Please try again in \
                   11.054s. Visit https://platform.openai.com/account/rate-limits to learn more.";
    let streamed = failed("rate_limit_exceeded", message);
    assert_eq!(
        (streamed.kind, streamed.transient, streamed.retry_after_ms),
        (
            ErrorKind::RateLimited,
            Some(TransientCause::RateLimited),
            Some(11_054)
        )
    );
    assert_eq!(streamed.message, "Codex rate limit");
    let slow = failed("slow_down", "Please try again in 1.5s.");
    assert_eq!(slow.retry_after_ms, Some(1_500));
    let header = classify(
        429,
        &body(
            Some("requests"),
            Some("rate_limit_exceeded"),
            "try again in 20ms",
        ),
        &ResponseSignals {
            retry_after_ms: Some(4_000),
            ..ResponseSignals::default()
        },
    );
    assert_eq!(header.retry_after_ms, Some(4_000));
    let bare = classify(429, b"slow down", &ResponseSignals::default());
    assert_eq!(
        (bare.kind, bare.retry_after_ms),
        (ErrorKind::RateLimited, None)
    );
}

#[test]
fn the_delay_parser_matches_codex_and_caps_at_ten_minutes() {
    let cases = [
        ("Please try again in 11.054s.", Some(11_054)),
        ("try again in 20ms", Some(20)),
        ("TRY AGAIN IN 3 seconds", Some(3_000)),
        ("try again in 1 second", Some(1_000)),
        ("try again in2s", Some(2_000)),
        ("try again in 5 minutes", None),
        ("try again in .5s", None),
        ("try again in 1.s", None),
        ("try again later, then try again in 7s", Some(7_000)),
        ("try again in 100000s", Some(600_000)),
        ("no delay here", None),
    ];
    for (message, expected) in cases {
        assert_eq!(try_again_in(message), expected, "{message}");
    }
}

#[test]
fn usage_limits_carry_their_reset_and_are_never_transient() {
    let resets_at = now_ms() / 1_000 + 2 * 3_600 + 5 * 60;
    let limited = classify(
        429,
        json!({"error": {"type": "usage_limit_reached", "message": "The usage limit has been reached",
                         "plan_type": "plus", "resets_at": resets_at,
                         "limit_window_minutes": 300}})
        .to_string()
        .as_bytes(),
        &ResponseSignals {
            should_retry: Some(true),
            retry_after_ms: Some(1_000),
            ..ResponseSignals::default()
        },
    );
    assert_eq!(limited.kind, ErrorKind::QuotaExhausted);
    assert_eq!(limited.transient, None);
    assert_eq!(limited.resets_at, Some(resets_at * 1_000));
    assert!(
        limited.message == "Usage limit reached; resets in 2 h 5 min."
            || limited.message == "Usage limit reached; resets in 2 h 4 min.",
        "{}",
        limited.message
    );
    assert_eq!(
        limited.provider_code.as_deref(),
        Some("usage_limit_reached")
    );

    let unknown = classify(
        429,
        &body(Some("usage_limit_reached"), None, ""),
        &ResponseSignals::default(),
    );
    assert_eq!(
        (unknown.kind, unknown.resets_at, unknown.message.as_str()),
        (ErrorKind::QuotaExhausted, None, "Usage limit reached.")
    );
    let not_included = classify(
        429,
        &body(Some("usage_not_included"), None, ""),
        &ResponseSignals::default(),
    );
    assert_eq!(not_included.kind, ErrorKind::QuotaExhausted);
}

#[test]
fn quota_and_spend_codes_are_quota_exhausted() {
    for code in [
        "insufficient_quota",
        "credit_balance_exhausted",
        "organization_usage_limit_exceeded",
    ] {
        let error = plain(429, code, "You exceeded your current quota.");
        assert_eq!(
            (error.kind, error.transient),
            (ErrorKind::QuotaExhausted, None)
        );
        assert_eq!(
            error.message,
            "Quota exhausted at gateway.example.com; check the plan and billing."
        );
        assert_eq!(failed(code, "").kind, ErrorKind::QuotaExhausted);
    }
    let quota_type = classify(
        429,
        &body(Some("insufficient_quota"), None, ""),
        &ResponseSignals::default(),
    );
    assert_eq!(quota_type.kind, ErrorKind::QuotaExhausted);
    for (code, scope) in [
        ("api_key_spend_limit_exceeded", "key"),
        ("project_spend_limit_exceeded", "project"),
        ("organization_spend_limit_exceeded", "organization"),
    ] {
        let error = plain(429, code, "");
        assert_eq!(error.kind, ErrorKind::QuotaExhausted);
        assert_eq!(
            error.message,
            format!("Spend limit reached for this API {scope}.")
        );
    }
}

#[test]
fn context_overflow_comes_from_the_code_or_the_item_cap() {
    let code = plain(
        400,
        "context_length_exceeded",
        "Your input exceeds the context window of this model.",
    );
    assert_eq!(code.kind, ErrorKind::ContextOverflow);
    assert_eq!(
        failed("context_length_exceeded", "").kind,
        ErrorKind::ContextOverflow
    );
    let cap = classify(
        400,
        &body(
            Some("invalid_request_error"),
            None,
            "Invalid 'input': array too long. Expected an array with maximum length 16384, \
             but got an array with length 16385 instead.",
        ),
        &ResponseSignals::default(),
    );
    assert_eq!(cap.kind, ErrorKind::ContextOverflow);
    let tools = classify(
        400,
        &body(
            Some("invalid_request_error"),
            None,
            "Invalid 'tools': array too long.",
        ),
        &ResponseSignals::default(),
    );
    assert_eq!(tools.kind, ErrorKind::InvalidRequest);
}

#[test]
fn policy_codes_are_refusals_that_show_the_code() {
    for code in POLICY_CODES {
        let http = plain(400, code, "This request was flagged.");
        assert_eq!((http.kind, http.transient), (ErrorKind::Refused, None));
        assert_eq!(
            http.message,
            "Codex refused the request: This request was flagged."
        );
        assert_eq!(http.provider_code.as_deref(), Some(code));
        assert_eq!(failed(code, "").kind, ErrorKind::Refused);
        assert_eq!(failed(code, "").message, "Codex refused the request");
    }
    let overridden = classify(
        400,
        &body(None, Some("cyber_policy"), ""),
        &ResponseSignals {
            should_retry: Some(true),
            ..ResponseSignals::default()
        },
    );
    assert_eq!(overridden.transient, None);
}

#[test]
fn authentication_models_and_paths() {
    let auth = plain(
        401,
        "invalid_api_key",
        "Incorrect API key provided: sk-abc.",
    );
    assert_eq!(auth.kind, ErrorKind::Authentication);
    assert_eq!(
        auth.message,
        "Codex rejected the Bearer token from OPENAI_API_KEY at gateway.example.com (HTTP 401)."
    );
    assert_eq!(
        plain(403, "unsupported_country", "").kind,
        ErrorKind::Authentication
    );
    let missing = plain(
        404,
        "model_not_found",
        "The model `gpt-5.5` does not exist.",
    );
    assert_eq!(
        (missing.kind, missing.message.as_str()),
        (
            ErrorKind::InvalidRequest,
            "gpt-5.5 isn't available at gateway.example.com."
        )
    );
    assert_eq!(
        plain(403, "model_not_found", "").message,
        "gpt-5.5 isn't available at gateway.example.com."
    );
    let path = classify(404, b"Not Found", &ResponseSignals::default());
    assert_eq!(
        path.message,
        "gateway.example.com has no Responses API at this path (HTTP 404): Not Found"
    );
    let large = classify(413, b"", &ResponseSignals::default());
    assert_eq!(large.kind, ErrorKind::LimitExceeded);
}

/// Codex 0.175 never retries these (`parse_terminal_provider_error`), in a
/// failed stream or an HTTP error, and none of them is a credential problem.
#[test]
fn codex_terminal_codes_are_final_and_never_authentication() {
    let retry = ResponseSignals {
        should_retry: Some(true),
        ..ResponseSignals::default()
    };
    let budget = failed("budget_reached", "");
    assert_eq!(
        (budget.kind, budget.transient, budget.message.as_str()),
        (ErrorKind::QuotaExhausted, None, "Codex budget reached")
    );
    assert_eq!(
        plain(400, "budget_reached", "Budget reached.").kind,
        ErrorKind::QuotaExhausted
    );

    let message = "Your workspace inference hook blocked this request.";
    let hook = classify(
        403,
        &body(
            Some("invalid_request_error"),
            Some("inference_hook_denied"),
            message,
        ),
        &retry,
    );
    assert_eq!(
        (hook.kind, hook.transient, hook.message.as_str()),
        (
            ErrorKind::Refused,
            None,
            "Codex refused the request: Your workspace inference hook blocked this request."
        )
    );
    assert_eq!(hook.provider_code.as_deref(), Some("inference_hook_denied"));
    let streamed = failed("inference_hook_denied", "");
    assert_eq!(
        (streamed.kind, streamed.transient, streamed.message),
        (
            ErrorKind::Refused,
            None,
            format!("Codex refused the request: {message}")
        )
    );

    for (code, fallback) in [
        (
            "access_program_not_enabled",
            "The requested access program is not enabled.",
        ),
        (
            "invalid_access_program",
            "The requested access program cannot be used with this model.",
        ),
        (
            "unsupported_access_program",
            "The requested access program cannot be used with this model.",
        ),
        ("audio_too_large", "Invalid audio input."),
        ("audio_too_short", "Invalid audio input."),
        ("invalid_audio", "Invalid audio input."),
        ("invalid_audio_data", "Invalid audio input."),
        ("invalid_audio_format", "Invalid audio input."),
        ("missing_audio_sample_rate", "Invalid audio input."),
    ] {
        let streamed = failed(code, "");
        assert_eq!(
            (streamed.kind, streamed.transient, streamed.message),
            (
                ErrorKind::InvalidRequest,
                None,
                format!("Codex rejected the request: {fallback}")
            ),
            "{code}"
        );
        let http = classify(
            403,
            &body(None, Some(code), "Not for this account."),
            &retry,
        );
        assert_eq!(
            (http.kind, http.transient, http.message.as_str()),
            (
                ErrorKind::InvalidRequest,
                None,
                "Codex rejected the request: Not for this account."
            ),
            "{code}"
        );
    }
}

/// Codex shows its region message for Cloudflare's block page, wherever in
/// the body the words fall, instead of blaming the credential.
#[test]
fn a_cloudflare_block_is_a_refusal_not_a_rejected_credential() {
    let page = format!(
        "<!DOCTYPE html><html><head><title>Attention Required! | Cloudflare</title>\
         <style>{}</style></head><body><h1>Sorry, you have been blocked</h1></body></html>",
        "x".repeat(8 * 1024)
    );
    let blocked = classify(
        403,
        page.as_bytes(),
        &ResponseSignals {
            should_retry: Some(true),
            ..ResponseSignals::default()
        },
    );
    assert_eq!(
        (blocked.kind, blocked.transient, blocked.message.as_str()),
        (
            ErrorKind::Refused,
            None,
            "Access blocked by Cloudflare. This usually happens when connecting from a \
             restricted region (HTTP 403 from gateway.example.com)."
        )
    );
    // Cloudflare's name alone, or a block on another status, is not that.
    for (status, text) in [
        (403, "Cloudflare: forbidden"),
        (403, "Request blocked"),
        (503, "Cloudflare blocked the origin"),
    ] {
        let error = classify(status, text.as_bytes(), &ResponseSignals::default());
        assert_ne!(error.kind, ErrorKind::Refused, "{status} {text}");
    }
    assert_eq!(
        classify(403, b"Request blocked", &ResponseSignals::default()).kind,
        ErrorKind::Authentication
    );
}

#[test]
fn server_errors_retry_and_other_rejections_do_not() {
    for (status, cause) in [
        (500, TransientCause::ServerError),
        (502, TransientCause::ServerError),
        (504, TransientCause::Timeout),
        (408, TransientCause::Timeout),
    ] {
        let error = classify(status, b"<html>oops</html>", &ResponseSignals::default());
        assert_eq!(
            (error.kind, error.transient),
            (ErrorKind::Backend, Some(cause))
        );
    }
    let unknown = failed("some_new_code", "Something went wrong.");
    assert_eq!(
        (unknown.kind, unknown.transient, unknown.message.as_str()),
        (
            ErrorKind::Backend,
            Some(TransientCause::ServerError),
            "Codex failed the response: Something went wrong."
        )
    );
    let rejected = plain(400, "unsupported_value", "Unsupported value: 'xhigh'.");
    assert_eq!(
        (rejected.kind, rejected.transient),
        (ErrorKind::InvalidRequest, None)
    );
    let forced = classify(
        400,
        &body(None, Some("unsupported_value"), ""),
        &ResponseSignals {
            should_retry: Some(true),
            ..ResponseSignals::default()
        },
    );
    assert_eq!(forced.transient, Some(TransientCause::ServerError));
    let stopped = classify(
        500,
        b"",
        &ResponseSignals {
            should_retry: Some(false),
            ..ResponseSignals::default()
        },
    );
    assert_eq!(stopped.transient, None);
}

#[test]
fn an_error_event_reads_a_nested_or_a_flat_error() {
    let nested = json!({"type": "error", "error": {"type": "invalid_request_error",
                                                   "code": "bio_policy", "message": "flagged"}});
    let flat = json!({"type": "error", "code": "server_is_overloaded", "message": "busy",
                      "param": null, "sequence_number": 2});
    let nested = ApiError::from_event(nested.as_object().unwrap());
    let flat = ApiError::from_event(flat.as_object().unwrap());
    assert_eq!(nested.error_code.as_deref(), Some("bio_policy"));
    assert_eq!(nested.error_type.as_deref(), Some("invalid_request_error"));
    assert_eq!(flat.error_code.as_deref(), Some("server_is_overloaded"));
    assert_eq!(flat.error_type, None);
    let error = flat.stream_error(true, &ProviderScrub::patterns());
    assert_eq!(error.transient, Some(TransientCause::Overloaded));
}

#[test]
fn seals_are_retried_only_for_a_400_about_reasoning() {
    let encrypted = ApiError::parse(
        400,
        &body(
            Some("invalid_request_error"),
            Some("invalid_encrypted_content"),
            "The encrypted content could not be verified.",
        ),
    );
    assert!(encrypted.rejects_seals());
    let item = ApiError::parse(
        400,
        &body(
            Some("invalid_request_error"),
            None,
            "Item 'rs_1' of type 'reasoning' was provided without its required following item.",
        ),
    );
    assert!(item.rejects_seals());
    for (status, code, message) in [
        (
            400,
            None,
            "Unsupported value: 'xhigh' is not supported for reasoning.effort.",
        ),
        (400, None, "Invalid image."),
        (
            400,
            Some("context_length_exceeded"),
            "encrypted reasoning item too long",
        ),
        (400, Some("invalid_prompt"), "encrypted"),
        (500, None, "The encrypted content could not be verified."),
    ] {
        let error = ApiError::parse(status, &body(Some("invalid_request_error"), code, message));
        assert!(!error.rejects_seals(), "{message}");
    }
}

#[test]
fn provider_text_is_scrubbed_before_it_is_cut_or_coded() {
    let long = format!("{} {SECRET}", "x".repeat(600));
    let error = plain(400, &format!("code_{SECRET}"), &long);
    assert!(!error.message.contains(SECRET));
    assert!(error.message.chars().count() <= MAX_ERROR_MESSAGE_CHARS + 64);
    assert!(
        !error
            .provider_code
            .as_deref()
            .unwrap_or_default()
            .contains(SECRET)
    );
    let streamed = failed("some_code", &format!("leaked {SECRET}"));
    assert!(!streamed.message.contains(SECRET));
    let debug = format!("{:?}", ApiError::parse(400, &body(None, None, SECRET)));
    assert!(!debug.contains(SECRET));
}
