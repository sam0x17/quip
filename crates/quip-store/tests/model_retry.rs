use quip_store::{CommandDisposition, Store, StoreError};
use quip_types::*;
use serde_json::json;

fn at(store: &mut Store, command: Command, now: TimestampMs) -> Run {
    let CommandResult::Run(run) = store
        .execute(&CommandRequest::new(command), now)
        .unwrap()
        .result
    else {
        panic!("expected run")
    };
    run
}

fn refused(store: &mut Store, command: Command) -> StoreError {
    store
        .execute(&CommandRequest::new(command), 50)
        .unwrap_err()
}

fn fixture() -> (tempfile::TempDir, Store, Run) {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path().join("journal.sqlite3")).unwrap();
    let session_id = SessionId::new();
    let branch_id = BranchId::new();
    store
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: session_id,
                branch_id,
                parent_id: None,
                cwd: "/tmp".into(),
                name: "retry".into(),
                environment: None,
                tools: None,
            }),
            10,
        )
        .unwrap();
    let run = at(
        &mut store,
        Command::BeginRun {
            id: RunId::new(),
            session_id,
            branch_id,
        },
        10,
    );
    (directory, store, run)
}

fn schedule(lease: RunLease, attempt: u32, delay_ms: u64) -> Command {
    Command::RecordModelRetry {
        lease,
        update: ModelRetryUpdate::Schedule {
            attempt,
            max_attempts: 2,
            delay_ms,
            cause: TransientCause::ServerError,
            error: "Service Unavailable".into(),
        },
    }
}

fn update(lease: RunLease, update: ModelRetryUpdate) -> Command {
    Command::RecordModelRetry { lease, update }
}

fn state(lease: RunLease, state: RunState, reason: &str) -> Command {
    Command::SetRunState {
        lease,
        state,
        reason: Some(reason.into()),
    }
}

/// A run whose first retry is scheduled, then optionally begun.
fn retrying(store: &mut Store, run: &Run, begin: bool) -> Run {
    let scheduled = at(store, schedule(run.lease(), 1, 2_000), 100);
    if !begin {
        return scheduled;
    }
    at(store, update(run.lease(), ModelRetryUpdate::Begin), 2_100)
}

fn status(run: &Run) -> &ModelRetryStatus {
    &run.model_retry.as_ref().expect("retry record").status
}

/// A tool of `run` advanced to `until`: prepared, started, or settled.
fn tool(store: &mut Store, run: &Run, call_id: &str, until: ToolState) -> ToolInvocationId {
    let id = ToolInvocationId::new();
    let mut commands = vec![Command::PrepareTool {
        lease: run.lease(),
        id,
        call_id: call_id.into(),
        name: "write".into(),
        arguments: json!({}),
        effect: EffectKind::Mutating,
    }];
    if matches!(until, ToolState::Started | ToolState::Settled) {
        commands.push(Command::StartTool {
            lease: run.lease(),
            id,
        });
    }
    if until == ToolState::Settled {
        commands.push(Command::SettleTool {
            lease: run.lease(),
            id,
            outcome: ToolOutcome {
                content: vec![ContentBlock::text("written")],
                is_error: false,
                structured_content: serde_json::Value::Null,
            },
        });
    }
    for command in commands {
        store.execute(&CommandRequest::new(command), 20).unwrap();
    }
    assert_eq!(store.get_tool(id).unwrap().state, until);
    id
}

