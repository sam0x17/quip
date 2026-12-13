//! Automatic model-retry state shared by the journal, executor, and clients.
//!
//! Only a failed model request is ever retried. The record never authorizes a
//! tool: partial output of a failed attempt stays non-executable history.

use crate::TimestampMs;
use serde::{Deserialize, Serialize};

/// Longest diagnostic kept in a retry record or a failed-attempt node.
pub const MAX_RETRY_ERROR_BYTES: usize = 1024;
/// Longest provider code a failed attempt keeps.
pub const MAX_PROVIDER_CODE_CHARS: usize = 64;
/// Most retries one model request may schedule.
pub const MAX_MODEL_RETRIES: u32 = 10;
/// Longest backoff one retry may schedule.
pub const MAX_RETRY_DELAY_MS: u64 = 600_000;
/// Shortest backoff after an [`TransientCause::Overloaded`] failure, still
/// capped by the policy's longest delay.
pub const OVERLOADED_RETRY_FLOOR_MS: u64 = 5_000;

/// Why a failed model request may be retried. Set where the failure is observed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransientCause {
    /// Refused, reset, or unresolved before any response.
    Connect,
    /// Response headers or stream inactivity exceeded the read timeout, or
    /// the server answered 408 Request Timeout.
    Timeout,
    /// The transport failed after response bytes arrived.
    StreamReset,
    /// The stream ended without its completion marker.
    StreamTruncated,
    /// A retryable 5xx status or a status-less server error.
    ServerError,
    /// The engine is loading the model.
    EngineBusy,
    /// A rate limit without quota or billing wording.
    RateLimited,
    /// The provider finished the stream with an error reason.
    ProviderFinishError,
    /// The provider is overloaded (Anthropic 529 `overloaded_error`). The
    /// executor waits at least [`OVERLOADED_RETRY_FLOOR_MS`] before retrying.
    /// A client older than this cause reads it as [`Self::Unknown`].
    Overloaded,
    /// The engine had too little memory free to load or keep the model, as
    /// oMLX's 507 says while other processes hold memory. That passes, and
    /// a shorter prompt would not help, so the request waits and is sent
    /// again instead of compacting. A client older than this cause reads it
    /// as [`Self::Unknown`].
    Memory,
    /// A cause written by a newer Quip.
    #[serde(other)]
    Unknown,
}

/// What a client says while a request waits out a
/// [`TransientCause::Memory`] refusal: `Waiting for memory`, with the
/// model's size and the memory the engine may use now when `error` gives
/// them as oMLX words its refusal, "Model 'm' (60.68GB) does not fit under
/// the dynamic memory ceiling (35.73GB)".
pub fn memory_wait_label(error: &str) -> String {
    let figures = error
        .split_once(" does not fit under the ")
        .and_then(|(model, rest)| {
            let needed = model.rsplit_once('(')?.1.strip_suffix(')')?;
            let free = rest.split_once('(')?.1.split_once(')')?.0;
            Some((needed, free))
        });
    match figures {
        Some((needed, free)) => {
            format!("Waiting for memory: the model needs {needed}, and {free} is available")
        }
        None => "Waiting for memory".into(),
    }
}

#[cfg(test)]
mod memory_tests {
    use super::*;

    #[test]
    fn a_memory_wait_names_the_figures_omlx_gives() {
        assert_eq!(
            memory_wait_label(
                "Model 'qwen4-abliterated-instance-1' (60.68GB) does not fit under the dynamic memory ceiling (35.73GB). Close other apps to free RAM (macOS and other apps leave oMLX 35.72GB of the 125.44GB static cap), or use a smaller model."
            ),
            "Waiting for memory: the model needs 60.68GB, and 35.73GB is available"
        );
        assert_eq!(
            memory_wait_label("Model 'qwen' ran out of GPU memory while loading"),
            "Waiting for memory"
        );
        assert_eq!(memory_wait_label(""), "Waiting for memory");
    }
}

