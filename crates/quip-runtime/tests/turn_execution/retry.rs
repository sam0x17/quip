use super::*;
use quip_runtime::{RetryPolicy, ServeOptions, Settings, SettingsBaseline, SettingsStore};

/// Backoffs of 10 and 20 ms, so a test waits for no retry.
pub(super) const QUICK: RetryPolicy = RetryPolicy {
    base_delay_ms: 10,
    max_delay_ms: 40,
    ..RetryPolicy::BASELINE
};

/// The daemon of [`Fixture::start`], retrying a transiently failed model
/// request under `retry`.
pub(super) async fn start_retrying(
    fixture: &Fixture,
    endpoint: &str,
    retry: RetryPolicy,
) -> (Daemon, Client) {
    let mut config = ExecutionConfig::qwen(
        endpoint,
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    config.max_active_runs = 1;
    config.retry = retry;
    fixture.start_config(Some(config)).await
}

/// The failures of the failed attempts on `branch`, oldest first.
async fn attempt_failures(client: &mut Client, branch: BranchId) -> Vec<AttemptFailure> {
    history(client, branch)
        .await
        .into_iter()
        .filter_map(|node| match node.payload {
            NodePayload::InterruptedAssistant { failure, .. } => failure,
            _ => None,
        })
        .collect()
}

/// A daemon started from saved settings retries as `[retry]` says, even
/// though its configuration retries nothing, and a save that turns retries
/// off applies at the next failure without a restart.
#[tokio::test]
async fn a_daemon_started_from_settings_retries_until_a_save_turns_retries_off() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let mut saved = Settings::default();
    saved.retry.base_delay_ms = 100;
    saved.retry.max_delay_ms = 200;
    let startup = store.initialize(saved).unwrap();
    let config = ExecutionConfig::qwen(
        &endpoint,
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    assert_eq!(config.retry, RetryPolicy::DISABLED);
    let (daemon, mut client) = fixture
        .start_options(ServeOptions {
            execution: Some(config),
            settings: Some(SettingsBaseline::new(
                store.clone(),
                Some(startup.clone()),
                startup.settings.clone(),
            )),
            ..ServeOptions::default()
        })
        .await;
    let session = fixture.session(&mut client).await;

    let first = settings::turn(&mut client, &session, "first").await;
    let (mut call, _) = request(&listener).await;
    goals::unavailable(&mut call).await;
    let (mut call, body) = request(&listener).await;
    assert!(
        !body.to_string().contains("try again shortly"),
        "a failed attempt never enters the retried request"
    );
    reply(&mut call, &settings::stop()).await;
    let completed = finished_run(&mut client, first.id).await;
    assert_eq!(
        completed.state,
        RunState::Completed,
        "{:?}",
        completed.reason
    );
    assert_eq!(completed.model_retry, None, "the answer clears the record");
    let failures = attempt_failures(&mut client, session.active_branch).await;
    assert_eq!(failures.len(), 1);
    assert_eq!(
        (failures[0].cause, failures[0].retry_attempt),
        (Some(TransientCause::ServerError), Some(1))
    );

    let mut settings = startup.settings.clone();
    settings.retry.enabled = false;
    store.update(&startup.stamp, settings).unwrap();
    let second = settings::turn(&mut client, &session, "second").await;
    let (mut call, _) = request(&listener).await;
    goals::unavailable(&mut call).await;
    let blocked = finished_run(&mut client, second.id).await;
    assert_eq!(blocked.state, RunState::Blocked, "{:?}", blocked.reason);
    let retry = blocked.model_retry.unwrap();
    assert_eq!(
        (retry.attempt, retry.max_attempts, retry.status),
        (
            0,
            0,
            ModelRetryStatus::Failed {
                retry_not_before: None,
                final_transient: true
            }
        )
    );
    assert!(
        timeout(Duration::from_millis(400), listener.accept())
            .await
            .is_err(),
        "with retries off the failure is final"
    );
    drop(client);
    daemon.stop().await;
}

/// A response cut off before its end is retried as a whole. Each attempt
/// stays in history as a failed attempt, its partial tool call never runs or
/// reaches the next request, and the run blocks once the retries run out.
#[tokio::test]
async fn a_truncated_response_is_retried_and_its_partial_tool_call_never_runs() {
    let (listener, endpoint) = listener().await;
    let partial = "Visible interrupted progress.";
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let mut requests = Vec::new();
        for _ in 0..3 {
            let (mut stream, request) = request(&listener).await;
            let body = delta(
                json!({"content": partial,"tool_calls":[{"index":0,"id":"incomplete-write","type":"function","function":{"name":"write","arguments":"{\"path\":\"output.txt\","}}]}),
                Value::Null,
            );
            reply(&mut stream, &body).await;
            requests.push(request);
        }
        requests
    })));
    let fixture = Fixture::new();
    let (daemon, mut client) = start_retrying(&fixture, &endpoint, QUICK).await;
    let session = fixture.session(&mut client).await;
    let accepted = command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    );
    let run = receipt_run(&accepted);
    let stopped = finished_run(&mut client, run.id).await;
    assert_eq!(stopped.state, RunState::Blocked, "{:?}", stopped.reason);
    let retry = stopped.model_retry.unwrap();
    assert_eq!(
        (retry.attempt, retry.max_attempts, retry.cause, retry.status),
        (
            2,
            2,
            Some(TransientCause::StreamTruncated),
            ModelRetryStatus::Failed {
                retry_not_before: None,
                final_transient: true
            }
        )
    );

    let nodes = history(&mut client, session.active_branch).await;
    let attempts: Vec<_> = nodes
        .iter()
        .filter_map(|node| match &node.payload {
            NodePayload::InterruptedAssistant {
                content, failure, ..
            } => Some((content, failure.as_ref().unwrap().retry_attempt)),
            _ => None,
        })
        .collect();
    assert_eq!(
        attempts.iter().map(|(_, retry)| *retry).collect::<Vec<_>>(),
        [Some(1), Some(2), None]
    );
    for (content, _) in &attempts {
        assert!(
            content
                .iter()
                .any(|block| matches!(block, ContentBlock::Text { text, .. } if text == partial))
        );
        assert!(
            !content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolCall { .. }))
        );
    }
    assert!(invocations(&mut client, run.id).await.is_empty());
    assert!(!fixture.cwd.join("output.txt").exists());
    let requests = provider.finish().await;
    assert_eq!(requests.len(), 3);
    for retried in &requests[1..] {
        assert!(!retried.to_string().contains(partial));
        assert_eq!(retried["messages"], requests[0]["messages"]);
    }
    drop(client);
    daemon.stop().await;
}