#[test]
fn schedule_begin_and_success_keep_the_epoch_and_round_trip_through_the_journal() {
    let (directory, mut store, run) = fixture();
    let scheduled = at(&mut store, schedule(run.lease(), 1, 2_000), 100);
    assert_eq!(scheduled.state, RunState::Waiting);
    assert_eq!(scheduled.epoch, run.epoch);
    assert_eq!(scheduled.reason.as_deref(), Some("model_retry"));
    assert_eq!(
        scheduled.model_retry,
        Some(ModelRetry {
            attempt: 1,
            max_attempts: 2,
            cause: Some(TransientCause::ServerError),
            error: "Service Unavailable".into(),
            status: ModelRetryStatus::Scheduled {
                delay_ms: 2_000,
                scheduled_at: 100,
                eligible_at: 2_100,
            },
        })
    );
    // Reopening reads the same record back from `runs.record` and its event.
    drop(store);
    let mut store = Store::open(directory.path().join("journal.sqlite3")).unwrap();
    assert_eq!(store.get_run(run.id).unwrap(), scheduled);
    let events = store.read_events(0, 100).unwrap();
    assert!(matches!(
        &events.last().unwrap().event,
        Event::RunChanged(changed) if *changed == scheduled
    ));

    let begun = at(&mut store, update(run.lease(), ModelRetryUpdate::Begin), 90);
    assert_eq!(begun.state, RunState::Running);
    assert_eq!(begun.epoch, run.epoch);
    assert_eq!(begun.reason, None);
    // Begin trusts the executor's monotonic sleep, not the wall clock.
    assert_eq!(
        status(&begun),
        &ModelRetryStatus::Requesting { started_at: 90 }
    );
    assert_eq!(begun.model_retry.as_ref().unwrap().attempt, 1);

    let second = at(&mut store, schedule(run.lease(), 2, 4_000), 200);
    assert_eq!(second.model_retry.as_ref().unwrap().attempt, 2);
    let begun = at(
        &mut store,
        update(run.lease(), ModelRetryUpdate::Begin),
        300,
    );
    let sequence = store.last_event_sequence().unwrap();
    let succeeded = at(
        &mut store,
        update(run.lease(), ModelRetryUpdate::Succeeded),
        400,
    );
    assert_eq!(succeeded.model_retry, None);
    assert_eq!(succeeded.state, RunState::Running);
    assert_eq!(succeeded.epoch, begun.epoch);
    assert_eq!(store.last_event_sequence().unwrap(), sequence + 1);
    // Without a record, success changes nothing and emits no event.
    let unchanged = at(
        &mut store,
        update(run.lease(), ModelRetryUpdate::Succeeded),
        500,
    );
    assert_eq!(unchanged, succeeded);
    assert_eq!(store.last_event_sequence().unwrap(), sequence + 1);
    let completed = at(
        &mut store,
        state(run.lease(), RunState::Completed, "done"),
        600,
    );
    assert_eq!(completed.model_retry, None);
}

#[test]
fn updates_require_the_matching_lease_state_order_and_bounds() {
    let (_directory, mut store, run) = fixture();
    let stale = RunLease {
        epoch: run.epoch + 1,
        ..run.lease()
    };
    assert!(matches!(
        refused(&mut store, schedule(stale, 1, 2_000)),
        StoreError::Conflict(_)
    ));
    assert!(matches!(
        refused(&mut store, schedule(run.lease(), 2, 2_000)),
        StoreError::Conflict(_)
    ));
    assert!(matches!(
        refused(&mut store, update(run.lease(), ModelRetryUpdate::Begin)),
        StoreError::Conflict(_)
    ));
    for invalid in [
        ModelRetryUpdate::Schedule {
            attempt: 1,
            max_attempts: MAX_MODEL_RETRIES + 1,
            delay_ms: 2_000,
            cause: TransientCause::Timeout,
            error: String::new(),
        },
        ModelRetryUpdate::Schedule {
            attempt: 1,
            max_attempts: 0,
            delay_ms: 2_000,
            cause: TransientCause::Timeout,
            error: String::new(),
        },
        ModelRetryUpdate::Schedule {
            attempt: 1,
            max_attempts: 2,
            delay_ms: MAX_RETRY_DELAY_MS + 1,
            cause: TransientCause::Timeout,
            error: String::new(),
        },
        ModelRetryUpdate::Schedule {
            attempt: 1,
            max_attempts: 2,
            delay_ms: 2_000,
            cause: TransientCause::Timeout,
            error: "x".repeat(MAX_RETRY_ERROR_BYTES + 1),
        },
        ModelRetryUpdate::Fail {
            retry_after_ms: None,
            attempt: 0,
            max_attempts: MAX_MODEL_RETRIES + 1,
            cause: None,
            error: String::new(),
            reason: "failed".into(),
        },
    ] {
        assert!(matches!(
            refused(&mut store, update(run.lease(), invalid)),
            StoreError::Invalid(_)
        ));
    }
    // A failure must report the retries that were actually scheduled.
    assert!(matches!(
        refused(
            &mut store,
            update(
                run.lease(),
                ModelRetryUpdate::Fail {
                    retry_after_ms: None,
                    attempt: 1,
                    max_attempts: 2,
                    cause: None,
                    error: String::new(),
                    reason: "failed".into(),
                },
            ),
        ),
        StoreError::Conflict(_)
    ));
    let scheduled = retrying(&mut store, &run, false);
    // A waiting run is not executing a request: no second schedule, success, or failure.
    for command in [
        schedule(run.lease(), 2, 2_000),
        update(run.lease(), ModelRetryUpdate::Succeeded),
        update(
            run.lease(),
            ModelRetryUpdate::Fail {
                retry_after_ms: None,
                attempt: 1,
                max_attempts: 2,
                cause: None,
                error: String::new(),
                reason: "failed".into(),
            },
        ),
    ] {
        assert!(matches!(
            refused(&mut store, command),
            StoreError::Conflict(_)
        ));
    }
    assert_eq!(store.get_run(run.id).unwrap(), scheduled);
}

