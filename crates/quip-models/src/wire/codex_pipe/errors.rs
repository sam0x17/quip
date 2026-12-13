//! Codex's turn errors as EP's model errors (CP §11.1), and the retry
//! policy around Codex's own retries (CP §11.2).
//!
//! Codex reports a failed request as an `error` notification, and a failed
//! turn as `turn/completed` with an error, each with a `codexErrorInfo`
//! class. [`turn_error`] maps the class onto EP's error kinds and transient
//! causes, so Quip's model-retry decides what is retried, as on the direct
//! path:
//!
//! | `codexErrorInfo` | EP class | Retried |
//! | --- | --- | --- |
//! | `usageLimitExceeded`, `sessionBudgetExceeded`, the spend limits | `QuotaExhausted`, Codex's message as is | No |
//! | `rateLimitExceeded`, `flexUnavailable`, `responseTooManyFailedAttempts` with a 429 | `RateLimited` | After the message's "try again in", at least 5 s |
//! | `serverOverloaded`, `policyCapacityUnavailable` | `Backend`, overloaded | Yes |
//! | `internalServerError`, `other`, `responseStreamDisconnected` | `Backend` or, after output, `UncertainResponse` | Yes |
//! | `httpConnectionFailed`, `responseStreamConnectionFailed` | `Transport`, or by the upstream status | Yes |
//! | `contextWindowExceeded` | `ContextOverflow` | By compaction |
//! | `unauthorized` | `Authentication`, `codex.pipe_login` | No |
//! | `badRequest` | `InvalidRequest` | Once without seals, when it carried any and the message is about them (CP §6.3) |
//! | `modelNotFound` | `InvalidRequest` | No |
//! | The policy classes, `inferenceHookDenied`, `tooManyDenials` | `Refused` | No |
//! | Anything else, or none | `Backend` | No |
//!
//! **Codex's own retries.** A custom provider's threads run with Codex's
//! retries off, so each step makes one request. A built-in provider's can't
//! be turned off: the step fails at the first error Codex says it will retry
//! (`willRetry: true`), as a transient error, which releases the thread and
//! interrupts its turn, and Quip's model-retry starts a fresh one (§25 D3).

use crate::{
    ErrorKind, ModelError, TransientCause,
    external::http::{MAX_ERROR_MESSAGE_CHARS, bound_chars, provider_code},
    wire::responses::error::try_again_in,
};
use quip_codex_pipe::{ErrorInfo, TurnError, daemon_text};

/// EP's reason code for a Codex login that needs the user (CP §11.1).
pub const LOGIN: &str = "codex.pipe_login";

/// What a `codex.pipe_login` error says.
pub const LOGIN_MESSAGE: &str =
    "Codex's login needs attention. Run `codex login` in a terminal, then try again.";

/// The least a rate-limited pipe step waits before Quip retries it (CP
/// §11.1).
pub const RATE_LIMIT_FLOOR_MS: u64 = 5_000;

