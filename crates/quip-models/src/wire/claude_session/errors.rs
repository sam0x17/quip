//! Claude Code's error frames as model errors (CT §11.1).
//!
//! Claude Code reports a failed request in its `result` frame
//! (`is_error`, `terminal_reason`, `api_error_status`, `api_error_type`,
//! `startup_failure_reason`) and in a synthetic `assistant` frame (`error`,
//! its category). [`step_failure`] maps them onto `ModelError` row by row:
//!
//! | Signal | Kind |
//! |---|---|
//! | `startup_failure_reason`, or an error before `system/init` with no turn | `Transport`, transient `Connect`, the reason shown |
//! | 429 with a rejected `rate_limit_event`, or text naming a usage limit | `QuotaExhausted`, `resets_at` from the event |
//! | 429 otherwise | `RateLimited`, retried after at least 5 s |
//! | 529, `overloaded_error` | `Backend`, transient `Overloaded` (the executor's 5 s floor) |
//! | 401, 403, `authentication_failed`, `oauth_org_not_allowed`, `account_on_hold`, `verification_required` | `Authentication`, with what to do for the route's login ([`refused_login`]) |
//! | 402, `billing_error` | `QuotaExhausted` |
//! | 404, `model_not_found` | `InvalidRequest`: the model isn't available to the login |
//! | `prompt_too_long`, `blocking_limit`, "prompt is too long" | `ContextOverflow` |
//! | 413, `image_error` | `LimitExceeded` |
//! | `server_error` without a status | `Backend`/`ServerError` before output, `UncertainResponse`/`StreamReset` after |
//! | 500, 504 and every other status | the direct path's classifier |
//! | `rapid_refill_breaker`, `malformed_tool_use_exhausted`, `turn_setup_failed`, any other reason | `Transport` (`UncertainResponse` after output), not retried, the reason as its code, and a drift notice |
//!
//! Claude Code's own text is scrubbed before it is shown, and no error
//! repeats the conversation.

use super::protocol::{AssistantFrame, RateLimitInfo, ResultFrame};
use crate::{
    ErrorKind, ModelError, TransientCause,
    external::http::provider_code,
    wire::anthropic::error::{ApiError, ProviderScrub},
};
use quip_external_config::{claude::transport::LoginKind, guidance};
use serde_json::json;

/// The shortest wait before a rate-limited request is sent again: Claude
/// Code doesn't pass `retry-after` on (CT §11.1).
pub const RATE_LIMIT_FLOOR_MS: u64 = 5_000;

/// What Quip says when Claude Code isn't signed in.
pub const SIGNED_OUT: &str = "Claude Code isn't signed in for this chat's config dir. Run `claude` in a terminal and sign in, then retry. Quip doesn't sign in for you.";

/// The code of a step refused for its login without a narrower category
/// (CT §11.1): the daemon runs `claude auth status` again before the next
/// route (CT §3.1).
pub const NOT_SIGNED_IN: &str = "claude.session_not_signed_in";

/// Words a step refused for its login for the route's login kind (CT
/// §11.1): a refused `CLAUDE_CODE_OAUTH_TOKEN`, gateway or forced credential, which
/// signing in to Claude Code doesn't fix, gets its own guidance and code.
/// Returns whether `claude auth status` can tell the login changed, so the
/// daemon asks it again: only for Claude Code's own login in its config dir
/// (a subscription or a key in its credential store), and for an unnamed
/// kind.
pub(crate) fn refused_login(error: &mut ModelError, kind: Option<LoginKind>) -> bool {
    let guidance = match kind {
        Some(LoginKind::SetupToken) => guidance::CLAUDE_SESSION_TOKEN_REFUSED,
        Some(LoginKind::Direct) => guidance::CLAUDE_SESSION_CREDENTIAL_REFUSED,
        Some(LoginKind::Gateway) => guidance::CLAUDE_SESSION_GATEWAY_REFUSED,
        _ => return true,
    };
    error.message = guidance.text.into();
    // Claude Code's generic category says no more than the status; a
    // narrower one (an organization, a hold, a verification) stays.
    if matches!(
        error.provider_code.as_deref(),
        Some(NOT_SIGNED_IN | "authentication_failed")
    ) {
        error.provider_code = Some(guidance.code.into());
    }
    false
}

/// The authentication categories of Claude Code's error frames.
const SIGNED_OUT_CATEGORIES: [&str; 4] = [
    "authentication_failed",
    "oauth_org_not_allowed",
    "account_on_hold",
    "verification_required",
];