#[test]
fn a_retry_is_never_scheduled_while_a_tool_is_unsettled() {
    for until in [ToolState::Prepared, ToolState::Started] {
        let (_directory, mut store, run) = fixture();
        let pending = tool(&mut store, &run, "pending", until);
        let before = store.get_run(run.id).unwrap();
        assert!(
            matches!(
                refused(&mut store, schedule(run.lease(), 1, 2_000)),
                StoreError::Conflict(_)
            ),
            "{until:?}"
        );
        assert_eq!(store.get_run(run.id).unwrap(), before);
        if until == ToolState::Started {
            store
                .execute(
                    &CommandRequest::new(Command::SettleTool {
                        lease: run.lease(),
                        id: pending,
                        outcome: ToolOutcome {
                            content: vec![ContentBlock::text("written")],
                            is_error: false,
                            structured_content: serde_json::Value::Null,
                        },
                    }),
                    30,
                )
                .unwrap();
            // Once every tool has settled, the next request may be retried.
            let scheduled = at(&mut store, schedule(run.lease(), 1, 2_000), 40);
            assert_eq!(scheduled.state, RunState::Waiting);
        }
    }
}

#[test]
fn fail_blocks_atomically_and_marks_started_tools_unknown() {
    let (_directory, mut store, run) = fixture();
    // A tool settled by an earlier generation of the turn does not stop a retry.
    let settled = tool(&mut store, &run, "settled", ToolState::Settled);
    retrying(&mut store, &run, true);
    let failed = at(
        &mut store,
        update(
            run.lease(),
            ModelRetryUpdate::Fail {
                retry_after_ms: None,
                attempt: 1,
                max_attempts: 2,
                cause: Some(TransientCause::StreamReset),
                error: "model response transport failed or timed out".into(),
                reason: "UncertainResponse: model response transport failed or timed out".into(),
            },
        ),
        3_000,
    );
    assert_eq!(failed.state, RunState::Blocked);
    assert_eq!(failed.epoch, run.epoch + 1);
    assert_eq!(
        failed.reason.as_deref(),
        Some("UncertainResponse: model response transport failed or timed out")
    );
    assert_eq!(
        failed.model_retry,
        Some(ModelRetry {
            attempt: 1,
            max_attempts: 2,
            cause: Some(TransientCause::StreamReset),
            error: "model response transport failed or timed out".into(),
            status: ModelRetryStatus::Failed {
                retry_not_before: None,
                final_transient: true,
            },
        })
    );
    assert_eq!(store.get_tool(settled).unwrap().state, ToolState::Settled);

    // Fail has SetRunState semantics in one transaction, so a started tool's
    // outcome becomes unknown as the run blocks.
    let (_directory, mut store, run) = fixture();
    let started = tool(&mut store, &run, "started", ToolState::Started);
    let failed = at(
        &mut store,
        update(
            run.lease(),
            ModelRetryUpdate::Fail {
                retry_after_ms: None,
                attempt: 0,
                max_attempts: 2,
                cause: None,
                error: "invalid API key".into(),
                reason: "Authentication: invalid API key".into(),
            },
        ),
        30,
    );
    assert_eq!(
        (failed.state, failed.epoch),
        (RunState::Blocked, run.epoch + 1)
    );
    assert_eq!(
        store.get_tool(started).unwrap().state,
        ToolState::OutcomeUnknown
    );

    // With retries disabled, the first failure is final and still typed.
    let (_directory, mut store, run) = fixture();
    let failed = at(
        &mut store,
        update(
            run.lease(),
            ModelRetryUpdate::Fail {
                retry_after_ms: None,
                attempt: 0,
                max_attempts: 0,
                cause: Some(TransientCause::Connect),
                error: "model endpoint transport failed".into(),
                reason: "Transport: model endpoint transport failed".into(),
            },
        ),
        30,
    );
    assert_eq!(failed.state, RunState::Blocked);
    assert_eq!(
        status(&failed),
        &ModelRetryStatus::Failed {
            retry_not_before: None,
            final_transient: true
        }
    );
    // A non-transient failure after a retry records that the last failure was not transient.
    let (_directory, mut store, run) = fixture();
    retrying(&mut store, &run, true);
    let failed = at(
        &mut store,
        update(
            run.lease(),
            ModelRetryUpdate::Fail {
                retry_after_ms: None,
                attempt: 1,
                max_attempts: 2,
                cause: None,
                error: "invalid API key".into(),
                reason: "Authentication: invalid API key".into(),
            },
        ),
        3_000,
    );
    assert_eq!(
        status(&failed),
        &ModelRetryStatus::Failed {
            retry_not_before: None,
            final_transient: false
        }
    );
    assert_eq!(failed.model_retry.as_ref().unwrap().cause, None);
}

