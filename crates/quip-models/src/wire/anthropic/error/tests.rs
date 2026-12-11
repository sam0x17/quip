use super::*;
use serde_json::json;

const SECRET: &str = "QUIP-UNIT-SECRET-0123456789";

fn body(kind: &str, message: &str) -> Vec<u8> {
    json!({"type": "error", "error": {"type": kind, "message": message}, "request_id": "req_011"})
        .to_string()
        .into_bytes()
}

fn classify(status: u16, body: &[u8], signals: &ResponseSignals) -> ModelError {
    let scrub = |text: &str| quip_external_config::scrub::scrub(text, &[SECRET]);
    ApiError::parse(status, body).model_error(
        signals,
        &ErrorContext {
            model: "claude-opus-5-5",
            host: "llm-gateway.example.com",
            credential: Some("the Bearer token from ANTHROPIC_AUTH_TOKEN from the environment"),
            scrub: &scrub,
        },
    )
}

fn plain(status: u16, kind: &str, message: &str) -> ModelError {
    classify(status, &body(kind, message), &ResponseSignals::default())
}

#[test]
fn transient_rows_carry_their_cause_and_retry_after() {
    let overloaded = plain(529, "overloaded_error", "Overloaded");
    assert_eq!(
        (overloaded.kind, overloaded.transient, overloaded.status),
        (
            ErrorKind::Backend,
            Some(TransientCause::Overloaded),
            Some(529)
        )
    );
    assert_eq!(overloaded.message, "Claude is overloaded");
    assert_eq!(
        overloaded.provider_code.as_deref(),
        Some("overloaded_error")
    );
    let limited = classify(
        429,
        &body(
            "rate_limit_error",
            "Number of request tokens has exceeded your rate limit.",
        ),
        &ResponseSignals {
            retry_after_ms: Some(30_000),
            ..ResponseSignals::default()
        },
    );
    assert_eq!(
        (limited.kind, limited.transient, limited.retry_after_ms),
        (
            ErrorKind::RateLimited,
            Some(TransientCause::RateLimited),
            Some(30_000)
        )
    );
    let server = plain(500, "api_error", "Internal server error");
    assert_eq!(
        (server.kind, server.transient),
        (ErrorKind::Backend, Some(TransientCause::ServerError))
    );
    let timeout = plain(504, "timeout_error", "Request timed out");
    assert_eq!(timeout.transient, Some(TransientCause::Timeout));
    let gateway = classify(
        502,
        b"<html>Bad Gateway</html>",
        &ResponseSignals::default(),
    );
    assert_eq!(
        (gateway.kind, gateway.transient, gateway.provider_code),
        (ErrorKind::Backend, Some(TransientCause::ServerError), None)
    );
}

#[test]
fn quota_rows_are_never_transient_and_keep_resets_at() {
    let spend = classify(
        429,
        &json!({"type": "error", "error": {"type": "rate_limit_error", "message": "Spend cap",
               "details": {"error_code": "enforced_spend_limit_reached"}}})
        .to_string()
        .into_bytes(),
        &ResponseSignals {
            retry_after_ms: Some(1_000),
            should_retry: Some(true),
            ..ResponseSignals::default()
        },
    );
    assert_eq!(spend.kind, ErrorKind::QuotaExhausted);
    assert_eq!(
        spend.message,
        "Spend limit reached for this API organization."
    );
    assert_eq!(
        spend.transient, None,
        "x-should-retry can't make quota transient"
    );
    assert_eq!(
        spend.provider_code.as_deref(),
        Some("enforced_spend_limit_reached")
    );
    let resets = now_ms() / 1_000 + 2 * 3_600 + 5 * 60;
    let usage = classify(
        429,
        &json!({"error": {"type": "usage_limit_reached", "message": "The usage limit has been reached",
                          "plan_type": "pro", "resets_at": resets}})
        .to_string()
        .into_bytes(),
        &ResponseSignals::default(),
    );
    assert_eq!(usage.kind, ErrorKind::QuotaExhausted);
    assert_eq!(usage.resets_at, Some(resets * 1_000));
    assert!(
        usage.message == "Usage limit reached; resets in 2 h 5 min."
            || usage.message == "Usage limit reached; resets in 2 h 4 min.",
        "{}",
        usage.message
    );
    let billing = plain(402, "billing_error", "Your credit balance is too low.");
    assert_eq!(billing.kind, ErrorKind::QuotaExhausted);
    assert_eq!(billing.transient, None);
    assert_eq!(billing.resets_at, None);
}