/// What a failed step reported.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Signals<'a> {
    /// The `result` frame, when it reports an error.
    pub result: Option<&'a ResultFrame>,
    /// The synthetic `assistant` error frame.
    pub frame: Option<&'a AssistantFrame>,
    /// The last `rate_limit_event`.
    pub rate_limit: Option<&'a RateLimitInfo>,
    /// Whether a stream event came.
    pub started: bool,
    /// Whether `system/init` came.
    pub initialized: bool,
    /// The wire model, for the 404 message.
    pub model: &'a str,
}

/// A failed step's error, and whether its reason is one Quip doesn't know
/// (a drift notice, CT §12.4). `None` when nothing reported an error.
pub(crate) fn step_failure(
    signals: &Signals<'_>,
    scrub: &ProviderScrub,
) -> Option<(ModelError, bool)> {
    let result = signals.result.filter(|result| result.is_error);
    let frame = signals.frame;
    if result.is_none() && frame.is_none() {
        return None;
    }
    let started = signals.started;
    let kind_after = |before: ErrorKind| {
        if started && before == ErrorKind::Transport {
            ErrorKind::UncertainResponse
        } else {
            before
        }
    };
    if let Some(result) = result
        && !started
        && (result.startup_failure.is_some()
            || (!signals.initialized && result.num_turns == Some(0)))
    {
        let reason = result
            .startup_failure
            .clone()
            .unwrap_or_else(|| "startup_failed".into());
        return Some((
            ModelError {
                provider_code: provider_code(&scrub.scrub(&reason)),
                ..ModelError::transient(
                    ErrorKind::Transport,
                    "Claude Code couldn't start the request",
                    TransientCause::Connect,
                )
            },
            false,
        ));
    }
    let status = result
        .and_then(|result| result.status)
        .or(frame.and_then(|frame| frame.status));
    let category = frame.and_then(|frame| frame.error.as_deref());
    let reason = result.and_then(|result| result.terminal_reason.as_deref());
    let error_type = result.and_then(|result| result.error_type.as_deref());
    let text = result.map_or_else(
        || frame.map(frame_text).unwrap_or_default(),
        |result| result.text.clone(),
    );
    let lower = text.to_ascii_lowercase();
    let is =
        |name: &str| category == Some(name) || error_type == Some(name) || reason == Some(name);
    let with_status = |mut error: ModelError| {
        error.status = status;
        Some((error, false))
    };
    if is("prompt_too_long")
        || is("blocking_limit")
        || is("model_context_window_exceeded")
        || lower.contains("prompt is too long")
    {
        return with_status(ModelError::new(
            ErrorKind::ContextOverflow,
            "The conversation is too long for the model's context window",
        ));
    }
    if status == Some(413) || is("image_error") || is("request_too_large") {
        return with_status(ModelError::new(
            ErrorKind::LimitExceeded,
            "The request is too large for Claude",
        ));
    }
    if matches!(status, Some(401 | 403))
        || SIGNED_OUT_CATEGORIES.iter().any(|name| is(name))
        || is("authentication_error")
    {
        return with_status(ModelError {
            provider_code: category
                .filter(|name| SIGNED_OUT_CATEGORIES.contains(name))
                .and_then(provider_code)
                .or_else(|| Some(NOT_SIGNED_IN.into())),
            ..ModelError::new(ErrorKind::Authentication, SIGNED_OUT)
        });
    }
    if status == Some(402) || is("billing_error") {
        return with_status(ModelError::new(
            ErrorKind::QuotaExhausted,
            "Claude refused the request for a billing reason",
        ));
    }
    if status == Some(429) || is("rate_limit") || is("rate_limit_error") {
        let rejected = signals.rate_limit.is_some_and(RateLimitInfo::rejected);
        if rejected || names_usage_limit(&lower) {
            return with_status(ModelError {
                resets_at: signals.rate_limit.and_then(|info| info.resets_at_ms),
                ..ModelError::new(
                    ErrorKind::QuotaExhausted,
                    "Claude usage limit reached for this login",
                )
            });
        }
        return with_status(ModelError {
            retry_after_ms: Some(RATE_LIMIT_FLOOR_MS),
            ..ModelError::transient(
                ErrorKind::RateLimited,
                "Claude rate limit",
                TransientCause::RateLimited,
            )
        });
    }
    if status == Some(404) || is("model_not_found") || is("not_found_error") {
        return with_status(ModelError {
            provider_code: Some("model_not_found".into()),
            ..ModelError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "{} isn't available to your Claude Code login.",
                    signals.model
                ),
            )
        });
    }
    if let Some(status) = status {
        let body = json!({"type": "error", "error": {"type": error_type, "message": text}});
        let mut error =
            ApiError::parse(status, body.to_string().as_bytes()).stream_error(started, scrub);
        error.status = Some(status);
        return Some((error, false));
    }
    if is("server_error") || is("overloaded_error") || (is("api_error") && category.is_some()) {
        let overloaded = is("overloaded_error");
        return Some((
            if started {
                ModelError::transient(
                    ErrorKind::UncertainResponse,
                    "Claude's stream failed with a server error",
                    TransientCause::StreamReset,
                )
            } else {
                ModelError::transient(
                    ErrorKind::Backend,
                    if overloaded {
                        "Claude is overloaded"
                    } else {
                        "Claude had a server error"
                    },
                    if overloaded {
                        TransientCause::Overloaded
                    } else {
                        TransientCause::ServerError
                    },
                )
            },
            false,
        ));
    }
    // Claude Code's own reason, with no HTTP status: one Quip doesn't
    // retry, shown by name.
    let reason = reason
        .filter(|reason| *reason != "api_error")
        .or(category)
        .unwrap_or("unknown");
    Some((
        ModelError {
            provider_code: provider_code(&scrub.scrub(reason)),
            ..ModelError::new(
                kind_after(ErrorKind::Transport),
                "Claude Code ended the request with an error",
            )
        },
        true,
    ))
}