#[test]
fn a_final_failure_may_report_a_ceiling_lowered_during_the_retried_request() {
    // The policy is sampled at every failure: retries were disabled while the
    // first retry was in flight, so its failure is final at attempt 1 of 0.
    let (_directory, mut store, run) = fixture();
    retrying(&mut store, &run, true);
    let failed = at(
        &mut store,
        update(
            run.lease(),
            ModelRetryUpdate::Fail {
                retry_after_ms: None,
                attempt: 1,
                max_attempts: 0,
                cause: Some(TransientCause::ServerError),
                error: "Service Unavailable".into(),
                reason: "Backend: Service Unavailable".into(),
            },
        ),
        3_000,
    );
    assert_eq!(failed.state, RunState::Blocked);
    assert_eq!(
        failed.model_retry,
        Some(ModelRetry {
            attempt: 1,
            max_attempts: 0,
            cause: Some(TransientCause::ServerError),
            error: "Service Unavailable".into(),
            status: ModelRetryStatus::Failed {
                retry_not_before: None,
                final_transient: true,
            },
        })
    );

    // A lowered ceiling after two retries works the same way.
    let (_directory, mut store, run) = fixture();
    retrying(&mut store, &run, true);
    at(&mut store, schedule(run.lease(), 2, 4_000), 3_000);
    at(
        &mut store,
        update(run.lease(), ModelRetryUpdate::Begin),
        7_000,
    );
    let failed = at(
        &mut store,
        update(
            run.lease(),
            ModelRetryUpdate::Fail {
                retry_after_ms: None,
                attempt: 2,
                max_attempts: 1,
                cause: Some(TransientCause::Timeout),
                error: "model response headers timed out".into(),
                reason: "Transport: model response headers timed out".into(),
            },
        ),
        8_000,
    );
    let retry = failed.model_retry.unwrap();
    assert_eq!((retry.attempt, retry.max_attempts), (2, 1));

    // Scheduling still needs the retry within its ceiling.
    let (_directory, mut store, run) = fixture();
    retrying(&mut store, &run, true);
    assert!(matches!(
        refused(
            &mut store,
            update(
                run.lease(),
                ModelRetryUpdate::Schedule {
                    attempt: 2,
                    max_attempts: 1,
                    delay_ms: 4_000,
                    cause: TransientCause::ServerError,
                    error: String::new(),
                },
            ),
        ),
        StoreError::Invalid(_)
    ));
}

#[test]
fn leaving_running_or_waiting_stamps_a_live_retry_by_its_target_state() {
    for (target, begin, expected) in [
        (RunState::Paused, false, Some(ModelRetryStatus::Cancelled)),
        (RunState::Paused, true, Some(ModelRetryStatus::Cancelled)),
        (
            RunState::Cancelled,
            false,
            Some(ModelRetryStatus::Cancelled),
        ),
        (
            RunState::Interrupted,
            false,
            Some(ModelRetryStatus::Interrupted),
        ),
        (
            RunState::Interrupted,
            true,
            Some(ModelRetryStatus::Interrupted),
        ),
        (
            RunState::Blocked,
            false,
            Some(ModelRetryStatus::Failed {
                retry_not_before: None,
                final_transient: false,
            }),
        ),
        (
            RunState::Blocked,
            true,
            Some(ModelRetryStatus::Failed {
                retry_not_before: None,
                final_transient: false,
            }),
        ),
        (RunState::Completed, true, None),
    ] {
        let (_directory, mut store, run) = fixture();
        let live = retrying(&mut store, &run, begin);
        let reason = "é".repeat(MAX_RETRY_ERROR_BYTES);
        let moved = at(&mut store, state(run.lease(), target, &reason), 3_000);
        assert_eq!(moved.state, target);
        assert_eq!(moved.epoch, run.epoch + 1);
        assert_eq!(
            moved.model_retry.as_ref().map(|retry| &retry.status),
            expected.as_ref(),
            "{target:?} after begin={begin}"
        );
        if let Some(retry) = &moved.model_retry {
            assert_eq!(retry.attempt, 1);
            if target == RunState::Blocked {
                // The block reason replaces the diagnostic, bounded on a
                // character boundary, and is not a transient failure, so the
                // record has the shape a non-transient `Fail` gives it.
                assert_eq!(retry.error, "é".repeat(MAX_RETRY_ERROR_BYTES / 2));
                assert_eq!(retry.cause, None);
            } else {
                assert_eq!(retry.error, live.model_retry.as_ref().unwrap().error);
                assert_eq!(retry.cause, Some(TransientCause::ServerError));
            }
        }
    }
}