/// A turn's error as EP's class. `started` says whether the step's output
/// had begun, which makes a transient failure an uncertain response. The
/// message, which can carry the upstream body and the request URL, is
/// scrubbed of credential shapes before it is cut (EP §10.3).
pub fn turn_error(error: &TurnError, started: bool) -> ModelError {
    let text = bound_chars(&daemon_text(&error.message), MAX_ERROR_MESSAGE_CHARS);
    let info = error.info.as_ref();
    let class = info.map(|info| info.kind.as_str()).unwrap_or("");
    let status = info.and_then(|info| info.http_status_code);
    let message = || {
        if text.is_empty() {
            "Codex reported an error for the turn".to_owned()
        } else {
            format!("Codex reported an error for the turn: {text}")
        }
    };
    let code = info.and_then(|info| provider_code(&info.kind));
    let with_code = |error: ModelError| ModelError {
        provider_code: error.provider_code.or_else(|| code.clone()),
        status: error.status.or(status),
        ..error
    };
    let transient = |kind: ErrorKind, cause: TransientCause| {
        let (kind, cause) = if started && kind != ErrorKind::RateLimited {
            (ErrorKind::UncertainResponse, uncertain(cause))
        } else {
            (kind, cause)
        };
        with_code(ModelError::transient(kind, message(), cause))
    };
    let fixed = |kind: ErrorKind| with_code(ModelError::new(kind, message()));
    match class {
        "usageLimitExceeded"
        | "sessionBudgetExceeded"
        | "apiKeySpendLimitExceeded"
        | "projectSpendLimitExceeded"
        | "organizationSpendLimitExceeded" => {
            // Codex's message names the reset time; it is shown as is.
            let shown = if text.is_empty() {
                message()
            } else {
                text.clone()
            };
            with_code(ModelError::new(ErrorKind::QuotaExhausted, shown))
        }
        "rateLimitExceeded" | "flexUnavailable" => rate_limited(transient, &text),
        "responseTooManyFailedAttempts" => match status {
            Some(429) => rate_limited(transient, &text),
            Some(500..=599) => transient(ErrorKind::Backend, TransientCause::ServerError),
            _ => fixed(ErrorKind::Backend),
        },
        "serverOverloaded" | "policyCapacityUnavailable" => {
            transient(ErrorKind::Backend, TransientCause::Overloaded)
        }
        "internalServerError" => transient(ErrorKind::Backend, TransientCause::ServerError),
        "other" | "responseStreamDisconnected" => {
            if started {
                transient(ErrorKind::UncertainResponse, TransientCause::StreamReset)
            } else {
                transient(ErrorKind::Backend, TransientCause::ServerError)
            }
        }
        "httpConnectionFailed" | "responseStreamConnectionFailed" => match status {
            Some(429) => rate_limited(transient, &text),
            Some(500..=599) => transient(ErrorKind::Backend, TransientCause::ServerError),
            Some(400..=499) => fixed(ErrorKind::Backend),
            _ => transient(ErrorKind::Transport, TransientCause::Connect),
        },
        "contextWindowExceeded" => fixed(ErrorKind::ContextOverflow),
        "unauthorized" => ModelError {
            provider_code: Some(LOGIN.into()),
            status,
            ..ModelError::new(ErrorKind::Authentication, LOGIN_MESSAGE)
        },
        "badRequest" => fixed(ErrorKind::InvalidRequest),
        "modelNotFound" => with_code(ModelError::new(
            ErrorKind::InvalidRequest,
            if text.is_empty() {
                "Codex says the model isn't available".to_owned()
            } else {
                format!("Codex says the model isn't available: {text}")
            },
        )),
        "cyberPolicy"
        | "bioPolicy"
        | "misalignmentPolicyViolation"
        | "inferenceHookDenied"
        | "tooManyDenials" => fixed(ErrorKind::Refused),
        _ if started => fixed(ErrorKind::UncertainResponse),
        _ => fixed(ErrorKind::Backend),
    }
}

/// Whether a turn's error is a bad request about replayed reasoning, which
/// a step that carried seals retries once without them (CP §6.3): Codex's
/// `badRequest` whose message, which quotes the upstream body, names the
/// encrypted content or a reasoning item, as the direct path's
/// `ApiError::rejects_seals` reads a 400. A bad request about anything
/// else is final at once instead of costing a second request.
pub fn rejects_seals(error: &TurnError) -> bool {
    let message = error.message.to_ascii_lowercase();
    error
        .info
        .as_ref()
        .is_some_and(|info| info.kind == "badRequest")
        && (message.contains("encrypted")
            || (message.contains("reasoning") && message.contains("item")))
}

/// The error a step fails with at Codex's first visible retry (CP §11.2):
/// the error's own class, made transient when Codex's retry says it can
/// pass, so that Quip's model-retry decides.
pub fn retried_error(error: &TurnError, started: bool) -> ModelError {
    let mapped = turn_error(error, started);
    if mapped.is_transient() || !retryable_class(error.info.as_ref()) {
        return mapped;
    }
    let cause = if started {
        TransientCause::StreamReset
    } else {
        TransientCause::ServerError
    };
    ModelError {
        transient: Some(cause),
        kind: if started {
            ErrorKind::UncertainResponse
        } else {
            mapped.kind
        },
        ..mapped
    }
}

