//! Automatic retry of a transient model failure.
//!
//! Only the failed model request is retried, never a response whose tool calls
//! were accepted. Before the backoff the executor releases its inference
//! permit, gate lease and engine route, journals the schedule, and then keeps
//! the failed attempt as non-executable history that names the retry only if
//! the journal accepted it. After the wait it re-enters normal dispatch: it
//! routes again, queues behind other work and rechecks the host before the
//! retried request.

use super::*;
use std::time::Duration;

/// The reason a run pauses when its backoff is cancelled (upstream `finalError`).
pub const RETRY_CANCELLED_REASON: &str = "Retry cancelled";

/// The reason a run blocks when the journal refuses a retry because a tool of
/// the run is unsettled.
const UNSETTLED_TOOL_REASON: &str =
    "a model retry cannot be scheduled while a tool of this run is unsettled";

/// The agent-level `retry.*` settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryPolicy {
    pub enabled: bool,
    /// Retries per failed request. At most [`MAX_MODEL_RETRIES`] are used.
    pub max_retries: u32,
    /// The first backoff; each later one doubles it.
    pub base_delay_ms: u64,
    /// The longest backoff, including a server's `Retry-After`.
    pub max_delay_ms: u64,
}

impl RetryPolicy {
    /// The baseline of the earlier install: two retries, after 2 s and 4 s.
    pub const BASELINE: Self = Self {
        enabled: true,
        max_retries: 2,
        base_delay_ms: 2_000,
        max_delay_ms: 10_000,
    };

    /// No automatic retry. An executor without a policy uses it.
    pub const DISABLED: Self = Self {
        enabled: false,
        max_retries: 0,
        ..Self::BASELINE
    };

    /// Retries this policy allows for one request (upstream `maxAttempts`).
    pub fn ceiling(&self) -> u32 {
        if self.enabled {
            self.max_retries.min(MAX_MODEL_RETRIES)
        } else {
            0
        }
    }

    /// The upstream `retryDelayMs`, `min(base * 2^(attempt - 1), max)`, raised to the
    /// server's `Retry-After` and capped at `max_delay_ms` and the journal's
    /// ten minutes. It saturates instead of overflowing.
    pub fn delay_ms(&self, attempt: u32, retry_after_ms: Option<u64>) -> u64 {
        let factor = 1_u64
            .checked_shl(attempt.saturating_sub(1))
            .unwrap_or(u64::MAX);
        self.base_delay_ms
            .saturating_mul(factor)
            .max(retry_after_ms.unwrap_or(0))
            .min(self.max_delay_ms)
            .min(MAX_RETRY_DELAY_MS)
    }
}

/// Waits out a retry backoff. Without one the executor sleeps on Tokio's
/// monotonic clock. A test clock can record the requested delays and return at
/// once, so loopback HTTP keeps real time.
pub trait RetryClock: Send + Sync {
    fn sleep(&self, delay: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

/// Guidance for the next request only. A rejected response supplies no
/// instructions or arguments to the next generation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Correction {
    Cutoff,
    ThinkingOnly,
    Empty,
    MissingReply,
    Oversized,
    Malformed,
}

impl Correction {
    pub(super) fn guidance(self, output_retries: u32) -> &'static str {
        match self {
            Self::MissingReply => {
                "Quip discarded your reply and ran none of its tools. Address the user or the review in one visible sentence, then call any needed tools in the same response."
            }
            Self::Oversized => {
                "The tool arguments were too large to save. Quip ran none of those calls. Check prior results. Reply briefly before acting, then make one small tool call. Split large writes into short, targeted edits."
            }
            Self::Malformed => {
                "A tool call had invalid arguments. Quip ran none of those calls. Check prior results. Reply briefly before acting, then send one tool call with a valid JSON object matching its schema."
            }
            Self::ThinkingOnly => {
                "Your last response ended before an answer or tool call. Check prior results before repeating work. Give a short answer or take one small step with a tool now."
            }
            Self::Empty => {
                "Your last reply was empty. Continue the task with a short answer or one tool call. Check existing results before repeating any work."
            }
            Self::Cutoff if output_retries >= 2 => {
                "Take the smallest possible next step now. Quip discarded the unfinished reply and ran none of its tool calls. Check prior results. Use one short tool call or give a concise answer. Make only a small, targeted edit at a time."
            }
            Self::Cutoff => {
                "Quip discarded the unfinished response and ran none of its tool calls. Work in smaller steps. Check prior results before repeating work. Split large writes into a short initial file and small follow-up edits. For existing files, edit only the section that needs to change. Keep each response brief."
            }
        }
    }
}