#[test]
fn pause_and_stop_overrides_keep_their_reasons_and_cancel_the_retry() {
    let (_directory, mut store, run) = fixture();
    retrying(&mut store, &run, false);
    let pausing = at(
        &mut store,
        Command::RequestRunPause { lease: run.lease() },
        200,
    );
    assert_eq!(pausing.state, RunState::Waiting);
    assert!(pausing.pause_requested);
    let paused = at(
        &mut store,
        state(run.lease(), RunState::Paused, "Retry cancelled"),
        300,
    );
    assert_eq!(paused.reason.as_deref(), Some("Retry cancelled"));
    assert_eq!(status(&paused), &ModelRetryStatus::Cancelled);

    let (_directory, mut store, run) = fixture();
    retrying(&mut store, &run, false);
    at(
        &mut store,
        Command::RequestRunStopPause { lease: run.lease() },
        200,
    );
    // The executor's block becomes the stop's pause, and the retry is cancelled.
    let stopped = at(
        &mut store,
        state(
            run.lease(),
            RunState::Blocked,
            "model engine was disabled while the turn was waiting",
        ),
        300,
    );
    assert_eq!(stopped.state, RunState::Paused);
    assert_eq!(stopped.reason.as_deref(), Some("user_requested_stop"));
    assert_eq!(status(&stopped), &ModelRetryStatus::Cancelled);

    // A stop also wins over the executor's final failure, which keeps its stamp.
    let (_directory, mut store, run) = fixture();
    retrying(&mut store, &run, true);
    at(
        &mut store,
        Command::RequestRunStopPause { lease: run.lease() },
        200,
    );
    let stopped = at(
        &mut store,
        update(
            run.lease(),
            ModelRetryUpdate::Fail {
                retry_after_ms: None,
                attempt: 1,
                max_attempts: 2,
                cause: Some(TransientCause::ServerError),
                error: "Service Unavailable".into(),
                reason: "Backend: Service Unavailable".into(),
            },
        ),
        300,
    );
    assert_eq!(stopped.state, RunState::Paused);
    assert_eq!(stopped.reason.as_deref(), Some("user_requested_stop"));
    assert_eq!(
        status(&stopped),
        &ModelRetryStatus::Failed {
            retry_not_before: None,
            final_transient: true
        }
    );
}

#[test]
fn a_pending_pause_or_stop_refuses_a_new_backoff_and_the_retried_request() {
    for stop in [false, true] {
        let pause = |lease| {
            if stop {
                Command::RequestRunStopPause { lease }
            } else {
                Command::RequestRunPause { lease }
            }
        };
        // A pause that commits as the backoff elapses: the retried request
        // never begins, and the stop's reason survives.
        let (_directory, mut store, run) = fixture();
        retrying(&mut store, &run, false);
        let pausing = at(&mut store, pause(run.lease()), 200);
        assert_eq!(pausing.state, RunState::Waiting);
        let expected = if stop {
            Some("user_requested_stop")
        } else {
            Some("model_retry")
        };
        assert_eq!(pausing.reason.as_deref(), expected);
        assert!(matches!(
            refused(&mut store, update(run.lease(), ModelRetryUpdate::Begin)),
            StoreError::Conflict(_)
        ));
        assert_eq!(store.get_run(run.id).unwrap(), pausing);
        let paused = at(
            &mut store,
            state(run.lease(), RunState::Paused, "user requested pause"),
            300,
        );
        assert_eq!(paused.state, RunState::Paused);
        assert_eq!(status(&paused), &ModelRetryStatus::Cancelled);

        // A pause that commits before the failure is recorded: no backoff
        // starts, whether or not a retried request was in flight.
        for begin in [false, true] {
            let (_directory, mut store, run) = fixture();
            let attempt = if begin {
                retrying(&mut store, &run, true);
                2
            } else {
                1
            };
            let pausing = at(&mut store, pause(run.lease()), 3_000);
            assert!(matches!(
                refused(&mut store, schedule(run.lease(), attempt, 4_000)),
                StoreError::Conflict(_)
            ));
            let unchanged = store.get_run(run.id).unwrap();
            assert_eq!(unchanged, pausing);
            assert_eq!(unchanged.state, RunState::Running);
            if stop {
                assert_eq!(unchanged.reason.as_deref(), Some("user_requested_stop"));
            }
            let paused = at(
                &mut store,
                state(run.lease(), RunState::Paused, "user requested pause"),
                3_100,
            );
            assert_eq!(paused.state, RunState::Paused);
            assert_eq!(
                paused.model_retry.as_ref().map(|retry| &retry.status),
                begin.then_some(&ModelRetryStatus::Cancelled),
                "stop={stop} begin={begin}"
            );
        }
    }
}

