use super::*;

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