/// Whether Claude Code's text names a plan's usage limit.
fn names_usage_limit(lower: &str) -> bool {
    [
        "usage limit",
        "limit reached",
        "limit will reset",
        "out of extra usage",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
}

/// An error frame's text blocks, joined.
fn frame_text(frame: &AssistantFrame) -> String {
    frame
        .blocks
        .iter()
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::claude_session::protocol::Frame;
    use serde_json::{Value, json};

    fn result(value: Value) -> ResultFrame {
        let mut value = value;
        value["type"] = json!("result");
        value["is_error"] = json!(true);
        match Frame::parse(value.to_string().as_bytes()) {
            Frame::Result(result) => result,
            other => panic!("{other:?}"),
        }
    }

    fn assistant(category: &str, status: Option<u16>, text: &str) -> AssistantFrame {
        let frame = json!({"type": "assistant", "error": category, "api_error_status": status,
            "message": {"model": "<synthetic>", "content": [{"type": "text", "text": text}]}});
        match Frame::parse(frame.to_string().as_bytes()) {
            Frame::Assistant(frame) => frame,
            other => panic!("{other:?}"),
        }
    }

    fn scrub() -> ProviderScrub {
        ProviderScrub::new(|text| text.replace("SECRET", "[redacted]"))
    }

    fn map(
        result: Option<&ResultFrame>,
        frame: Option<&AssistantFrame>,
        started: bool,
    ) -> (ModelError, bool) {
        map_with(result, frame, None, started)
    }

    fn map_with(
        result: Option<&ResultFrame>,
        frame: Option<&AssistantFrame>,
        rate_limit: Option<&RateLimitInfo>,
        started: bool,
    ) -> (ModelError, bool) {
        step_failure(
            &Signals {
                result,
                frame,
                rate_limit,
                started,
                initialized: true,
                model: "claude-opus-5-5",
            },
            &scrub(),
        )
        .unwrap()
    }

    fn api(status: u16, kind: &str, text: &str) -> ResultFrame {
        result(json!({"subtype": "success", "terminal_reason": "api_error",
            "api_error_status": status, "api_error_type": kind, "result": text}))
    }

    #[test]
    fn nothing_reported_is_no_error() {
        let ok =
            Frame::parse(br#"{"type":"result","is_error":false,"terminal_reason":"completed"}"#);
        let Frame::Result(ok) = ok else { panic!() };
        assert!(
            step_failure(
                &Signals {
                    result: Some(&ok),
                    ..Signals::default()
                },
                &scrub()
            )
            .is_none()
        );
    }

    #[test]
    fn a_startup_failure_is_retried_as_a_connection_failure() {
        let failed = result(json!({"subtype": "error_during_execution", "num_turns": 0,
            "errors": ["No conversation found at /SECRET"], "startup_failure_reason": "resume_target_not_found"}));
        let (error, drift) = step_failure(
            &Signals {
                result: Some(&failed),
                ..Signals::default()
            },
            &scrub(),
        )
        .unwrap();
        assert_eq!(error.kind, ErrorKind::Transport);
        assert_eq!(error.transient, Some(TransientCause::Connect));
        assert_eq!(
            error.provider_code.as_deref(),
            Some("resume_target_not_found")
        );
        assert!(!error.message.contains("SECRET"));
        assert!(!drift);
        // Without a reason, an error before init with no turn is one too.
        let bare = result(json!({"subtype": "error_during_execution", "num_turns": 0}));
        let (error, _) = step_failure(
            &Signals {
                result: Some(&bare),
                ..Signals::default()
            },
            &scrub(),
        )
        .unwrap();
        assert_eq!(error.transient, Some(TransientCause::Connect));
    }

    #[test]
    fn rate_limits_and_usage_limits() {
        let (limited, _) = map(
            Some(&api(429, "rate_limit_error", "slow down")),
            None,
            false,
        );
        assert_eq!(limited.kind, ErrorKind::RateLimited);
        assert_eq!(limited.transient, Some(TransientCause::RateLimited));
        assert_eq!(limited.retry_after_ms, Some(RATE_LIMIT_FLOOR_MS));
        assert_eq!(limited.status, Some(429));
        let usage = api(
            429,
            "rate_limit_error",
            "API Error: Request rejected (429) · You have reached your usage limit",
        );
        let (quota, _) = map(Some(&usage), None, false);
        assert_eq!(quota.kind, ErrorKind::QuotaExhausted);
        assert_eq!(quota.transient, None);
        let event = RateLimitInfo {
            status: Some("rejected".into()),
            resets_at_ms: Some(1_797_012_000_000),
            window: Some("five_hour".into()),
            utilization: Some(100),
        };
        let (quota, _) = map_with(
            Some(&api(429, "rate_limit_error", "slow down")),
            None,
            Some(&event),
            false,
        );
        assert_eq!(quota.kind, ErrorKind::QuotaExhausted);
        assert_eq!(quota.resets_at, Some(1_797_012_000_000));
    }

    #[test]
    fn overloaded_and_server_errors_are_retried() {
        let (overloaded, _) = map(
            Some(&api(529, "overloaded_error", "Overloaded")),
            None,
            false,
        );
        assert_eq!(overloaded.kind, ErrorKind::Backend);
        assert_eq!(overloaded.transient, Some(TransientCause::Overloaded));
        let (server, _) = map(
            Some(&api(500, "api_error", "Internal server error")),
            None,
            false,
        );
        assert_eq!(server.kind, ErrorKind::Backend);
        assert_eq!(server.transient, Some(TransientCause::ServerError));
        let (timeout, _) = map(Some(&api(504, "timeout_error", "")), None, false);
        assert_eq!(timeout.transient, Some(TransientCause::Timeout));
        // A server error without a status after output: only that request
        // is retried.
        let frame = assistant("server_error", None, "API Error: terminated");
        let (midstream, drift) = map(None, Some(&frame), true);
        assert_eq!(midstream.kind, ErrorKind::UncertainResponse);
        assert_eq!(midstream.transient, Some(TransientCause::StreamReset));
        assert!(!drift);
        let (before, _) = map(None, Some(&frame), false);
        assert_eq!(before.kind, ErrorKind::Backend);
        assert_eq!(before.transient, Some(TransientCause::ServerError));
    }

    #[test]
    fn signed_out_says_what_to_do() {
        for (result, frame) in [
            (
                Some(api(
                    401,
                    "authentication_error",
                    "Invalid API key · Fix external API key",
                )),
                None,
            ),
            (Some(api(403, "permission_error", "SECRET")), None),
            (
                None,
                Some(assistant(
                    "authentication_failed",
                    None,
                    "Not logged in · Please run /login",
                )),
            ),
            (None, Some(assistant("oauth_org_not_allowed", None, ""))),
            (None, Some(assistant("account_on_hold", None, ""))),
            (None, Some(assistant("verification_required", None, ""))),
        ] {
            let (error, _) = map(result.as_ref(), frame.as_ref(), false);
            assert_eq!(error.kind, ErrorKind::Authentication);
            assert_eq!(error.message, SIGNED_OUT);
            assert_eq!(error.transient, None);
            assert!(error.provider_code.is_some(), "{error:?}");
        }
        let (error, _) = map(
            Some(&api(401, "authentication_error", "Invalid API key")),
            None,
            false,
        );
        assert_eq!(error.provider_code.as_deref(), Some(NOT_SIGNED_IN));

        // A setup token or a forced credential: signing in doesn't help,
        // and `claude auth status` can't tell, so the daemon doesn't ask.
        for (kind, code, words) in [
            (
                LoginKind::SetupToken,
                "claude.session_token_refused",
                "claude setup-token",
            ),
            (
                LoginKind::Gateway,
                "claude.session_credential_refused",
                "gateway refused",
            ),
            (
                LoginKind::Direct,
                "claude.session_credential_refused",
                "transport = \"claude-session\"",
            ),
        ] {
            let mut refused = error.clone();
            assert!(!refused_login(&mut refused, Some(kind)));
            assert_eq!(refused.provider_code.as_deref(), Some(code));
            assert!(refused.message.contains(words), "{}", refused.message);
            assert_eq!(refused.kind, ErrorKind::Authentication);
        }
        // So does Claude Code's generic category; a narrower one stays.
        let (mut generic, _) = map(
            None,
            Some(&assistant("authentication_failed", None, "")),
            false,
        );
        assert!(!refused_login(&mut generic, Some(LoginKind::Direct)));
        assert_eq!(
            generic.provider_code.as_deref(),
            Some("claude.session_credential_refused")
        );
        let (mut held, _) = map(None, Some(&assistant("account_on_hold", None, "")), false);
        assert!(!refused_login(&mut held, Some(LoginKind::SetupToken)));
        assert_eq!(held.provider_code.as_deref(), Some("account_on_hold"));
        // Claude Code's own login keeps the sign-in guidance.
        for kind in [
            None,
            Some(LoginKind::Subscription),
            Some(LoginKind::KeychainKey),
        ] {
            let mut own = error.clone();
            assert!(refused_login(&mut own, kind));
            assert_eq!(own, error);
        }
    }

    #[test]
    fn billing_model_and_size_rows() {
        let (billing, _) = map(
            Some(&api(402, "billing_error", "Your credit balance is too low")),
            None,
            false,
        );
        assert_eq!(billing.kind, ErrorKind::QuotaExhausted);
        let (missing, _) = map(
            Some(&api(404, "not_found_error", "model: claude-opus-5-5")),
            None,
            false,
        );
        assert_eq!(missing.kind, ErrorKind::InvalidRequest);
        assert_eq!(
            missing.message,
            "claude-opus-5-5 isn't available to your Claude Code login."
        );
        assert_eq!(missing.provider_code.as_deref(), Some("model_not_found"));
        let too_long = result(
            json!({"terminal_reason": "prompt_too_long", "api_error_status": 400,
            "result": "Prompt is too long"}),
        );
        assert_eq!(
            map(Some(&too_long), None, false).0.kind,
            ErrorKind::ContextOverflow
        );
        let blocking = result(json!({"terminal_reason": "blocking_limit", "num_turns": 1}));
        assert_eq!(
            map(Some(&blocking), None, false).0.kind,
            ErrorKind::ContextOverflow
        );
        let image = result(json!({"terminal_reason": "image_error", "api_error_status": 413}));
        assert_eq!(
            map(Some(&image), None, false).0.kind,
            ErrorKind::LimitExceeded
        );
        let invalid = api(400, "invalid_request_error", "messages.0: bad SECRET");
        let (invalid, _) = map(Some(&invalid), None, false);
        assert_eq!(invalid.kind, ErrorKind::InvalidRequest);
        assert!(!invalid.message.contains("SECRET"), "{}", invalid.message);
        assert_eq!(invalid.transient, None);
    }

    /// Claude Code's own reasons fail without a retry, named, with a drift
    /// notice; after output the response is uncertain.
    #[test]
    fn unknown_reasons_are_drift() {
        for reason in [
            "rapid_refill_breaker",
            "malformed_tool_use_exhausted",
            "turn_setup_failed",
            "something_new",
        ] {
            let failed = result(json!({"terminal_reason": reason, "num_turns": 1}));
            let (error, drift) = map(Some(&failed), None, false);
            assert_eq!(error.kind, ErrorKind::Transport);
            assert_eq!(error.transient, None);
            assert_eq!(error.provider_code.as_deref(), Some(reason));
            assert!(drift);
            assert_eq!(
                map(Some(&failed), None, true).0.kind,
                ErrorKind::UncertainResponse
            );
        }
    }
}