#[test]
fn restart_recovery_interrupts_a_scheduled_retry_and_resume_clears_it() {
    let (directory, mut store, run) = fixture();
    let scheduled = retrying(&mut store, &run, false);
    drop(store);
    let mut store = Store::open(directory.path().join("journal.sqlite3")).unwrap();
    let recovered = store.recover_interrupted(5_000).unwrap();
    assert_eq!(recovered.len(), 1);
    let interrupted = &recovered[0];
    assert_eq!(interrupted.state, RunState::Interrupted);
    assert_eq!(interrupted.reason.as_deref(), Some("daemon_interrupted"));
    assert_eq!(interrupted.epoch, run.epoch + 1);
    let retry = interrupted.model_retry.as_ref().unwrap();
    assert_eq!(retry.status, ModelRetryStatus::Interrupted);
    assert_eq!(retry.attempt, 1);
    assert_eq!(retry.error, scheduled.model_retry.as_ref().unwrap().error);
    assert_eq!(store.get_run(run.id).unwrap(), *interrupted);
    // Recovery is idempotent and never re-schedules or begins the request.
    assert!(store.recover_interrupted(5_001).unwrap().is_empty());

    let resumed = at(
        &mut store,
        Command::ResumeRun {
            run_id: run.id,
            expected_epoch: interrupted.epoch,
        },
        6_000,
    );
    assert_eq!(resumed.state, RunState::Running);
    assert_eq!(resumed.model_retry, None);
    // The fresh budget starts again at the first retry.
    let rescheduled = at(&mut store, schedule(resumed.lease(), 1, 2_000), 6_100);
    assert_eq!(rescheduled.model_retry.as_ref().unwrap().attempt, 1);

    // A pending pause recovers as a cancelled retry.
    let (directory, mut store, run) = fixture();
    retrying(&mut store, &run, true);
    at(
        &mut store,
        Command::RequestRunPause { lease: run.lease() },
        200,
    );
    drop(store);
    let mut store = Store::open(directory.path().join("journal.sqlite3")).unwrap();
    let recovered = store.recover_interrupted(5_000).unwrap();
    assert_eq!(recovered[0].state, RunState::Paused);
    assert_eq!(status(&recovered[0]), &ModelRetryStatus::Cancelled);

    // An unknown tool outcome recovers as a block, stamped like any other.
    let (directory, mut store, run) = fixture();
    retrying(&mut store, &run, true);
    let tool = ToolInvocationId::new();
    for command in [
        Command::PrepareTool {
            lease: run.lease(),
            id: tool,
            call_id: "started".into(),
            name: "write".into(),
            arguments: json!({}),
            effect: EffectKind::Mutating,
        },
        Command::StartTool {
            lease: run.lease(),
            id: tool,
        },
    ] {
        store.execute(&CommandRequest::new(command), 2_200).unwrap();
    }
    drop(store);
    let mut store = Store::open(directory.path().join("journal.sqlite3")).unwrap();
    let recovered = store.recover_interrupted(5_000).unwrap();
    assert_eq!(recovered[0].state, RunState::Blocked);
    let retry = recovered[0].model_retry.as_ref().unwrap();
    assert_eq!(
        (&retry.status, retry.cause, retry.error.as_str()),
        (
            &ModelRetryStatus::Failed {
                retry_not_before: None,
                final_transient: false
            },
            None,
            "tool_outcome_unknown"
        )
    );
}

#[test]
fn resume_clears_a_failed_retry() {
    let (_directory, mut store, run) = fixture();
    retrying(&mut store, &run, true);
    let failed = at(
        &mut store,
        update(
            run.lease(),
            ModelRetryUpdate::Fail {
                retry_after_ms: None,
                attempt: 1,
                max_attempts: 1,
                cause: Some(TransientCause::EngineBusy),
                error: "Model 'qwen' is already being loaded".into(),
                reason: "Backend: Model 'qwen' is already being loaded".into(),
            },
        ),
        3_000,
    );
    let resumed = at(
        &mut store,
        Command::ResumeRun {
            run_id: run.id,
            expected_epoch: failed.epoch,
        },
        4_000,
    );
    assert_eq!(resumed.model_retry, None);
    assert_eq!(store.get_run(run.id).unwrap().model_retry, None);
}