/// A run waiting to retry keeps its active-work slot, as a run between tool
/// rounds does: with one slot, a turn in another chat is refused during the
/// backoff with the message clients retry, and the same command is accepted
/// once the first run completes.
#[tokio::test]
async fn a_backoff_keeps_its_active_run_slot() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let slow = RetryPolicy {
        base_delay_ms: 1_000,
        ..RetryPolicy::BASELINE
    };
    let (daemon, mut client) = start_retrying(&fixture, &endpoint, slow).await;
    let first_chat = fixture.session(&mut client).await;
    let other_chat = fixture.session(&mut client).await;
    let first = receipt_run(&command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&first_chat, 0))),
        )
        .await,
    ));
    let (mut call, _) = request(&listener).await;
    goals::unavailable(&mut call).await;
    let scheduled = bounded(async {
        loop {
            let run = get_run(&mut client, first.id).await;
            if run.state == RunState::Waiting {
                break run;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(matches!(
        scheduled.model_retry.as_ref().unwrap().status,
        ModelRetryStatus::Scheduled { .. }
    ));

    let other = prompt(&other_chat, 0);
    let refused = bounded(client.request(ClientAction::StartTurn(Box::new(other.clone())))).await;
    assert!(
        matches!(
            &refused,
            Err(RuntimeError::Remote(ProtocolError { code: ErrorCode::Busy, message, .. }))
                if message == "active-run limit reached; retry the same command ID"
        ),
        "{refused:?}"
    );
    // The timer can expire while the client reads the refusal. The
    // Scheduled record and the active-run refusal above establish both
    // facts without racing an extra round trip against the deadline.
    assert_eq!(scheduled.model_retry.unwrap().attempt, 1);

    let (mut call, _) = request(&listener).await;
    reply(&mut call, &settings::stop()).await;
    let completed = finished_run(&mut client, first.id).await;
    assert_eq!(completed.state, RunState::Completed);
    let accepted = receipt_run(&command(
        ask(&mut client, ClientAction::StartTurn(Box::new(other))).await,
    ));
    let (mut call, _) = request(&listener).await;
    reply(&mut call, &settings::stop()).await;
    assert_eq!(
        finished_run(&mut client, accepted.id).await.state,
        RunState::Completed
    );
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn restart_interrupts_a_scheduled_retry_without_a_request_and_resume_clears_it() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    drop(client);
    daemon.stop().await;

    // What an executor leaves behind when the daemon stops during a backoff:
    // the user turn, its failed attempt, and a scheduled retry.
    let partial = "partial text before the outage";
    let scheduled = {
        let mut durable = quip_store::Store::open(fixture.paths.database()).unwrap();
        let CommandResult::Run(run) = durable.execute(&prompt(&session, 0), 1_000).unwrap().result
        else {
            panic!("expected run");
        };
        durable
            .execute(
                &CommandRequest::new(Command::AppendNode {
                    session_id: session.id,
                    branch_id: session.active_branch,
                    expected_revision: 1,
                    id: NodeId::new(),
                    payload: NodePayload::InterruptedAssistant {
                        run_id: run.id,
                        content: vec![ContentBlock::text(partial)],
                        model: Some("fixture-qwen".into()),
                        usage: None,
                        reason: "Backend: Service Unavailable".into(),
                        partial_response: Value::Null,
                        failure: Some(AttemptFailure {
                            message: "Service Unavailable".into(),
                            cause: Some(TransientCause::ServerError),
                            retry_attempt: Some(1),
                            ..AttemptFailure::default()
                        }),
                    },
                    lease: Some(run.lease()),
                    consume_mail: None,
                }),
                1_100,
            )
            .unwrap();
        let CommandResult::Run(scheduled) = durable
            .execute(
                &CommandRequest::new(Command::RecordModelRetry {
                    lease: run.lease(),
                    update: ModelRetryUpdate::Schedule {
                        attempt: 1,
                        max_attempts: 2,
                        delay_ms: 2_000,
                        cause: TransientCause::ServerError,
                        error: "Service Unavailable".into(),
                    },
                }),
                1_200,
            )
            .unwrap()
            .result
        else {
            panic!("expected run");
        };
        assert_eq!(scheduled.state, RunState::Waiting);
        scheduled
    };

    // Its eligible time passed long ago, but a restart never sends the retry (Q1).
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let interrupted = get_run(&mut client, scheduled.id).await;
    assert_eq!(interrupted.state, RunState::Interrupted);
    assert_eq!(interrupted.reason.as_deref(), Some("daemon_interrupted"));
    assert!(interrupted.epoch > scheduled.epoch);
    let retry = interrupted.model_retry.clone().unwrap();
    assert_eq!(retry.status, ModelRetryStatus::Interrupted);
    assert_eq!(retry.attempt, 1);
    assert!(
        timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err(),
        "restart must not request the scheduled retry"
    );

    let resume = CommandRequest::new(Command::ResumeRun {
        run_id: scheduled.id,
        expected_epoch: interrupted.epoch,
    });
    let resumed = command(ask(&mut client, ClientAction::ResumeTurn(Box::new(resume))).await);
    assert_eq!(receipt_run(&resumed).model_retry, None);
    let (mut stream, request) = request(&listener).await;
    assert!(
        !request.to_string().contains(partial),
        "a failed attempt never enters the retried request"
    );
    reply(
        &mut stream,
        &(delta(json!({"content":"Recovered."}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    let completed = finished_run(&mut client, scheduled.id).await;
    assert_eq!(
        completed.state,
        RunState::Completed,
        "{:?}",
        completed.reason
    );
    assert_eq!(completed.model_retry, None);
    assert!(
        timeout(Duration::from_millis(40), listener.accept())
            .await
            .is_err(),
        "resume makes exactly one request"
    );
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn resume_after_a_checkpoint_delivers_queued_steering_before_the_follow_up() {
    Box::pin(resume_after_checkpoint(CheckpointCase::Automatic)).await;
}

#[tokio::test]
async fn resume_after_a_capacity_checkpoint_skips_the_partial_attempt_before_it() {
    Box::pin(resume_after_checkpoint(CheckpointCase::Partial)).await;
}

#[tokio::test]
async fn consecutive_checkpoints_keep_earlier_work_and_deliver_new_steering_on_resume() {
    Box::pin(resume_after_checkpoint(CheckpointCase::Repeated)).await;
}

#[tokio::test]
async fn a_permission_note_on_a_settled_result_does_not_delay_steering_after_compaction() {
    Box::pin(resume_after_checkpoint(CheckpointCase::Permission)).await;
}

#[tokio::test]
async fn a_permission_notice_after_a_checkpoint_still_delivers_steering_on_resume() {
    for compact_again in [false, true] {
        Box::pin(resume_after_checkpoint(CheckpointCase::Notice {
            compact_again,
        }))
        .await;
    }
}

enum CheckpointCase {
    Automatic,
    Partial,
    Repeated,
    Permission,
    Notice { compact_again: bool },
}

async fn resume_after_checkpoint(case: CheckpointCase) {
    const QUESTION: &str = "What did the listing show?";
    const LATER: &str = "Check the docs after this turn.";
    const DRAFT: &str = "Discarded partial answer.";
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let edited = matches!(case, CheckpointCase::Permission);
    let notice = matches!(case, CheckpointCase::Notice { .. });
    let (mut daemon, mut client, store) = if edited || notice {
        let store = permissions_live::saved(&fixture, endpoint.clone(), AgentPermissions::FULL);
        let (daemon, client) = Box::pin(permissions_live::start(&fixture, &store)).await;
        (daemon, client, store)
    } else {
        settings::context_daemon(&fixture, &endpoint).await
    };
    let session = fixture.session(&mut client).await;
    let prompt = "Keep the files private.\nList the files and report the count.";
    let run = settings::turn(&mut client, &session, prompt).await;
    let (mut call, _) = Box::pin(request(&listener)).await;
    let list = tool("list", "ls", json!({}));
    if edited {
        permissions_live::set_permissions(&store, permissions_live::NO_SHELL);
        reply(&mut call, &list).await;
        let (mut attempt, request) = Box::pin(request(&listener)).await;
        assert!(!permissions_live::advertised(&request, "bash"));
        reject_capacity(&mut attempt).await;
    } else if !matches!(case, CheckpointCase::Automatic) {
        reply(&mut call, &list).await;
        let (mut attempt, _) = Box::pin(request(&listener)).await;
        let draft = delta(json!({"content": DRAFT}), Value::Null);
        let error = r#"data: {"error":{"code":"context_length_exceeded","message":"Fixture context capacity exceeded"}}"#;
        reply(&mut attempt, &(draft + error + "\n\n")).await;
    } else {
        let long = delta(json!({"content":settings::long_answer()}), Value::Null);
        reply(&mut call, &(long + &silent_tool("list", "ls", json!({})))).await;
    }
    let (mut summary, body) = Box::pin(request(&listener)).await;
    assert!(settings::summarizes(&body));
    assert!(!body["messages"].to_string().contains(DRAFT));
    const RULE: &str = "- [privacy] Keep the files private.";
    const WORK: &str = "- [count] Report the file count.";
    let recap = format!(
        "## Standing user instructions\n{RULE}\n\n## Pending work\n{WORK}\n\nDirectory listing complete."
    );
    agents::say(&mut summary, &recap).await;

    // Hold the first parent request open. The checkpoint is the only
    // projected message, and neither queued input has reached the model.
    let (mut held, body) = Box::pin(request(&listener)).await;
    assert!(
        body["messages"]
            .to_string()
            .contains("Directory listing complete.")
    );
    let nodes = history(&mut client, session.active_branch).await;
    assert!(matches!(
        nodes.last().unwrap().payload,
        NodePayload::Compaction {
            first_kept: None,
            ..
        }
    ));
    let tools = invocations(&mut client, run.id).await;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].state, ToolState::Settled);
    if edited {
        assert!(nodes.iter().any(|node| matches!(
            node.payload,
            NodePayload::ContextEdit { target, replacement: Some(_) }
                if Some(target) == tools[0].result_node_id
        )));
    } else if !matches!(case, CheckpointCase::Automatic) {
        // History records this failure between the settled tool and the
        // checkpoint. It is neither an answer nor a new queue delivery.
        let diagnostic = &nodes[nodes.len() - 2];
        assert_eq!(diagnostic.parent, tools[0].result_node_id);
        assert!(matches!(
            &diagnostic.payload,
            NodePayload::InterruptedAssistant { content, partial_response, .. }
                if partial_response["capacity_recovery"] == true
                    && content.as_slice() == [ContentBlock::text(DRAFT)]
        ));
    }
    // A permission change after the checkpoint has to go in a
    // standalone note. The next restart can also put the note behind
    // another checkpoint. Later recaps omit the rule and the task.
    let repeats = match case {
        // Ten checkpoints cross a history page during recovery.
        CheckpointCase::Repeated => 9,
        CheckpointCase::Notice { compact_again } => usize::from(compact_again),
        _ => 0,
    };
    if notice {
        permissions_live::set_permissions(&store, permissions_live::NO_SHELL);
    }
    for _ in 0..repeats.max(usize::from(notice)) {
        drop(client);
        crash(&fixture, daemon).await;
        drop(held);
        (daemon, client) = if notice {
            Box::pin(permissions_live::start(&fixture, &store)).await
        } else {
            fixture.start(&endpoint).await
        };
        resume_interrupted(&mut client, &run).await;
        let (mut attempt, body) = Box::pin(memory::wire(&listener)).await;
        if notice {
            assert!(!permissions_live::advertised(&body, "bash"));
            assert!(
                body["messages"]
                    .to_string()
                    .contains("[Quip] Agent permissions changed.")
            );
            let nodes = history(&mut client, session.active_branch).await;
            assert!(matches!(&nodes.last().unwrap().payload,
                NodePayload::CustomMessage { kind, display: false, .. } if kind == "quip_permissions"
            ));
            if repeats == 0 {
                held = attempt;
                break;
            }
        }
        reject_capacity(&mut attempt).await;
        let (mut summary, body) = Box::pin(memory::wire(&listener)).await;
        assert!(settings::summarizes(&body));
        agents::say(&mut summary, "Directory listing complete.").await;
        let (next, body) = Box::pin(memory::wire(&listener)).await;
        let wire = body["messages"].to_string();
        assert!(wire.contains(RULE));
        assert!(wire.contains(WORK));
        held = next;
    }
    let nodes = history(&mut client, session.active_branch).await;
    assert_eq!(
        nodes
            .iter()
            .filter(|n| matches!(n.payload, NodePayload::Compaction { .. }))
            .count(),
        repeats + 1
    );
    let current = get_run(&mut client, run.id).await;
    for (kind, text) in [
        (QueuedInputKind::Steering, QUESTION),
        (QueuedInputKind::FollowUp, LATER),
    ] {
        queue_modes::queue(&mut client, &session, &current, kind, text).await;
    }
    drop(client);
    crash(&fixture, daemon).await;
    drop(held);

    let (daemon, mut client) = if edited || notice {
        Box::pin(permissions_live::start(&fixture, &store)).await
    } else {
        fixture.start(&endpoint).await
    };
    resume_interrupted(&mut client, &run).await;
    let (mut parent, body) = Box::pin(memory::wire(&listener)).await;
    if edited || notice {
        assert!(!permissions_live::advertised(&body, "bash"));
    }
    let wire = body["messages"].to_string();
    assert!(wire.contains("Directory listing complete."));
    assert!(wire.contains(RULE));
    assert!(wire.contains(WORK));
    assert!(!wire.contains(DRAFT));
    assert_eq!(wire.matches(QUESTION).count(), 1);
    assert_eq!(
        wire.matches("The user spoke while you were working")
            .count(),
        1
    );
    assert!(!wire.contains(LATER));
    agents::say(&mut parent, "No files.").await;
    let (mut follow_up, body) = Box::pin(request(&listener)).await;
    let wire = body["messages"].to_string();
    assert_eq!(wire.matches(QUESTION).count(), 1);
    assert_eq!(wire.matches(LATER).count(), 1);
    agents::say(&mut follow_up, "Reviewed.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    assert_eq!(invocations(&mut client, run.id).await, tools);
    drop(client);
    daemon.stop().await;
}

pub(super) async fn resume_interrupted(client: &mut Client, run: &Run) {
    let interrupted = get_run(client, run.id).await;
    assert_eq!(interrupted.state, RunState::Interrupted);
    let resume = CommandRequest::new(Command::ResumeRun {
        run_id: run.id,
        expected_epoch: interrupted.epoch,
    });
    command(ask(client, ClientAction::ResumeTurn(Box::new(resume))).await);
}