/// Automatic retry state for the run's pending model request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRetry {
    /// Retries scheduled for the current request; 0 when none were scheduled.
    pub attempt: u32,
    /// Policy ceiling sampled at the latest update (upstream `maxAttempts`). A
    /// final failure may record a ceiling below `attempt` when the policy was
    /// lowered or disabled during the retried request.
    pub max_attempts: u32,
    /// Cause of the latest failure; `None` when that failure was not transient.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<TransientCause>,
    /// Latest sanitized diagnostic, at most [`MAX_RETRY_ERROR_BYTES`].
    pub error: String,
    pub status: ModelRetryStatus,
}

impl ModelRetry {
    /// The server deadline for retrying the work in a new goal attempt.
    pub fn retry_not_before(&self) -> Option<TimestampMs> {
        match self.status {
            ModelRetryStatus::Failed {
                final_transient: true,
                retry_not_before,
            } => retry_not_before,
            _ => None,
        }
    }

    /// A scheduled backoff or a retried request in progress.
    pub fn is_live(&self) -> bool {
        matches!(
            self.status,
            ModelRetryStatus::Scheduled { .. } | ModelRetryStatus::Requesting { .. }
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ModelRetryStatus {
    /// Backoff with no inference permit. The run is `Waiting`.
    Scheduled {
        delay_ms: u64,
        scheduled_at: TimestampMs,
        /// Clients render the countdown from this daemon timestamp.
        eligible_at: TimestampMs,
    },
    /// The retried request is queued or streaming. The run is `Running`.
    Requesting { started_at: TimestampMs },
    /// No accepted response. The run is `Blocked`, or `Paused` under a stop or
    /// pause override. `final_transient` says whether the last failure was.
    Failed {
        final_transient: bool,
        /// Earliest next goal request after a final transient failure. Stamped
        /// by the journal so restarting the daemon never adds the delay again.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_not_before: Option<TimestampMs>,
    },
    /// Cancelled during the backoff or the retried request. The run is `Paused`.
    Cancelled,
    /// The daemon stopped while the retry was live. The run is `Interrupted`.
    Interrupted,
    /// A status written by a newer Quip.
    #[serde(other)]
    Unknown,
}

/// The executor's changes to [`Run::model_retry`](crate::Run::model_retry).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ModelRetryUpdate {
    /// `Running` to `Waiting` in the same epoch. The journal stamps
    /// `scheduled_at` with its clock and `eligible_at = scheduled_at + delay_ms`.
    Schedule {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        cause: TransientCause,
        error: String,
    },
    /// `Waiting` (scheduled) to `Running` (requesting) in the same epoch.
    Begin,
    /// Clear the record after an accepted response. A no-op without one.
    Succeeded,
    /// Record the final failure and block the run with `SetRunState` semantics.
    Fail {
        /// The final response's bounded Retry-After, in milliseconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_ms: Option<u64>,
        attempt: u32,
        max_attempts: u32,
        cause: Option<TransientCause>,
        error: String,
        reason: String,
    },
}

/// Typed classification of a failed model attempt kept as visible history.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptFailure {
    /// The sanitized diagnostic, at most [`MAX_RETRY_ERROR_BYTES`].
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<TransientCause>,
    /// The retry this failure scheduled, if any (upstream `auto_retry_start.attempt`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_attempt: Option<u32>,
    /// The HTTP status of the error response, when there was one. Omitted
    /// when unknown, so older readers ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// The provider's own error type or code, scrubbed, such as Claude's
    /// `overloaded_error`. The journal keeps only one that
    /// [`is_provider_code`] accepts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_code: Option<String>,
}

/// Whether `code` is fit to keep and show as a provider code: at most
/// [`MAX_PROVIDER_CODE_CHARS`] printable ASCII characters, without spaces,
/// quotes or backslashes.
pub fn is_provider_code(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= MAX_PROVIDER_CODE_CHARS
        && code
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'\\'))
}

/// Shorten a diagnostic to [`MAX_RETRY_ERROR_BYTES`] on a character boundary.
pub fn bound_retry_error(message: &str) -> String {
    let mut end = message.len().min(MAX_RETRY_ERROR_BYTES);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    message[..end].to_owned()
}