/// Retry state of the pending model request. An accepted response resets it.
#[derive(Debug, Default)]
pub(super) struct RequestRetry {
    /// Retries already scheduled for this request.
    pub attempt: u32,
    /// Pool failures share a limit of two exclusive retries, including
    /// failures during an in-turn summary.
    pub pool_retries: u32,
    /// One compaction per prompt, kept across retries of the same input.
    /// Spent when a compaction commits, or when the threshold check finds
    /// nothing to remove; the other sites block when nothing can be removed.
    /// A transient summary failure leaves it unspent, so the retried request
    /// plans compaction again.
    pub recovered_capacity: bool,
    /// A generation reported the request over capacity and the compaction it
    /// started failed transiently. The retried request compacts before it is
    /// sent, so a request known to overflow is not generated again. With
    /// automatic compaction off the overflow blocks instead, so this stays
    /// unset.
    pub compact_first: bool,
    /// The inference gate heard of a capacity error for this request. It
    /// hears of the first only, so the smaller request after a capacity
    /// compaction, or a retry of the same request, never counts as a second.
    pub reported_capacity: bool,
    /// A retried request is in flight; its accepted response clears the record.
    pub live: bool,
}

/// Only a confirmed end of generation permits immediate correction and
/// release of the worker. A partial tool fragment alone proves neither.
pub(super) fn completed_rejection(error: &ModelError, partial: &PartialResponse) -> bool {
    matches!(
        (error.kind, &partial.finish_reason),
        (
            ErrorKind::MalformedToolArguments,
            Some(quip_models::FinishReason::ToolCalls)
        ) | (
            ErrorKind::Truncated,
            Some(quip_models::FinishReason::Length)
        )
    )
}

impl RequestRetry {
    /// Newly committed input can push an already compacted prompt over
    /// capacity. Give the larger prompt one compaction without renewing
    /// retry limits or reporting the same capacity issue twice.
    pub(super) fn input_appended(&mut self) {
        self.recovered_capacity = false;
    }

    /// A validated length stop or a completed response with malformed
    /// arguments leaves the entire response unaccepted, even when other
    /// tool calls are valid. Never infer completion from a partial call.
    pub(super) fn can_correct_response(
        &self,
        error: &ModelError,
        partial: &PartialResponse,
        goal_attempt: bool,
        output_retries: u32,
        policy: impl FnOnce() -> RetryPolicy,
    ) -> bool {
        completed_rejection(error, partial)
            && self.can_retry_output(goal_attempt, output_retries, policy)
    }

