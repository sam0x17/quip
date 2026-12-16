//! The run's automatic model-retry record.
//!
//! Only the executor writes it, through `RecordModelRetry`. Every other move
//! out of `Running`/`Waiting` stamps a live record by the rule in [`stamp`],
//! so pause, stop, revoke, executor death, and restart recovery stay correct
//! without knowing about retries.

use crate::commands::{executing_run, has_unsettled, transition_run};
use crate::*;

impl Store {
    /// Check the scheduled backoff and persist pause intent in one write
    /// transaction. Begin and pause can race on the very same executor lease.
    pub fn pause_scheduled_retry(
        &mut self,
        session_id: SessionId,
        now: TimestampMs,
    ) -> Result<Option<Run>> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(run) = commands::live_run(&tx, session_id)? else {
            return Ok(None);
        };
        if run.state != RunState::Waiting
            || run.pause_requested
            || !matches!(
                run.model_retry.as_ref().map(|retry| &retry.status),
                Some(ModelRetryStatus::Scheduled { .. })
            )
        {
            return Ok(None);
        }
        let request = CommandRequest::new(Command::RequestRunPause { lease: run.lease() });
        let execution = execute_command(
            &tx,
            self.path.as_deref(),
            CommandIntent::Ordinary(&request),
            &request_hash(&request)?,
            now,
            None,
            self.queue_blobs.as_deref(),
        )?;
        let CommandResult::Run(pausing) = execution.outcome.result else {
            unreachable!("request_run_pause returns the run");
        };
        crate::txn::commit(tx, request.command.name(), self.path.as_deref())?;
        Ok(Some(pausing))
    }
}

pub(super) fn record(
    c: &Connection,
    lease: RunLease,
    update: &ModelRetryUpdate,
    now: TimestampMs,
) -> Result<CommandResult> {
    match update {
        ModelRetryUpdate::Schedule {
            attempt,
            max_attempts,
            delay_ms,
            cause,
            error,
        } => {
            let mut run = executing_run(c, lease, false)?;
            refuse_pending_pause(&run)?;
            // Only the failed request is retried. Tool calls are accepted only
            // from a complete response, and each one settles before the next
            // model request, so an unsettled tool means a response was accepted.
            if has_unsettled(c, run.id)? {
                return Err(StoreError::Conflict(
                    "a model retry cannot be scheduled with unsettled tool invocations".into(),
                ));
            }
            let previous = scheduled_retries(&run)?;
            if Some(*attempt) != previous.checked_add(1) {
                return Err(StoreError::Conflict(
                    "model retries must be scheduled in order".into(),
                ));
            }
            if *attempt > *max_attempts {
                return Err(StoreError::Invalid(
                    "a scheduled model retry must not exceed its ceiling".into(),
                ));
            }
            bounds(*attempt, *max_attempts, error)?;
            if *delay_ms > MAX_RETRY_DELAY_MS {
                return Err(StoreError::Invalid(
                    "a model retry delay must not exceed ten minutes".into(),
                ));
            }
            run.state = RunState::Waiting;
            run.reason = Some("model_retry".into());
            run.model_retry = Some(ModelRetry {
                attempt: *attempt,
                max_attempts: *max_attempts,
                cause: Some(*cause),
                error: error.clone(),
                status: ModelRetryStatus::Scheduled {
                    delay_ms: *delay_ms,
                    scheduled_at: now,
                    eligible_at: now.saturating_add(*delay_ms),
                },
            });
            changed(c, run, now)
        }
        ModelRetryUpdate::Begin => {
            let mut run = executing_run(c, lease, true)?;
            refuse_pending_pause(&run)?;
            let Some(retry) = run
                .model_retry
                .as_mut()
                .filter(|retry| matches!(retry.status, ModelRetryStatus::Scheduled { .. }))
            else {
                return Err(StoreError::Conflict(
                    "no model retry is scheduled for this run".into(),
                ));
            };
            if run.state != RunState::Waiting {
                return Err(StoreError::Conflict(
                    "a scheduled model retry must be waiting".into(),
                ));
            }
            // The executor sleeps on a monotonic clock. Comparing with
            // `eligible_at` here would let wall-clock skew wedge the run.
            retry.status = ModelRetryStatus::Requesting { started_at: now };
            run.state = RunState::Running;
            run.reason = None;
            changed(c, run, now)
        }
        ModelRetryUpdate::Succeeded => {
            let mut run = executing_run(c, lease, false)?;
            if run.model_retry.take().is_none() {
                return Ok(CommandResult::Run(run));
            }
            changed(c, run, now)
        }
        ModelRetryUpdate::Fail {
            retry_after_ms,
            attempt,
            max_attempts,
            cause,
            error,
            reason,
        } => {
            let mut run = executing_run(c, lease, false)?;
            let previous = scheduled_retries(&run)?;
            if *attempt != previous {
                return Err(StoreError::Conflict(
                    "a model failure must report the retries already scheduled".into(),
                ));
            }
            // The policy is sampled at every failure, so a ceiling lowered or
            // disabled during a retried request may fall below the retries
            // already scheduled (the final `attempt >= maxAttempts`).
            bounds(*attempt, *max_attempts, error)?;
            if retry_after_ms.is_some_and(|ms| cause.is_none() || ms > MAX_RETRY_DELAY_MS) {
                return Err(StoreError::Invalid(
                    "invalid retry delay for final failure".into(),
                ));
            }
            run.model_retry = Some(ModelRetry {
                attempt: *attempt,
                max_attempts: *max_attempts,
                cause: *cause,
                error: error.clone(),
                status: ModelRetryStatus::Failed {
                    retry_not_before: retry_after_ms
                        .filter(|ms| *ms > 0)
                        .map(|ms| now.saturating_add(ms)),
                    final_transient: cause.is_some(),
                },
            });
            transition_run(c, &mut run, RunState::Blocked, Some(reason.clone()), now)?;
            Ok(CommandResult::Run(run))
        }
    }
}