#[test]
fn a_replayed_retry_receipt_is_not_applied_again() {
    let (_directory, mut store, run) = fixture();
    let request = CommandRequest::new(schedule(run.lease(), 1, 2_000));
    let first = store.execute_with_disposition(&request, 100).unwrap();
    assert_eq!(first.disposition, CommandDisposition::Applied);
    let begun = at(
        &mut store,
        update(run.lease(), ModelRetryUpdate::Begin),
        2_100,
    );
    let sequence = store.last_event_sequence().unwrap();
    let replay = store.execute_with_disposition(&request, 9_000).unwrap();
    assert_eq!(replay.disposition, CommandDisposition::Replayed);
    assert_eq!(replay.outcome, first.outcome);
    assert_eq!(store.get_run(run.id).unwrap(), begun);
    assert_eq!(store.last_event_sequence().unwrap(), sequence);
}

#[test]
fn failed_attempt_nodes_need_bounded_diagnostics() {
    let (_directory, mut store, run) = fixture();
    let append = |failure: AttemptFailure, revision: Revision| {
        CommandRequest::new(Command::AppendNode {
            session_id: run.session_id,
            branch_id: run.branch_id,
            expected_revision: revision,
            id: NodeId::new(),
            payload: NodePayload::InterruptedAssistant {
                run_id: run.id,
                content: vec![ContentBlock::text("partial")],
                model: None,
                usage: None,
                reason: "Backend: Service Unavailable".into(),
                partial_response: serde_json::Value::Null,
                failure: Some(failure),
            },
            lease: Some(run.lease()),
            consume_mail: None,
        })
    };
    let accepted = AttemptFailure {
        message: "Service Unavailable".into(),
        cause: Some(TransientCause::ServerError),
        retry_attempt: Some(1),
        status: Some(529),
        provider_code: Some("overloaded_error".into()),
    };
    let CommandResult::Node { node, .. } = store
        .execute(&append(accepted.clone(), 0), 20)
        .unwrap()
        .result
    else {
        panic!("expected node");
    };
    assert!(matches!(
        node.payload,
        NodePayload::InterruptedAssistant { failure: Some(ref failure), .. } if *failure == accepted
    ));
    for rejected in [
        AttemptFailure {
            message: "x".repeat(MAX_RETRY_ERROR_BYTES + 1),
            ..accepted.clone()
        },
        AttemptFailure {
            retry_attempt: Some(0),
            ..accepted.clone()
        },
        AttemptFailure {
            retry_attempt: Some(MAX_MODEL_RETRIES + 1),
            ..accepted.clone()
        },
        AttemptFailure {
            provider_code: Some(String::new()),
            ..accepted.clone()
        },
        AttemptFailure {
            provider_code: Some("x".repeat(MAX_PROVIDER_CODE_CHARS + 1)),
            ..accepted.clone()
        },
        AttemptFailure {
            provider_code: Some("two words".into()),
            ..accepted.clone()
        },
        AttemptFailure {
            provider_code: Some("\u{1b}[2Jcleared".into()),
            ..accepted.clone()
        },
        AttemptFailure {
            provider_code: Some("café".into()),
            ..accepted.clone()
        },
    ] {
        assert!(matches!(
            store.execute(&append(rejected, 1), 21),
            Err(StoreError::Invalid(_))
        ));
    }
}

#[test]
fn set_run_state_keeps_its_semantics_and_never_creates_a_retry_record() {
    let (_directory, mut store, run) = fixture();
    let waiting = at(
        &mut store,
        state(run.lease(), RunState::Waiting, "child"),
        20,
    );
    assert_eq!(
        (waiting.epoch, waiting.model_retry.clone()),
        (run.epoch, None)
    );
    let running = at(
        &mut store,
        state(run.lease(), RunState::Running, "back"),
        21,
    );
    assert_eq!(running.epoch, run.epoch);
    let tool = ToolInvocationId::new();
    store
        .execute(
            &CommandRequest::new(Command::PrepareTool {
                lease: run.lease(),
                id: tool,
                call_id: "prepared".into(),
                name: "read".into(),
                arguments: json!({}),
                effect: EffectKind::ReadOnly,
            }),
            22,
        )
        .unwrap();
    assert!(matches!(
        refused(&mut store, state(run.lease(), RunState::Completed, "done")),
        StoreError::Conflict(_)
    ));
    let blocked = at(
        &mut store,
        state(run.lease(), RunState::Blocked, "stuck"),
        23,
    );
    assert_eq!(blocked.epoch, run.epoch + 1);
    assert_eq!(blocked.model_retry, None);
    assert!(matches!(
        refused(
            &mut store,
            state(blocked.lease(), RunState::Running, "again")
        ),
        StoreError::Conflict(_)
    ));
    let cancelled = at(
        &mut store,
        state(blocked.lease(), RunState::Cancelled, "deleted"),
        24,
    );
    assert!(matches!(
        refused(
            &mut store,
            state(cancelled.lease(), RunState::Paused, "late")
        ),
        StoreError::Conflict(_)
    ));

    // A pause that commits before completion still wins.
    let (_directory, mut store, run) = fixture();
    at(
        &mut store,
        Command::RequestRunPause { lease: run.lease() },
        20,
    );
    let paused = at(
        &mut store,
        state(run.lease(), RunState::Completed, "done"),
        21,
    );
    assert_eq!(paused.state, RunState::Paused);
    assert_eq!(paused.reason.as_deref(), Some("user requested pause"));
}

