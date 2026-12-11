//! The capacity probe's fill-and-recall request and the oracles that send
//! it.
//!
//! A probe step fills the context with deterministic filler around four
//! markers, adds one image at the backend's largest size, and asks the model
//! to list the markers and then count. [`RecallPrompt`] sizes that request
//! with the backend's own token count, and an [`Oracle`] loads a probe engine
//! and sends it: [`crate::engine::omlx::OmlxOracle`] on a Mac and
//! [`crate::engine::llama::LlamaOracle`] on Linux. The codes the response
//! lists show whether the model still recalls the whole context, and the stream
//! timing gives client-side time to first token and decode rate even when
//! the backend reports no timings.
//!
//! Neither the prompt nor the response is kept or logged: an [`Answer`] holds
//! only whether the markers were recalled and numbers.
//!
//! While a probe measures, a [`Sampler`] watches the host and the probe
//! engine ([`sample`]), and the resource [`contract`] decides whether a probe
//! may start and when a step must stop. [`cost`] accounts for what loads cost
//! and how long a probe may take, on a [`Clock`] that tests control.
//!
//! A [`ProbeController`] runs one probe from the drain barrier to the
//! applied receipt, recording each phase in `probe-run.json`. Between
//! stopping production and relaunching it, a [`Measurement`]
//! ([`MacMeasurement`] or [`LinuxMeasurement`]) drives the pure
//! [`search`]es through [`ProbeEngines`] and a [`ProbeSampler`];
//! [`decision`] turns its result into the receipt and the report, and
//! [`recovery`] decides what daemon start does with a run that did not
//! finish.

mod clock;
pub mod contract;
pub mod controller;
pub mod cost;
pub mod decision;
mod image;
pub mod measure;
mod recall;
pub mod recovery;
pub mod sample;
pub mod search;
#[cfg(test)]
mod tests;

pub use clock::{Clock, ManualClock, SystemClock};
pub use contract::{
    Abort, AbortAction, GateFailure, GateRefusal, LinuxContract, LinuxWatch, MacBudget,
    MacContract, MacWatch, ProbeTrigger, linux_abort, linux_start_gate, mac_abort,
    mac_probe_budget, mac_start_gate,
};
pub use controller::{
    DEFAULT_PROBE_WAIT, ProbeController, ProbeHost, ProbeMode, ProbeOutcome, ProbeProgress,
    ProbeRequest, ProbeStartError, ProductionError,
};
pub use cost::{LoadCost, LoadCosts, LoadKind, LoadMeter, LoadPrediction, TimeBudget};
pub use decision::{Decision, MAX_METHOD_BYTES, decide, receipt_method};
pub use image::ProbeImage;
pub use measure::{
    DeferReason, EngineSpec, LinuxMeasurement, LinuxProbeInputs, Loaded, MacMeasurement,
    MacProbeInputs, MeasureContext, MeasureRecorder, Measured, Measurement, ProbeCancel,
    ProbeEngines, ProbeResult, ProbeSampler, ProbeSession, RecallSession, StartedEngine,
    StepProgress, Watched,
};
pub use recall::{
    CALIBRATION_SAMPLE_TOKENS, Calibration, MAX_SIZING_COUNTS, Markers, RECALL_OUTPUT_TOKENS,
    RecallPrompt, RecallSpec, SIZING_WINDOW_TOKENS,
};
pub use recovery::{RecoveryPlan, recover, recovery_plan};
pub use sample::{LinuxSample, LinuxSampler, MacSample, MacSampler, Sampler};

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

    /// Make the backend able to count the warmup's tokens before [`load`]
    /// gets it. llama.cpp's router counts only for a loaded model, so its
    /// oracle loads the model here and `load` continues with that load;
    /// oMLX counts without a loaded model and loads with the warmup.
    ///
    /// [`load`]: Oracle::load
    fn ready_to_count(&mut self) -> impl Future<Output = Result<(), OracleError>> + Send {
        async { Ok(()) }
    }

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
    /// The response's first four codes were the markers in order.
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