/// The stamping rule for a run that has just left `Running`/`Waiting`. A live
/// record (scheduled or requesting) records how the retry ended; a record
/// already stamped by `Fail` is kept. A block stamps the shape `Fail` gives a
/// non-transient failure: the block reason with no cause.
pub(super) fn stamp(run: &mut Run) {
    let Some(retry) = run.model_retry.as_mut().filter(|retry| retry.is_live()) else {
        return;
    };
    retry.status = match run.state {
        RunState::Paused | RunState::Cancelled => ModelRetryStatus::Cancelled,
        RunState::Interrupted => ModelRetryStatus::Interrupted,
        RunState::Blocked => {
            // The block reason is the latest failure, and it is not transient.
            if let Some(reason) = &run.reason {
                retry.error = bound_retry_error(reason);
            }
            retry.cause = None;
            ModelRetryStatus::Failed {
                retry_not_before: None,
                final_transient: false,
            }
        }
        RunState::Completed => {
            run.model_retry = None;
            return;
        }
        RunState::Running | RunState::Waiting => return,
    };
}

/// A pause or stop request already holds the user's intent, so no backoff
/// starts and no retried request begins after it. The executor pauses instead,
/// as it does when `PrepareTool` or `StartTool` meets the same refusal.
fn refuse_pending_pause(run: &Run) -> Result<()> {
    if run.pause_requested {
        return Err(StoreError::Conflict(
            "run has a pending user pause request".into(),
        ));
    }
    Ok(())
}

/// Retries already scheduled for the request in progress. A running run's
/// record is absent or describes the retried request it is sending.
fn scheduled_retries(run: &Run) -> Result<u32> {
    match &run.model_retry {
        None => Ok(0),
        Some(ModelRetry {
            attempt,
            status: ModelRetryStatus::Requesting { .. },
            ..
        }) => Ok(*attempt),
        Some(_) => Err(StoreError::Conflict(
            "the run's retry record does not describe a request in progress".into(),
        )),
    }
}

fn bounds(attempt: u32, max_attempts: u32, error: &str) -> Result<()> {
    if attempt > MAX_MODEL_RETRIES || max_attempts > MAX_MODEL_RETRIES {
        return Err(StoreError::Invalid(format!(
            "a model retry needs attempt and max_attempts of at most {MAX_MODEL_RETRIES}"
        )));
    }
    if error.len() > MAX_RETRY_ERROR_BYTES {
        return Err(StoreError::Invalid(
            "a model retry diagnostic must not exceed 1 KiB".into(),
        ));
    }
    Ok(())
}

/// Bounds for a failed attempt kept as history, for native appends and
/// imported records alike. Clients show the provider code as is, so it must
/// be the short printable token the providers produce.
pub(super) fn validate_failure(failure: &AttemptFailure) -> Result<()> {
    if failure.message.len() > MAX_RETRY_ERROR_BYTES
        || failure
            .retry_attempt
            .is_some_and(|attempt| attempt == 0 || attempt > MAX_MODEL_RETRIES)
        || failure
            .provider_code
            .as_deref()
            .is_some_and(|code| !is_provider_code(code))
    {
        return Err(StoreError::Invalid(
            "a failed attempt needs a bounded diagnostic, retry number and provider code".into(),
        ));
    }
    Ok(())
}

fn changed(c: &Connection, run: Run, now: TimestampMs) -> Result<CommandResult> {
    put_run(c, &run)?;
    emit(c, run.session_id, Event::RunChanged(run.clone()), now)?;
    Ok(CommandResult::Run(run))
}
