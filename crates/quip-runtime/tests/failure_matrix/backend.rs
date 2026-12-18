//! Daemon-level connection failures using the turn and goal fixtures.

use super::*;
use quip_test_support::{
    http::refused_endpoint, provider::FakeProvider, sse, store_oracle::consistent,
};

pub(super) async fn quiet(provider: &FakeProvider, expected: usize) {
    let mut arrivals = provider.http().arrivals();
    assert_eq!(*arrivals.borrow_and_update(), expected);
    assert!(
        timeout(Duration::from_secs(2), arrivals.changed())
            .await
            .is_err(),
        "a blocked run must wait for an explicit resume"
    );
}

pub(super) async fn resume(client: &mut Client, blocked: &Run) {
    let resume = CommandRequest::new(Command::ResumeRun {
        run_id: blocked.id,
        expected_epoch: blocked.epoch,
    });
    let outcome = command(ask(client, ClientAction::ResumeTurn(Box::new(resume))).await);
    assert_eq!(receipt_run(&outcome).model_retry, None);
    let after = finished_run(client, blocked.id).await;
    assert_eq!(after.state, RunState::Completed, "{:?}", after.reason);
}

#[tokio::test]
async fn refused_endpoint_blocks_without_retrying_and_resumes_when_it_returns() {
    for reservation in 0..2 {
        let fixture = Fixture::new();
        let endpoint = refused_endpoint();
        let (daemon, mut client) = fixture.start(&endpoint).await;
        let session = fixture.session(&mut client).await;
        let text = "Remember the synthetic result.";
        let run = settings::turn(&mut client, &session, text).await;
        let blocked = finished_run(&mut client, run.id).await;
        assert_eq!(blocked.state, RunState::Blocked, "{:?}", blocked.reason);
        let retry = blocked.model_retry.as_ref().unwrap();
        assert_eq!(retry.cause, Some(TransientCause::Connect));
        assert_eq!((retry.attempt, retry.max_attempts), (0, 0));
        assert!(matches!(
            retry.status,
            ModelRetryStatus::Failed {
                final_transient: true,
                ..
            }
        ));
        let before = history(&mut client, session.active_branch).await;
        assert_eq!(
            before
                .iter()
                .filter(|node| matches!(node.payload, NodePayload::InterruptedAssistant { .. }))
                .count(),
            1
        );

        // Goal attempts have their own backoff, even with model retries
        // disabled. Once that budget is spent the same run can resume.
        let goal_session = fixture.session(&mut client).await;
        let create = goals::create(goal_session.id);
        let goal = GoalId(create.id.0);
        goals::submit(&mut client, &create).await;
        let stopped =
            goals::await_status(&mut client, goal_session.id, goal, GoalStatusKind::Blocked).await;
        assert_eq!(stopped.work_items[0].consecutive_unchanged, 3);
        assert!(stopped.work_items[0].last_failure.is_some());
        let attempts = history(&mut client, goal_session.active_branch).await;
        let causes = attempts.iter().filter_map(|node| match &node.payload {
            NodePayload::InterruptedAssistant {
                failure: Some(failure),
                ..
            } => failure.cause,
            _ => None,
        });
        assert_eq!(causes.collect::<Vec<_>>(), [TransientCause::Connect; 3]);

        // A closed port cannot count incoming requests. The durable failure
        // counts the first attempt, then a listening provider catches any leak.
        let provider = match FakeProvider::start_on(
            &endpoint,
            vec![
                sse::answer("Recovered."),
                sse::answer(&goals::completion("Checked the result.", &[])),
            ],
        )
        .await
        {
            Err(error) if error.kind() == ErrorKind::AddrInUse && reservation == 0 => {
                daemon.stop().await;
                continue;
            }
            result => result.unwrap(),
        };
        quiet(&provider, 0).await;
        resume(&mut client, &blocked).await;
        assert!(
            history(&mut client, session.active_branch)
                .await
                .starts_with(&before)
        );
        let restart = GoalRequest {
            id: CommandId::new(),
            session_id: goal_session.id,
            command: GoalUserCommand::Resume {
                target: GoalTarget {
                    id: goal,
                    revision: stopped.record.revision,
                },
                retry_item: None,
            },
        };
        goals::submit(&mut client, &restart).await;
        goals::await_status(&mut client, goal_session.id, goal, GoalStatusKind::Complete).await;
        daemon.stop().await;
        let bodies = provider.finish().await;
        assert_eq!(bodies.len(), 2);
        assert!(
            bodies[1]["messages"]
                .to_string()
                .contains("Cover the fixture")
        );
        assert!(bodies[0]["messages"].to_string().contains(text));
        consistent(&fixture.paths.database());
        return;
    }
    unreachable!()
}

#[tokio::test]
async fn refused_endpoint_retries_within_the_configured_budget() {
    let fixture = Fixture::new();
    let provider = FakeProvider::start(vec![sse::transient_503(); 3]).await;
    let policy = quip_runtime::RetryPolicy {
        max_retries: 2,
        base_delay_ms: 100,
        max_delay_ms: 200,
        ..retry::QUICK
    };
    let (daemon, mut client) = retry::start_retrying(&fixture, &provider.endpoint(), policy).await;
    let session = fixture.session(&mut client).await;
    let run = settings::turn(&mut client, &session, "Check once.").await;
    let blocked = finished_run(&mut client, run.id).await;
    assert_eq!(blocked.state, RunState::Blocked, "{:?}", blocked.reason);
    let retry = blocked.model_retry.unwrap();
    assert_eq!(retry.cause, Some(TransientCause::ServerError));
    assert_eq!((retry.attempt, retry.max_attempts), (2, 2));
    assert!(matches!(
        retry.status,
        ModelRetryStatus::Failed {
            final_transient: true,
            ..
        }
    ));
    daemon.stop().await;
    let mut requests = provider.finish().await;
    for body in &mut requests {
        quip_test_support::http::check_request_clock(body);
    }
    assert_eq!(requests.len(), 3);
    assert!(
        requests
            .iter()
            .all(|r| r["messages"] == requests[0]["messages"])
    );
    consistent(&fixture.paths.database());
}