/// Why a probe did not use the GPU. Like every production load, a probe
/// never loads beside another compute job, never with less than 16 GiB of
/// system memory available, and never when the GPU visibly cannot hold the
/// model before any context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuRefusal {
    /// Compute processes outside the probe engine are on the GPU: the first
    /// one listed, with its GPU memory when the driver reports it, and how
    /// many there are.
    ForeignCompute {
        pid: u32,
        used_mib: Option<u64>,
        processes: usize,
    },
    /// The GPU's free memory is below the weights, the projector, a fixed
    /// overhead and the reserve. The context's own size is the probe's to
    /// measure, so it is not part of the need.
    InsufficientVram { free_mib: u64, need_mib: u64 },
    /// `MemAvailable` is below 16 GiB.
    HostMemory { available_mib: u64 },
    /// The GPU's memory and compute processes could not be read.
    Unreadable,
}

impl std::fmt::Display for GpuRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use super::grouped;
        match *self {
            Self::ForeignCompute {
                pid,
                used_mib,
                processes,
            } => {
                write!(formatter, "process {pid} is using the GPU")?;
                if let Some(used) = used_mib {
                    write!(formatter, " ({} MiB)", grouped(used))?;
                }
                match processes.saturating_sub(1) {
                    0 => {}
                    1 => formatter.write_str(", and 1 more compute process")?,
                    more => write!(formatter, ", and {more} more compute processes")?,
                }
                Ok(())
            }
            Self::InsufficientVram { free_mib, need_mib } => write!(
                formatter,
                "the GPU has {} MiB free; the model needs at least {} MiB before its context",
                grouped(free_mib),
                grouped(need_mib)
            ),
            Self::HostMemory { available_mib } => write!(
                formatter,
                "{} MiB of system memory is available; llama.cpp needs 16 GiB",
                grouped(available_mib)
            ),
            Self::Unreadable => {
                formatter.write_str("Quip could not read the GPU's memory and compute processes")
            }
        }
    }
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
    #[error("the probe did not load the model: {0}")]
    Gpu(GpuRefusal),
    /// A split load fit only after llama.cpp turned pipeline parallelism
    /// off, which counts as a load that did not fit (design section 2.6).
    #[error(
        "llama.cpp turned pipeline parallelism off for the load because its compute buffers did \
         not fit with it on"
    )]
    PipelineFellBack,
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

/// Keeps only a model error's kind and HTTP status. A backend's own words,
/// such as a traceback or a validation error, can echo the request and its
/// system prompt, which may hold project context, so they never reach a
/// probe record (design section 8.7).
impl From<ModelError> for OracleError {
    fn from(error: ModelError) -> Self {
        let status = error
            .status
            .map(|status| format!(" (HTTP {status})"))
            .unwrap_or_default();
        let what = match error.kind {
            ErrorKind::MemoryAdmission => {
                return Self::OutOfMemory(match error.status {
                    Some(status) => format!("HTTP {status}"),
                    None => "during the response".into(),
                });
            }
            ErrorKind::Transport | ErrorKind::UncertainResponse => return Self::Disconnected,
            ErrorKind::Cancelled => return Self::Cancelled,
            ErrorKind::Unsupported => "an unsupported request",
            ErrorKind::ContextOverflow => "a context overflow",
            ErrorKind::InvalidRequest => "an invalid request",
            ErrorKind::Authentication => "an authentication failure",
            ErrorKind::QuotaExhausted => "an exhausted quota",
            ErrorKind::Refused => "a refusal",
            ErrorKind::RateLimited => "rate limiting",
            ErrorKind::Truncated => "a truncated response",
            ErrorKind::Protocol => "a protocol error",
            ErrorKind::LimitExceeded => "a response over its size limit",
            ErrorKind::Backend => "an error",
        };
        Self::Backend(format!("the backend reported {what}{status}"))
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