/// Whether Codex retrying `info` means Quip may: everything but the classes
/// a retry can't change.
fn retryable_class(info: Option<&ErrorInfo>) -> bool {
    !matches!(
        info.map(|info| info.kind.as_str()),
        Some(
            "usageLimitExceeded"
                | "sessionBudgetExceeded"
                | "apiKeySpendLimitExceeded"
                | "projectSpendLimitExceeded"
                | "organizationSpendLimitExceeded"
                | "contextWindowExceeded"
                | "unauthorized"
                | "badRequest"
                | "modelNotFound"
                | "cyberPolicy"
                | "bioPolicy"
                | "misalignmentPolicyViolation"
                | "inferenceHookDenied"
                | "tooManyDenials"
        )
    )
}

fn rate_limited(
    transient: impl Fn(ErrorKind, TransientCause) -> ModelError,
    text: &str,
) -> ModelError {
    let wait = try_again_in(text).map_or(RATE_LIMIT_FLOOR_MS, |hint| hint.max(RATE_LIMIT_FLOOR_MS));
    ModelError {
        retry_after_ms: Some(wait),
        ..transient(ErrorKind::RateLimited, TransientCause::RateLimited)
    }
}

/// A transient cause once output has started: a reset stream, unless the
/// cause already says more.
fn uncertain(cause: TransientCause) -> TransientCause {
    match cause {
        TransientCause::Connect | TransientCause::ServerError | TransientCause::Overloaded => {
            TransientCause::StreamReset
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(kind: &str, status: Option<u16>, message: &str) -> TurnError {
        TurnError {
            message: message.into(),
            info: Some(ErrorInfo {
                kind: kind.into(),
                http_status_code: status,
            }),
        }
    }

    #[test]
    fn each_codex_class_maps_onto_its_ep_class() {
        type Case = (&'static str, Option<u16>, ErrorKind, Option<TransientCause>);
        let cases: [Case; 22] = [
            (
                "usageLimitExceeded",
                Some(429),
                ErrorKind::QuotaExhausted,
                None,
            ),
            (
                "sessionBudgetExceeded",
                None,
                ErrorKind::QuotaExhausted,
                None,
            ),
            (
                "apiKeySpendLimitExceeded",
                None,
                ErrorKind::QuotaExhausted,
                None,
            ),
            (
                "projectSpendLimitExceeded",
                None,
                ErrorKind::QuotaExhausted,
                None,
            ),
            (
                "organizationSpendLimitExceeded",
                None,
                ErrorKind::QuotaExhausted,
                None,
            ),
            (
                "rateLimitExceeded",
                Some(429),
                ErrorKind::RateLimited,
                Some(TransientCause::RateLimited),
            ),
            (
                "flexUnavailable",
                None,
                ErrorKind::RateLimited,
                Some(TransientCause::RateLimited),
            ),
            (
                "responseTooManyFailedAttempts",
                Some(429),
                ErrorKind::RateLimited,
                Some(TransientCause::RateLimited),
            ),
            (
                "responseTooManyFailedAttempts",
                Some(502),
                ErrorKind::Backend,
                Some(TransientCause::ServerError),
            ),
            (
                "serverOverloaded",
                None,
                ErrorKind::Backend,
                Some(TransientCause::Overloaded),
            ),
            (
                "internalServerError",
                Some(500),
                ErrorKind::Backend,
                Some(TransientCause::ServerError),
            ),
            (
                "other",
                None,
                ErrorKind::Backend,
                Some(TransientCause::ServerError),
            ),
            (
                "responseStreamDisconnected",
                None,
                ErrorKind::Backend,
                Some(TransientCause::ServerError),
            ),
            (
                "httpConnectionFailed",
                None,
                ErrorKind::Transport,
                Some(TransientCause::Connect),
            ),
            (
                "httpConnectionFailed",
                Some(503),
                ErrorKind::Backend,
                Some(TransientCause::ServerError),
            ),
            (
                "responseStreamConnectionFailed",
                None,
                ErrorKind::Transport,
                Some(TransientCause::Connect),
            ),
            (
                "contextWindowExceeded",
                None,
                ErrorKind::ContextOverflow,
                None,
            ),
            ("unauthorized", Some(401), ErrorKind::Authentication, None),
            ("badRequest", Some(400), ErrorKind::InvalidRequest, None),
            ("modelNotFound", Some(404), ErrorKind::InvalidRequest, None),
            ("cyberPolicy", None, ErrorKind::Refused, None),
            ("somethingNew", None, ErrorKind::Backend, None),
        ];
        for (class, status, kind, cause) in cases {
            let mapped = turn_error(&error(class, status, "upstream said no"), false);
            assert_eq!((mapped.kind, mapped.transient), (kind, cause), "{class}");
            if class != "unauthorized" {
                assert_eq!(mapped.provider_code.as_deref(), Some(class));
            }
        }
        let none = turn_error(
            &TurnError {
                message: "odd".into(),
                info: None,
            },
            false,
        );
        assert_eq!((none.kind, none.transient), (ErrorKind::Backend, None));
    }

    #[test]
    fn usage_limits_show_codex_message_as_is() {
        let text = "You've hit your usage limit. Try again at 3:05 PM.";
        let mapped = turn_error(&error("usageLimitExceeded", Some(429), text), false);
        assert_eq!(mapped.message, text);
        assert!(!mapped.is_transient());
    }

    #[test]
    fn rate_limits_wait_for_the_hint_and_at_least_five_seconds() {
        let wait = |message: &str| {
            turn_error(&error("rateLimitExceeded", Some(429), message), false).retry_after_ms
        };
        assert_eq!(wait("Rate limit reached"), Some(5_000));
        assert_eq!(
            wait("Rate limit reached. Please try again in 1.5s."),
            Some(5_000)
        );
        assert_eq!(wait("Please try again in 12s."), Some(12_000));
        // A rate limit after output is still a rate limit.
        let late = turn_error(&error("rateLimitExceeded", Some(429), "slow down"), true);
        assert_eq!(late.kind, ErrorKind::RateLimited);
    }

    #[test]
    fn a_login_error_names_codex_login_and_nothing_upstream() {
        let mapped = turn_error(
            &error(
                "unauthorized",
                Some(401),
                "Bearer FAKE-SENTINEL-TOKEN-0123 expired",
            ),
            false,
        );
        assert_eq!(mapped.provider_code.as_deref(), Some(LOGIN));
        assert_eq!(mapped.message, LOGIN_MESSAGE);
        assert!(!mapped.is_transient());
    }

    #[test]
    fn transient_errors_after_output_are_uncertain() {
        for class in [
            "internalServerError",
            "other",
            "serverOverloaded",
            "httpConnectionFailed",
        ] {
            let mapped = turn_error(&error(class, None, "dropped"), true);
            assert_eq!(mapped.kind, ErrorKind::UncertainResponse, "{class}");
            assert_eq!(
                mapped.transient,
                Some(TransientCause::StreamReset),
                "{class}"
            );
        }
        let unknown = turn_error(&error("somethingNew", None, "?"), true);
        assert_eq!(
            (unknown.kind, unknown.transient),
            (ErrorKind::UncertainResponse, None)
        );
    }

    #[test]
    fn only_a_bad_request_about_reasoning_strips_seals() {
        let bad = |message: &str| error("badRequest", Some(400), message);
        assert!(rejects_seals(&bad(
            "unexpected status 400: {\"error\":{\"code\":\"invalid_encrypted_content\"}}"
        )));
        assert!(rejects_seals(&bad(
            "Item 'rs_1' of type 'reasoning' was provided without its required following item"
        )));
        assert!(!rejects_seals(&bad("Invalid image")));
        assert!(!rejects_seals(&error(
            "internalServerError",
            None,
            "encrypted"
        )));
    }

    #[test]
    fn codex_retrying_makes_a_retryable_class_transient() {
        let reconnecting = error("responseStreamDisconnected", None, "Reconnecting... 1/5");
        assert!(retried_error(&reconnecting, false).is_transient());
        let odd = error("sandboxError", None, "Reconnecting... 2/5");
        assert_eq!(
            retried_error(&odd, false).transient,
            Some(TransientCause::ServerError)
        );
        assert_eq!(retried_error(&odd, true).kind, ErrorKind::UncertainResponse);
        // A class no retry changes stays as it is.
        let quota = error("usageLimitExceeded", None, "limit");
        assert!(!retried_error(&quota, false).is_transient());
    }
}