#[test]
fn authentication_names_the_credential_and_host_but_no_value() {
    for (status, kind) in [(401, "authentication_error"), (403, "permission_error")] {
        let error = plain(status, kind, &format!("invalid x-api-key {SECRET}"));
        assert_eq!(error.kind, ErrorKind::Authentication);
        assert_eq!(
            error.message,
            format!(
                "Claude rejected the Bearer token from ANTHROPIC_AUTH_TOKEN from the environment \
                 at llm-gateway.example.com (HTTP {status}). Check it with `claude auth status`."
            )
        );
        assert!(!error.is_transient());
    }
}

#[test]
fn request_rows_map_to_their_kinds_with_scrubbed_text() {
    let missing = plain(404, "not_found_error", "model: claude-opus-5-5");
    assert_eq!(missing.kind, ErrorKind::InvalidRequest);
    assert_eq!(
        missing.message,
        "claude-opus-5-5 isn't available at llm-gateway.example.com."
    );
    let path = plain(404, "not_found_error", "Not Found");
    assert_eq!(
        path.message,
        "llm-gateway.example.com has no Messages API at this path (HTTP 404): Not Found"
    );
    let large = plain(413, "request_too_large", "Request exceeds the maximum size");
    assert_eq!(large.kind, ErrorKind::LimitExceeded);
    let long = plain(
        400,
        "invalid_request_error",
        "prompt is too long: 1000001 tokens > 1000000 maximum",
    );
    assert_eq!(long.kind, ErrorKind::ContextOverflow);
    assert!(
        !ApiError::parse(
            400,
            &body("invalid_request_error", "prompt is too long: thinking")
        )
        .rejects_seals()
    );
    let window = classify(
        400,
        &json!({"error": {"type": "invalid_request_error", "message": "x",
                          "details": {"error_code": "model_context_window_exceeded"}}})
        .to_string()
        .into_bytes(),
        &ResponseSignals::default(),
    );
    assert_eq!(window.kind, ErrorKind::ContextOverflow);
    let retention = plain(
        400,
        "invalid_request_error",
        "In order to access this model, your organization or workspace must have data retention enabled.",
    );
    assert_eq!(
        retention.message,
        "This model needs 30-day data retention on the organization."
    );
    let invalid = plain(
        400,
        "invalid_request_error",
        &format!(
            "messages.1.content.0: Invalid `signature` in `thinking` block (key {SECRET}, Bearer abc)"
        ),
    );
    assert_eq!(invalid.kind, ErrorKind::InvalidRequest);
    assert!(!invalid.message.contains(SECRET), "{}", invalid.message);
    assert!(!invalid.message.contains("abc"), "{}", invalid.message);
    assert!(
        invalid
            .message
            .starts_with("Claude rejected the request: messages.1.content.0")
    );
    for seal_error in [
        "messages.1.content.0: Invalid `signature` in `thinking` block",
        "messages.3.content.0: Invalid `signature` in `thinking` block. The block is bound to a different conversation.",
        "messages.1.content.0.redacted_thinking.data: invalid",
        "Expected `thinking` or `redacted_thinking`, but found `tool_use`.",
    ] {
        assert!(
            ApiError::parse(400, &body("invalid_request_error", seal_error)).rejects_seals(),
            "{seal_error}"
        );
    }
    for other in [
        "bad",
        "max_tokens: 200000 > 128000, which is the maximum allowed number of output tokens",
        "messages.0.content.1.image.source.base64: invalid image",
    ] {
        assert!(
            !ApiError::parse(400, &body("invalid_request_error", other)).rejects_seals(),
            "{other}"
        );
    }
    assert!(!ApiError::parse(500, &body("api_error", "thinking signature")).rejects_seals());
    let long_text = plain(400, "invalid_request_error", &"y".repeat(2_000));
    assert!(long_text.message.chars().count() <= "Claude rejected the request: ".len() + 501);
}