#[test]
fn retry_abort_after_begin_does_not_pause_the_in_flight_request() {
    let (_directory, mut store, run) = fixture();
    let scheduled = retrying(&mut store, &run, false);
    let requesting = at(
        &mut store,
        update(run.lease(), ModelRetryUpdate::Begin),
        2_100,
    );
    assert_eq!(scheduled.lease(), requesting.lease());
    let before = store.last_event_sequence().unwrap();
    assert_eq!(
        store.pause_scheduled_retry(run.session_id, 2_101).unwrap(),
        None
    );
    assert_eq!(store.get_run(run.id).unwrap(), requesting);
    assert_eq!(store.last_event_sequence().unwrap(), before);
}

#[test]
fn retry_abort_before_begin_fences_the_timer_once() {
    let (_directory, mut store, run) = fixture();
    assert_eq!(
        store.pause_scheduled_retry(run.session_id, 11).unwrap(),
        None
    );
    retrying(&mut store, &run, false);
    let pausing = store
        .pause_scheduled_retry(run.session_id, 101)
        .unwrap()
        .unwrap();
    assert!(pausing.pause_requested);
    assert_eq!(pausing.lease(), run.lease());
    let before = store.last_event_sequence().unwrap();
    assert_eq!(
        store.pause_scheduled_retry(run.session_id, 102).unwrap(),
        None
    );
    assert!(matches!(
        refused(&mut store, update(run.lease(), ModelRetryUpdate::Begin)),
        StoreError::Conflict(_)
    ));
    assert_eq!(store.last_event_sequence().unwrap(), before);
    assert_eq!(store.get_run(run.id).unwrap(), pausing);
}

#[test]
fn retry_abort_recovers_from_both_sides_of_the_pause_commit() {
    use quip_types::fault::{Action, Errno, FaultPlan};
    for (side, persisted) in [("before", false), ("after", true)] {
        let (dir, mut store, run) = fixture();
        let db = dir.path().join("journal.sqlite3");
        retrying(&mut store, &run, false);
        let fault = FaultPlan::new()
            .at(
                &format!("journal.commit.{side}/request_run_pause"),
                Action::Error(Errno::Eio),
            )
            .scoped(&db)
            .install();
        assert!(matches!(
            store.pause_scheduled_retry(run.session_id, 101),
            Err(StoreError::Io(_))
        ));
        drop(fault);
        drop(store);
        let mut store = Store::open(&db).unwrap();
        assert_eq!(store.get_run(run.id).unwrap().pause_requested, persisted);
        let before = store.last_event_sequence().unwrap();
        let retried = store.pause_scheduled_retry(run.session_id, 102).unwrap();
        assert_eq!(retried.is_some(), !persisted);
        if persisted {
            assert_eq!(store.last_event_sequence().unwrap(), before);
        }
        assert!(store.get_run(run.id).unwrap().pause_requested);
        store.check_consistency().unwrap();
    }
}

#[test]
fn retry_after_is_bounded_and_stamped_at_failure_even_if_the_reply_is_lost() {
    let (directory, mut store, run) = fixture();
    let failure = |cause, ms| {
        update(
            run.lease(),
            ModelRetryUpdate::Fail {
                attempt: 0,
                max_attempts: 0,
                cause,
                retry_after_ms: Some(ms),
                error: "Slow down".into(),
                reason: "ServerError".into(),
            },
        )
    };
    let transient = Some(TransientCause::ServerError);
    for (cause, ms) in [(None, 1000), (transient, MAX_RETRY_DELAY_MS + 1)] {
        assert!(matches!(
            refused(&mut store, failure(cause, ms)),
            StoreError::Invalid(_)
        ));
    }
    let command = CommandRequest::new(failure(transient, 15_000));
    let saved = store.execute(&command, 2_000).unwrap();
    drop(store);
    let mut store = Store::open(directory.path().join("journal.sqlite3")).unwrap();
    assert_eq!(store.execute(&command, 11_000).unwrap(), saved);
    let retry = store.get_run(run.id).unwrap().model_retry.unwrap();
    assert_eq!(retry.retry_not_before(), Some(17_000));
    assert_eq!(retry.attempt, 0);
}
