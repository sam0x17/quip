//! The capacity probe's fill-and-recall request and the oracles that send
//! it.
//!
//! A probe step fills the context with deterministic filler around four
//! markers, adds one image at the backend's largest size, and asks the model
//! to list the markers and then count. [`RecallPrompt`] sizes that request
//! with the backend's own token count, and an [`Oracle`] loads a probe engine
//! and sends it: [`crate::engine::omlx::OmlxOracle`] on a Mac and
//! [`crate::engine::llama::LlamaOracle`] on Linux. The response's first line
//! shows whether the model still recalls the whole context, and the stream
//! timing gives client-side time to first token and decode rate even when
//! the backend reports no timings.
//!
//! Neither the prompt nor the response is kept or logged: an [`Answer`] holds
//! only whether the markers were recalled and numbers.

mod image;
mod recall;
#[cfg(test)]
mod tests;

pub use image::ProbeImage;
pub use recall::{
    CALIBRATION_SAMPLE_TOKENS, Calibration, MAX_SIZING_COUNTS, Markers, RECALL_OUTPUT_TOKENS,
    RecallPrompt, RecallSpec, SIZING_WINDOW_TOKENS,
};

use quip_models::{ErrorKind, FinishReason, ModelError, ModelEvent, OpenAiProvider};
use std::{
    future::Future,
    time::{Duration, Instant},
};

/// A probe engine that loads its model and answers recall prompts.
pub trait Oracle {
    /// What the backend reports about a load.
    type Load;

    /// The provider that sizes and sends this engine's prompts.
    fn provider(&self) -> &OpenAiProvider;

    /// Load the model and answer `warmup`, a short prompt of production
    /// shape, which also absorbs the one-time memory growth of a new request
    /// shape.
    fn load(
        &mut self,
        warmup: &RecallPrompt,
    ) -> impl Future<Output = Result<Self::Load, OracleError>> + Send;

    /// Send `prompt` and read the whole response.
    fn ask(
        &mut self,
        prompt: &RecallPrompt,
    ) -> impl Future<Output = Result<Answer, OracleError>> + Send;
}

/// What one recall request measured. It holds no prompt or response text.
#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    /// The response's first line listed the four markers in order.
    pub recalled: bool,
    /// The backend finished with a stop or a length limit, not an error or a
    /// filter.
    pub complete: bool,
    /// The prompt tokens the backend reported, when it reported any.
    pub prompt_tokens: Option<u64>,
    /// The prompt's size by the backend's token count when it was sized.
    pub counted_tokens: u64,
    /// The generated tokens the backend reported, when it reported any.
    pub output_tokens: Option<u64>,
    /// From sending the request to the first generated token.
    pub first_token: Option<Duration>,
    /// From sending the request to the end of the response.
    pub elapsed: Duration,
}

impl Answer {
    /// Whether the backend processed exactly the counted prompt.
    pub fn prompt_confirmed(&self) -> bool {
        self.prompt_tokens == Some(self.counted_tokens)
    }

    /// Generated tokens per second after the first, timed by the client.
    pub fn decode_tokens_per_second(&self) -> Option<f64> {
        let tokens = self.output_tokens.filter(|tokens| *tokens > 1)?;
        let decoding = self.elapsed.checked_sub(self.first_token?)?;
        (!decoding.is_zero()).then(|| (tokens - 1) as f64 / decoding.as_secs_f64())
    }

    /// A complete response that recalled the markers of exactly the counted
    /// prompt. The decode floor and the resource contract are the caller's
    /// to check.
    pub fn passed(&self) -> bool {
        self.complete && self.recalled && self.prompt_confirmed()
    }
}

/// The numbers a backend's memory guard sent when it refused a prompt or
/// stopped a prefill. The figures from the guard's message are rounded to
/// hundredths of a GiB.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GuardRejection {
    /// The guard stopped a prefill it had admitted, instead of refusing the
    /// prompt up front.
    pub aborted: bool,
    /// The guard's estimate of the request's peak memory.
    pub estimated_bytes: Option<u64>,
    /// The most the guard admits: the dynamic ceiling less a safety margin.
    pub limit_bytes: Option<u64>,
    /// The backend's memory when the guard decided.
    pub current_bytes: Option<u64>,
    /// The guard's KV cache and attention estimate for the prompt.
    pub kv_bytes: Option<u64>,
    /// The guard's dynamic ceiling.
    pub ceiling_bytes: Option<u64>,
    /// The safety margin below the ceiling.
    pub margin_bytes: Option<u64>,
}

/// Why a load or a recall request gave no answer. Messages carry no prompt,
/// response or backend output.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum OracleError {
    #[error("the backend's memory guard refused the prompt")]
    Guard(GuardRejection),
    #[error("the backend ran out of memory: {0}")]
    OutOfMemory(String),
    #[error("the model's llama.cpp worker exited with code {exit_code} while it loaded")]
    LoadFailed { exit_code: i32 },
    #[error("the model's llama.cpp worker exited with code {exit_code} during the request")]
    WorkerExited { exit_code: i32 },
    #[error("{message}")]
    Placement {
        facts: super::PlacementFacts,
        message: String,
    },
    #[error("the backend unloaded the model")]
    Evicted,
    #[error("the connection to the probe engine closed before the response finished")]
    Disconnected,
    #[error("the request was cancelled")]
    Cancelled,
    #[error("the backend did not finish loading the model within {seconds} seconds")]
    LoadTimeout { seconds: u64 },
    #[error(
        "the prompt could not be sized to {target} tokens: the backend counted {counted} after \
         {counts} counts"
    )]
    Sizing {
        target: u64,
        counted: u64,
        counts: u32,
    },
    #[error("{0}")]
    Backend(String),
}

impl From<ModelError> for OracleError {
    fn from(error: ModelError) -> Self {
        match error.kind {
            ErrorKind::MemoryAdmission => Self::OutOfMemory(error.message),
            ErrorKind::Transport | ErrorKind::UncertainResponse => Self::Disconnected,
            ErrorKind::Cancelled => Self::Cancelled,
            _ => Self::Backend(error.message),
        }
    }
}

/// Send `prompt` through `provider` and read the response, timing the first
/// generated token on the client.
pub(crate) async fn collect(
    provider: &OpenAiProvider,
    prompt: &RecallPrompt,
) -> Result<Answer, ModelError> {
    let started = Instant::now();
    let mut stream = provider.stream(prompt.request()).await?;
    let mut first_token = None;
    loop {
        match stream.next_event().await {
            Ok(Some(ModelEvent::Text(text) | ModelEvent::Thinking(text))) if !text.is_empty() => {
                first_token.get_or_insert_with(|| started.elapsed());
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            // The provider refuses a response cut at its output limit, which
            // is how every probe response ends once the model keeps counting.
            Err(error)
                if error.kind == ErrorKind::Truncated
                    && stream.partial().finish_reason == Some(FinishReason::Length) =>
            {
                break;
            }
            Err(error) => return Err(error),
        }
    }
    let elapsed = started.elapsed();
    let response = stream.partial();
    let reported = |tokens: u64| (tokens > 0).then_some(tokens);
    Ok(Answer {
        recalled: prompt.recalled(&response.text),
        complete: matches!(
            response.finish_reason,
            Some(FinishReason::Stop | FinishReason::Length)
        ),
        prompt_tokens: reported(response.usage.input),
        counted_tokens: prompt.counted_tokens(),
        output_tokens: reported(response.usage.output),
        first_token,
        elapsed,
    })
}