#[test]
fn should_retry_overrides_the_row() {
    let never = classify(
        529,
        &body("overloaded_error", "Overloaded"),
        &ResponseSignals {
            should_retry: Some(false),
            ..ResponseSignals::default()
        },
    );
    assert_eq!(never.transient, None);
    let always = classify(
        409,
        &body("invalid_request_error", "conflict"),
        &ResponseSignals {
            should_retry: Some(true),
            ..ResponseSignals::default()
        },
    );
    assert_eq!(always.transient, Some(TransientCause::ServerError));
}

#[test]
fn stream_errors_classify_by_type_without_a_status() {
    let event = |kind: &str| {
        let value = json!({"type": "error", "error": {"type": kind, "message": "m"}});
        ApiError::from_event(value.as_object().unwrap())
    };
    let overloaded = event("overloaded_error").stream_error(true, &ProviderScrub::patterns());
    assert_eq!(
        (overloaded.kind, overloaded.transient, overloaded.status),
        (ErrorKind::Backend, Some(TransientCause::Overloaded), None)
    );
    assert_eq!(
        event("api_error")
            .stream_error(false, &ProviderScrub::patterns())
            .transient,
        Some(TransientCause::ServerError)
    );
    assert_eq!(
        event("rate_limit_error")
            .stream_error(false, &ProviderScrub::patterns())
            .kind,
        ErrorKind::RateLimited
    );
    let untyped = ApiError::from_event(json!({"type": "error"}).as_object().unwrap());
    assert_eq!(
        untyped.stream_error(false, &ProviderScrub::patterns()).kind,
        ErrorKind::Protocol
    );
}

#[test]
fn a_stream_error_is_scrubbed_before_it_is_cut() {
    // The secret starts at character 481 and the cut falls inside it.
    let message = format!("{} {SECRET} trailing", "a".repeat(480));
    let value = json!({"type": "error", "error": {"type": "api_error", "message": message}});
    let api = ApiError::from_event(value.as_object().unwrap());
    let known = ProviderScrub::new(|text| quip_external_config::scrub::scrub(text, &[SECRET]));
    let error = api.stream_error(true, &known);
    assert!(
        error.message.ends_with("<redacted> trailing"),
        "{}",
        error.message
    );
    assert!(!error.message.contains("QUIP-UNI"), "{}", error.message);
    // With only the patterns, the cut keeps the secret's start: the reason
    // the mapper takes the endpoint's scrubber.
    let patterns = api.stream_error(true, &ProviderScrub::patterns());
    assert!(
        patterns.message.contains("QUIP-UNI"),
        "{}",
        patterns.message
    );
}

#[test]
fn codes_and_request_ids_are_bounded() {
    let long_type = "t".repeat(80);
    let parsed = ApiError::parse(400, &body(&long_type, "m"));
    assert_eq!(parsed.error_type, None);
    assert_eq!(parsed.request_id.as_deref(), Some("req_011"));
    assert_eq!(duration_words(0), "under a minute");
    assert_eq!(duration_words(40 * 60_000), "40 min");
    assert_eq!(duration_words(3 * 3_600_000), "3 h");
    assert_eq!(timestamp(&json!(1_800_000_000)), Some(1_800_000_000_000));
    assert_eq!(
        timestamp(&json!(1_800_000_000_000u64)),
        Some(1_800_000_000_000)
    );
    assert_eq!(timestamp(&json!("1800000000")), Some(1_800_000_000_000));
}