    pub(super) fn can_retry_output(
        &self,
        goal_attempt: bool,
        output_retries: u32,
        policy: impl FnOnce() -> RetryPolicy,
    ) -> bool {
        output_retries < 2
            && (goal_attempt || self.attempt.saturating_add(output_retries) < policy().ceiling())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Decision {
    Retry {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
    },
    Final {
        max_attempts: u32,
    },
}

/// Retry a transient failure while the sampled policy allows another attempt.
/// An overloaded provider waits at least [`OVERLOADED_RETRY_FLOOR_MS`], which
/// acts like a `Retry-After`: a floor still capped by `max_delay_ms`.
pub(super) fn decide(policy: RetryPolicy, request: &RequestRetry, error: &ModelError) -> Decision {
    let max_attempts = policy.ceiling();
    let floor_ms = match error.transient {
        Some(TransientCause::Overloaded) => Some(
            error
                .retry_after_ms
                .unwrap_or(0)
                .max(OVERLOADED_RETRY_FLOOR_MS),
        ),
        // A gateway may return 503 when every upstream is throttled.
        // Space these retries out without assuming the user's quota is
        // exhausted or changing the configured attempt and delay limits.
        Some(TransientCause::ServerError)
            if error.status == Some(503)
                && error.provider_code.as_deref() == Some("service_unavailable_error") =>
        {
            let floor = if request.attempt == 0 {
                OVERLOADED_RETRY_FLOOR_MS
            } else {
                2 * OVERLOADED_RETRY_FLOOR_MS
            };
            Some(error.retry_after_ms.unwrap_or(0).max(floor))
        }
        _ => error.retry_after_ms,
    };
    // A server that asks for a longer wait than the policy allows is not
    // retried early: the failure is final at once.
    if error
        .retry_after_ms
        .is_some_and(|delay| delay > policy.max_delay_ms)
    {
        return Decision::Final { max_attempts };
    }
    match request.attempt.checked_add(1) {
        Some(attempt) if error.is_transient() && attempt <= max_attempts => Decision::Retry {
            attempt,
            max_attempts,
            delay_ms: policy.delay_ms(attempt, floor_ms),
        },
        _ => Decision::Final { max_attempts },
    }
}

/// A model request that failed and is not a cancellation.
pub(super) struct ModelFailure {
    pub error: ModelError,
    /// The run's block reason if the failure is final.
    pub reason: String,
}

impl Executor {
    /// The live policy, sampled at each failure, as settings are read.
    pub(super) fn sample_retry_policy(&self) -> RetryPolicy {
        self.retry_policy
            .as_ref()
            .map_or(RetryPolicy::DISABLED, |sample| sample())
    }

    /// Journal the backoff. The caller keeps the failed attempt afterwards, so
    /// the attempt names only a retry the journal accepted. `Some` is a
    /// refusal the run stops for; any other refusal is an error.
    pub(super) async fn schedule_retry(
        &self,
        lease: RunLease,
        (attempt, max_attempts, delay_ms): (u32, u32, u64),
        failure: &ModelFailure,
    ) -> Result<Option<Refusal>, ExecutorError> {
        let Some(cause) = failure.error.transient else {
            return Err(ExecutorError::Invariant(
                "only a transient model failure can be retried".into(),
            ));
        };
        let update = ModelRetryUpdate::Schedule {
            attempt,
            max_attempts,
            delay_ms,
            cause,
            error: bound_retry_error(&failure.error.message),
        };
        match self
            .command(Command::RecordModelRetry { lease, update })
            .await
        {
            Ok(_) => Ok(None),
            Err(_) if self.pause_pending(lease).await? => Ok(Some(Refusal::Pause)),
            // Calls are minted only for an accepted response, and each one
            // settles before the next request, so the journal's R2 check
            // should never refuse. If it does, the run blocks with a reason.
            Err(_) if self.has_unsettled_tool(lease.run_id).await? => {
                Ok(Some(Refusal::UnsettledTool))
            }
            Err(error) => Err(error),
        }
    }

    /// Wait out a scheduled backoff without an inference permit, gate lease or
    /// engine route, and journal the retried request. `None` means dispatch
    /// continues. A withdrawn engine generation ends the wait early; dispatch
    /// then routes again and blocks only if no engine is available. `stop` is
    /// the run's boundary-pause token, a child of `cancellation`: a boundary
    /// pause ends the wait too, and the run pauses with no retried request.
    pub(super) async fn back_off(
        &self,
        lease: RunLease,
        delay_ms: u64,
        (cancellation, stop, revoked): (&Cancellation, &Cancellation, Option<Cancellation>),
        progress: &mut Progress,
    ) -> Result<Option<TurnOutcome>, ExecutorError> {
        progress.phase(TurnPhase::WaitingForModel);
        let delay = Duration::from_millis(delay_ms);
        let sleep = match &self.retry_clock {
            Some(clock) => clock.sleep(delay),
            None => Box::pin(tokio::time::sleep(delay)),
        };
        let wait = perf::span(perf::Kind::RetryWait);
        tokio::select! {
            biased;
            _ = stop.cancelled() => {}
            _ = wait_for_engine_revoke(revoked.as_ref()) => {}
            _ = sleep => {}
        }
        wait.end(!stop.is_cancelled() && !revoked.as_ref().is_some_and(Cancellation::is_cancelled));
        if cancellation.is_cancelled() {
            return self.pause(lease, RETRY_CANCELLED_REASON).await.map(Some);
        }
        if stop.is_cancelled() {
            return self.pause(lease, BOUNDARY_PAUSE).await.map(Some);
        }
        match self
            .command(Command::RecordModelRetry {
                lease,
                update: ModelRetryUpdate::Begin,
            })
            .await
        {
            Ok(_) => Ok(None),
            Err(_) if self.pause_pending(lease).await? => {
                Refusal::Pause.stop(self, lease).await.map(Some)
            }
            Err(error) => Err(error),
        }
    }

    /// Record the final failure of the pending request. A transient one keeps
    /// its cause, even with retry disabled, so goal accounting can tell it
    /// from a lasting failure. A lasting one after a retry marks the retry
    /// failed with no cause. Either way the record keeps the bare diagnostic,
    /// as a failed attempt does, while the run's reason has the error kind. A
    /// lasting failure with no retry blocks the run and leaves no record.
    pub(super) async fn fail_request(
        &self,
        lease: RunLease,
        request: &RequestRetry,
        max_attempts: u32,
        failure: ModelFailure,
    ) -> Result<TurnOutcome, ExecutorError> {
        let ModelFailure { error, reason } = failure;
        if error.transient.is_none() && !request.live {
            return self.block(lease, reason).await;
        }
        self.settle_memory().await;
        self.command(Command::RecordModelRetry {
            lease,
            update: ModelRetryUpdate::Fail {
                retry_after_ms: error
                    .transient
                    .and(error.retry_after_ms)
                    .filter(|ms| *ms > 0)
                    .map(|ms| ms.min(MAX_RETRY_DELAY_MS)),
                attempt: request.attempt,
                max_attempts,
                cause: error.transient,
                error: bound_retry_error(&error.message),
                reason: reason.clone(),
            },
        })
        .await?;
        Ok(TurnOutcome::Blocked { reason })
    }

    /// The journal refuses a backoff or a retried request once a pause is
    /// requested, as it refuses `PrepareTool` and `StartTool`. The executor
    /// then pauses, from a running or a waiting run.
    async fn pause_pending(&self, lease: RunLease) -> Result<bool, ExecutorError> {
        let run = self.journal.get_run(lease.run_id).await?;
        Ok(run.lease() == lease
            && matches!(run.state, RunState::Running | RunState::Waiting)
            && run.pause_requested)
    }

    async fn has_unsettled_tool(&self, run: RunId) -> Result<bool, ExecutorError> {
        let mut after = None;
        loop {
            let page = self
                .journal
                .list_run_tools(run, after, MAX_QUERY_ITEMS)
                .await?;
            let Some(last) = page.last() else {
                return Ok(false);
            };
            if page.iter().any(|tool| tool.state != ToolState::Settled) {
                return Ok(true);
            }
            after = Some(last.id);
        }
    }
}

/// A journal refusal of a retry that stops the run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refusal {
    /// A pause request is pending.
    Pause,
    /// A tool of the run is unsettled, which R2 forbids before a retry.
    UnsettledTool,
}

impl Refusal {
    pub(super) async fn stop(
        self,
        executor: &Executor,
        lease: RunLease,
    ) -> Result<TurnOutcome, ExecutorError> {
        match self {
            Self::Pause => executor.pause(lease, "user requested pause").await,
            Self::UnsettledTool => executor.block(lease, UNSETTLED_TOOL_REASON).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cutoff_after_thinking_and_visible_text_spends_the_shared_retry_budget() {
        let cutoff = ModelError::new(ErrorKind::Truncated, "output limit");
        let draft = PartialResponse {
            thinking: "unfinished reasoning".into(),
            text: "The first change is".into(),
            finish_reason: Some(quip_models::FinishReason::Length),
            ..Default::default()
        };
        let allowed = |attempt, output_retries, policy| {
            RequestRetry {
                attempt,
                ..Default::default()
            }
            .can_correct_response(&cutoff, &draft, false, output_retries, || policy)
        };
        assert!(allowed(0, 0, RetryPolicy::BASELINE));
        assert!(allowed(0, 1, RetryPolicy::BASELINE));
        assert!(!allowed(1, 1, RetryPolicy::BASELINE));
        assert!(!allowed(0, 0, RetryPolicy::DISABLED));
        assert!(!allowed(
            0,
            2,
            RetryPolicy {
                max_retries: 5,
                ..RetryPolicy::BASELINE
            }
        ));
    }

    #[test]
    fn ordinary_output_recovery_requires_a_confirmed_length_stop_even_with_a_tool_fragment() {
        let retry = RequestRetry::default();
        let allowed = |kind, partial: &PartialResponse| {
            retry.can_correct_response(
                &ModelError::new(kind, "interrupted"),
                partial,
                false,
                0,
                || RetryPolicy::BASELINE,
            )
        };
        let mut draft = PartialResponse {
            text: "unfinished".into(),
            finish_reason: Some(quip_models::FinishReason::Length),
            ..Default::default()
        };
        assert!(allowed(ErrorKind::Truncated, &draft));
        assert!(!allowed(ErrorKind::Cancelled, &draft));
        draft.finish_reason = None;
        assert!(!allowed(ErrorKind::Truncated, &draft));
        draft.finish_reason = Some(quip_models::FinishReason::Length);
        draft.tool_calls.push(quip_models::PartialToolCall {
            name: "write".into(),
            arguments: "{".into(),
            ..Default::default()
        });
        assert!(allowed(ErrorKind::Truncated, &draft));
        assert!(!allowed(ErrorKind::Cancelled, &draft));
        assert!(!allowed(ErrorKind::MalformedToolArguments, &draft));
        draft.finish_reason = Some(quip_models::FinishReason::ToolCalls);
        assert!(!allowed(ErrorKind::Truncated, &draft));
        assert!(!allowed(ErrorKind::Protocol, &draft));
        assert!(allowed(ErrorKind::MalformedToolArguments, &draft));
        draft.finish_reason = None;
        assert!(!allowed(ErrorKind::MalformedToolArguments, &draft));
    }

    fn transient(retry_after_ms: Option<u64>) -> ModelError {
        ModelError {
            retry_after_ms,
            ..ModelError::transient(
                ErrorKind::Backend,
                "service unavailable",
                TransientCause::ServerError,
            )
        }
    }

    #[test]
    fn delays_double_up_to_the_cap_and_honor_retry_after() {
        let policy = RetryPolicy {
            max_retries: 5,
            ..RetryPolicy::BASELINE
        };
        let delays = (1..=5)
            .map(|attempt| policy.delay_ms(attempt, None))
            .collect::<Vec<_>>();
        assert_eq!(delays, [2_000, 4_000, 8_000, 10_000, 10_000]);
        assert_eq!(policy.delay_ms(1, Some(1_000)), 2_000, "below the schedule");
        assert_eq!(policy.delay_ms(1, Some(3_000)), 3_000, "a floor");
        assert_eq!(policy.delay_ms(1, Some(30_000)), 10_000, "capped");
        assert_eq!(policy.delay_ms(u32::MAX, Some(u64::MAX)), 10_000);
        assert_eq!(policy.delay_ms(0, None), 2_000);
        let unbounded = RetryPolicy {
            base_delay_ms: u64::MAX,
            max_delay_ms: u64::MAX,
            ..policy
        };
        assert_eq!(unbounded.delay_ms(u32::MAX, None), MAX_RETRY_DELAY_MS);
    }

    #[test]
    fn unavailable_gateway_backs_off_within_the_user_retry_policy() {
        let mut error = ModelError {
            status: Some(503),
            provider_code: Some("service_unavailable_error".into()),
            ..transient(None)
        };
        let delay = |attempt, policy, error: &ModelError| {
            let request = RequestRetry {
                attempt,
                ..Default::default()
            };
            match decide(policy, &request, error) {
                Decision::Retry { delay_ms, .. } => Some(delay_ms),
                Decision::Final { .. } => None,
            }
        };
        let default = RetryPolicy::BASELINE;
        assert_eq!(delay(0, default, &error), Some(5000));
        assert_eq!(delay(1, default, &error), Some(10000));
        assert_eq!(delay(2, default, &error), None);
        assert_eq!(delay(0, RetryPolicy::DISABLED, &error), None);
        assert_eq!(
            delay(
                0,
                RetryPolicy {
                    max_delay_ms: 900,
                    ..default
                },
                &error
            ),
            Some(900)
        );
        error.retry_after_ms = Some(8000);
        assert_eq!(delay(0, default, &error), Some(8000));
        error.retry_after_ms = Some(12000);
        assert_eq!(delay(0, default, &error), None);
        error.retry_after_ms = None;
        error.provider_code = None;
        assert_eq!(delay(0, default, &error), Some(2000));
    }

    #[test]
    fn an_overloaded_provider_waits_at_least_five_seconds() {
        let first = RequestRetry::default();
        let overloaded = |retry_after_ms| ModelError {
            retry_after_ms,
            ..ModelError::transient(
                ErrorKind::Backend,
                "Claude is overloaded",
                TransientCause::Overloaded,
            )
        };
        let delay = |policy, error: &ModelError| match decide(policy, &first, error) {
            Decision::Retry { delay_ms, .. } => delay_ms,
            Decision::Final { .. } => panic!("an overloaded failure is retried"),
        };
        assert_eq!(delay(RetryPolicy::BASELINE, &overloaded(None)), 5_000);
        assert_eq!(
            delay(RetryPolicy::BASELINE, &overloaded(Some(7_000))),
            7_000
        );
        let later = RequestRetry {
            attempt: 3,
            ..RequestRetry::default()
        };
        let generous = RetryPolicy {
            max_retries: 5,
            max_delay_ms: 60_000,
            ..RetryPolicy::BASELINE
        };
        assert_eq!(
            decide(generous, &later, &overloaded(None)),
            Decision::Retry {
                attempt: 4,
                max_attempts: 5,
                delay_ms: 16_000
            },
            "the floor never shortens the schedule"
        );
        let tight = RetryPolicy {
            max_delay_ms: 3_000,
            ..RetryPolicy::BASELINE
        };
        assert_eq!(
            delay(tight, &overloaded(None)),
            3_000,
            "capped by the policy"
        );
        assert_eq!(
            delay(RetryPolicy::BASELINE, &transient(None)),
            2_000,
            "other causes keep the schedule"
        );
    }

    #[test]
    fn a_retry_after_beyond_the_maximum_delay_fails_at_once() {
        let first = RequestRetry::default();
        assert_eq!(
            decide(RetryPolicy::BASELINE, &first, &transient(Some(30_000))),
            Decision::Final {
                max_attempts: RetryPolicy::BASELINE.ceiling()
            }
        );
        assert!(matches!(
            decide(RetryPolicy::BASELINE, &first, &transient(Some(10_000))),
            Decision::Retry {
                delay_ms: 10_000,
                ..
            }
        ));
    }

    #[test]
    fn decisions_follow_the_sampled_ceiling() {
        let first = RequestRetry::default();
        assert_eq!(
            decide(RetryPolicy::BASELINE, &first, &transient(None)),
            Decision::Retry {
                attempt: 1,
                max_attempts: 2,
                delay_ms: 2_000
            }
        );
        let second = RequestRetry {
            attempt: 1,
            ..RequestRetry::default()
        };
        assert_eq!(
            decide(RetryPolicy::BASELINE, &second, &transient(Some(5_000))),
            Decision::Retry {
                attempt: 2,
                max_attempts: 2,
                delay_ms: 5_000
            }
        );
        let at_ceiling = RequestRetry {
            attempt: 2,
            ..RequestRetry::default()
        };
        assert_eq!(
            decide(RetryPolicy::BASELINE, &at_ceiling, &transient(None)),
            Decision::Final { max_attempts: 2 }
        );
        assert_eq!(
            decide(RetryPolicy::DISABLED, &first, &transient(None)),
            Decision::Final { max_attempts: 0 }
        );
        let switched_off = RetryPolicy {
            enabled: false,
            ..RetryPolicy::BASELINE
        };
        assert_eq!(
            decide(switched_off, &first, &transient(None)),
            Decision::Final { max_attempts: 0 }
        );
        let zero = RetryPolicy {
            max_retries: 0,
            ..RetryPolicy::BASELINE
        };
        assert_eq!(
            decide(zero, &first, &transient(None)),
            Decision::Final { max_attempts: 0 }
        );
        let lasting = ModelError::new(ErrorKind::Authentication, "unauthorized");
        assert_eq!(
            decide(RetryPolicy::BASELINE, &first, &lasting),
            Decision::Final { max_attempts: 2 }
        );
        let excessive = RetryPolicy {
            max_retries: 50,
            ..RetryPolicy::BASELINE
        };
        assert_eq!(excessive.ceiling(), MAX_MODEL_RETRIES);
        let exhausted = RequestRetry {
            attempt: u32::MAX,
            ..RequestRetry::default()
        };
        assert_eq!(
            decide(excessive, &exhausted, &transient(None)),
            Decision::Final {
                max_attempts: MAX_MODEL_RETRIES
            }
        );
    }
}
