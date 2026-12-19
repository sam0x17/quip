//! A variable pool may queue again once it knows the actual request size.
use super::*;
use quip_agent::{
    bridge::ProviderSummarizer,
    compaction::{self, CompactionError, SummaryFailure},
    executor::{RunOptions, name_route_wait},
};
use quip_models::{ErrorKind, ModelError};

enum Step {
    Admit,
    Pressure,
    Redirect,
    Narrow(Arc<AtomicBool>),
    Wait,
}

#[derive(Default)]
pub(super) struct Script {
    steps: Mutex<VecDeque<Step>>,
    charges: Mutex<Vec<(u64, u64)>>,
    dropped: AtomicBool,
    pub(super) redirect: Notify,
}

impl Script {
    pub(super) async fn adjust(&self, input: u64, output: u64) -> Result<(), ModelError> {
        self.charges.lock().unwrap().push((input, output));
        let step = self.steps.lock().unwrap().pop_front().unwrap();
        match step {
            Step::Admit => Ok(()),
            Step::Pressure => Err(ModelError::new(ErrorKind::PoolPressure, "fixture pressure")),
            Step::Narrow(permission) => {
                tokio::task::yield_now().await;
                permission.store(false, Ordering::SeqCst);
                Ok(())
            }
            Step::Redirect => {
                let _guard = DropFlag(&self.dropped);
                self.redirect.notify_one();
                std::future::pending().await
            }
            Step::Wait => {
                let _guard = DropFlag(&self.dropped);
                name_route_wait(TurnWait::Queued { ahead: 2 });
                std::future::pending().await
            }
        }
    }
}

fn variable(steps: impl IntoIterator<Item = Step>) -> Arc<SharedRows> {
    Arc::new(SharedRows {
        settlement: Some(Script {
            steps: Mutex::new(steps.into_iter().collect()),
            ..Script::default()
        }),
        ..SharedRows::default()
    })
}

fn charges(rows: &SharedRows) -> Vec<(u64, u64)> {
    let script = rows.settlement.as_ref().unwrap();
    assert!(script.steps.lock().unwrap().is_empty());
    assert!(!rows.active.load(Ordering::SeqCst));
    script.charges.lock().unwrap().clone()
}

fn truncated() -> Reply {
    Reply {
        bytes: [
            delta(json!({"content":"discard"}), json!("length")),
            b"data: [DONE]\n\n".to_vec(),
        ]
        .concat(),
        hold_open: false,
        status: 200,
    }
}

#[tokio::test]
async fn settles_staged_mail_at_the_backend_count_and_retries_before_sending() {
    let server = FakeServer::start(vec![counted(), counted(), answer("Noted.")]).await;
    let mut fixture = Fixture::with_storage(counting(&server), true, true);
    let child = mail_execution::child_of(&fixture);
    let body = "The fixture value is 42.";
    let actor = mail_execution::running_child(&fixture, child);
    mail_execution::send_mail_as(
        &mut fixture.journal.store.lock().unwrap(),
        &fixture.executor.blobs,
        actor,
        (child, fixture.run.session_id),
        MailKind::Result,
        body,
    );
    let rows = variable([Step::Pressure, Step::Admit]);
    let clock = Arc::new(TestClock::default());
    enable_retry(&mut fixture, clock.clone());
    fixture.executor.inference_gate = Some(rows.clone());
    assert_eq!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Completed
    );
    assert_eq!(clock.delays(), [2_000]);
    assert_eq!(*rows.exclusive.lock().unwrap(), [false, true]);
    assert_eq!(rows.leases.load(Ordering::SeqCst), 0);
    assert_eq!(rows.counts.load(Ordering::SeqCst), 2);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    for request in &requests {
        assert_eq!(request.to_string().matches(body).count(), 1);
    }
    let charged = (3, requests[2]["max_tokens"].as_u64().unwrap());
    assert_eq!(charges(&rows), [charged, charged]);
    assert_eq!(*rows.sizes.lock().unwrap(), [charged]);
}

#[tokio::test]
async fn settles_summary_growth_after_length_and_resumes_the_larger_attempt() {
    let server = FakeServer::start(vec![
        capacity_error(),
        truncated(),
        answer("The earlier exchange."),
        answer("Finished."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let rows = variable([
        Step::Admit,
        Step::Admit,
        Step::Pressure,
        Step::Admit,
        Step::Admit,
    ]);
    let clock = Arc::new(TestClock::default());
    enable_retry(&mut fixture, clock.clone());
    fixture.executor.inference_gate = Some(rows.clone());
    assert_eq!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Completed
    );
    assert_eq!(clock.delays(), [2_000]);
    assert_eq!(checkpoints(&fixture), 1);
    assert_eq!(*rows.exclusive.lock().unwrap(), [false, true]);
    assert_eq!(rows.leases.load(Ordering::SeqCst), 0);
    let mut asked = charges(&rows);
    assert_eq!(asked.len(), 5);
    assert_eq!(asked[1].1, 4096);
    assert_eq!(asked[2].1, 8192);
    assert_eq!(asked[2], asked[3]);
    asked.remove(2);
    assert_eq!(*rows.sizes.lock().unwrap(), asked);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 4);
    for (request, (_, output)) in requests.iter().zip(asked) {
        assert_eq!(request["max_tokens"], output);
    }
}

#[tokio::test]
async fn settles_branch_summary_retries_without_ending_an_unsent_stream() {
    let server = FakeServer::start(vec![truncated()]).await;
    let fixture = Fixture::new(server.endpoint.clone());
    let rows = variable([Step::Admit, Step::Pressure]);
    let _lease = rows.acquire().unwrap();
    let mut provider = ProviderSummarizer::new(&fixture.executor.provider);
    provider.pool = Some(rows.as_ref());
    let result = compaction::summarize_abandoned_branch(
        &fixture.history(),
        &fixture.executor.blobs,
        fixture.executor.policy,
        None,
        &mut provider,
        &compaction::Cancellation::default(),
    )
    .await;
    assert!(matches!(
        result,
        Err(CompactionError::Provider(
            SummaryFailure::PoolExhausted { .. }
        ))
    ));
    let asked = charges(&rows);
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[0].1, 4096);
    assert_eq!(asked[1].1, 8192);
    assert_eq!(*rows.sizes.lock().unwrap(), asked[..1]);
    assert_eq!(server.finish().await.len(), 1);
}

#[tokio::test]
async fn boundary_pause_cancels_a_queued_reply_or_summary() {
    for summary in [false, true] {
        let (replies, steps) = if summary {
            (vec![capacity_error()], vec![Step::Admit, Step::Wait])
        } else {
            (Vec::new(), vec![Step::Wait])
        };
        let server = FakeServer::start(replies).await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        let rows = variable(steps);
        fixture.executor.inference_gate = Some(rows.clone());
        let observer = Arc::new(RecordingTurnObserver::new(fixture.journal.clone()));
        fixture.executor.observer = Some(observer.clone());
        let cancel = Cancellation::new();
        let stop = cancel.child_token();
        let interrupt = async {
            loop {
                observer.changed.notified().await;
                if observer.previews.lock().unwrap().iter().any(|item| {
                    item.snapshot.phase == TurnPhase::WaitingForModel
                        && item.snapshot.wait == Some(TurnWait::Queued { ahead: 2 })
                }) {
                    stop.cancel();
                    break;
                }
            }
        };
        let execute = fixture.executor.execute_with(
            fixture.run.lease(),
            cancel.clone(),
            RunOptions {
                generation_stop: Some(stop.clone()),
                ..RunOptions::default()
            },
        );
        let outcome = tokio::time::timeout(HANG, async {
            tokio::pin!(execute);
            tokio::select! {
                result = &mut execute => panic!("ended before queuing: {result:?}"),
                () = interrupt => execute.await.unwrap(),
            }
        })
        .await
        .unwrap();
        assert_eq!(
            outcome,
            TurnOutcome::Paused {
                reason: "paused at its boundary".into(),
            }
        );
        assert!(!cancel.is_cancelled());
        assert_eq!(rows.leases.load(Ordering::SeqCst), 0);
        assert!(
            rows.settlement
                .as_ref()
                .unwrap()
                .dropped
                .load(Ordering::SeqCst)
        );
        assert_eq!(charges(&rows).len(), 1 + usize::from(summary));
        assert_eq!(rows.sizes.lock().unwrap().len(), usize::from(summary));
        assert_eq!(checkpoints(&fixture), 0);
        assert_eq!(server.finish().await.len(), usize::from(summary));
    }
}

#[tokio::test]
async fn a_narrower_permission_after_settlement_recounts_before_sending() {
    let server = FakeServer::start(vec![counted(), counted(), answer("Done.")]).await;
    let mut fixture = Fixture::new(counting(&server));
    let shell = Arc::new(AtomicBool::new(true));
    let rows = variable([Step::Narrow(shell.clone()), Step::Admit]);
    fixture.executor.inference_gate = Some(rows.clone());
    fixture.executor.permission_ceiling = Some(Arc::new(move || {
        quip_agent::executor::Ceiling::Ready(AgentPermissions {
            shell: shell.load(Ordering::SeqCst),
            ..AgentPermissions::FULL
        })
    }));
    assert_eq!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Completed
    );
    assert_eq!(rows.leases.load(Ordering::SeqCst), 0);
    assert_eq!(rows.counts.load(Ordering::SeqCst), 2);
    assert_eq!(charges(&rows).len(), 2);
    assert_eq!(rows.sizes.lock().unwrap().len(), 1);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    for (index, request) in requests.iter().enumerate() {
        let tools = request["tools"].as_array().unwrap();
        assert_eq!(
            tools.iter().any(|tool| tool["function"]["name"] == "bash"),
            index == 0
        );
    }
}

#[tokio::test]
async fn a_reroute_drops_the_wait_before_admitting_the_unsent_reply_again() {
    let server = FakeServer::start(vec![answer("One reply.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let rows = variable([Step::Redirect, Step::Admit]);
    fixture.executor.inference_gate = Some(rows.clone());
    assert_eq!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Completed
    );
    assert!(
        rows.settlement
            .as_ref()
            .unwrap()
            .dropped
            .load(Ordering::SeqCst)
    );
    assert_eq!(rows.leases.load(Ordering::SeqCst), 0);
    assert_eq!(*rows.exclusive.lock().unwrap(), [false, false]);
    assert_eq!(charges(&rows).len(), 2);
    assert_eq!(rows.sizes.lock().unwrap().len(), 1);
    assert_eq!(server.finish().await.len(), 1);
}

async fn pause_streaming_summary(rows: Arc<SharedRows>) {
    let server = FakeServer::start(vec![
        capacity_error(),
        Reply {
            bytes: delta(json!({"content":"Incomplete summary"}), Value::Null),
            hold_open: true,
            status: 200,
        },
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    fixture.executor.inference_gate = Some(rows.clone());
    let original = fixture.history();
    let cancellation = Cancellation::new();
    let stop = cancellation.child_token();
    let execute = fixture.executor.execute_with(
        fixture.run.lease(),
        cancellation.clone(),
        RunOptions {
            generation_stop: Some(stop.clone()),
            ..RunOptions::default()
        },
    );
    let interrupt = async {
        server.http.wait_for_replies(2).await;
        assert!(rows.active.load(Ordering::SeqCst));
        stop.cancel();
    };
    let (outcome, ()) = tokio::time::timeout(HANG, async { tokio::join!(execute, interrupt) })
        .await
        .expect("a parent pause stops the unfinished summary stream");
    assert_eq!(
        outcome.unwrap(),
        TurnOutcome::Paused {
            reason: "paused at its boundary".into(),
        }
    );
    assert!(!cancellation.is_cancelled());
    assert_eq!(fixture.saved_run().state, RunState::Paused);
    assert_eq!(fixture.history(), original);
    assert_eq!(rows.leases.load(Ordering::SeqCst), 0);
    // The lease must drain the abandoned stream. Calling end would
    // incorrectly acknowledge a completed response to the pool.
    assert!(rows.active.load(Ordering::SeqCst));
    assert_eq!(server.finish().await.len(), 2);
}

#[tokio::test]
async fn boundary_pause_stops_a_streaming_summary_on_a_fixed_row() {
    pause_streaming_summary(Arc::new(SharedRows::default())).await;
}

#[tokio::test]
async fn boundary_pause_stops_a_streaming_summary_after_settlement() {
    pause_streaming_summary(variable([Step::Admit, Step::Admit])).await;
}

#[tokio::test]
async fn blocking_images_while_waiting_rebuilds_the_unsent_request() {
    use crate::image_execution::{screenshot, sent_images, user_image};

    let server = FakeServer::start(vec![answer("Received text.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let shown = Arc::new(AtomicBool::new(true));
    let rows = variable([Step::Narrow(shown.clone()), Step::Admit]);
    fixture.executor.inference_gate = Some(rows.clone());
    fixture.executor.image_policy = Some(Arc::new(move || !shown.load(Ordering::SeqCst)));
    fixture.append(user_image("Example", screenshot(&fixture, 0)));

    assert_eq!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Completed
    );
    let requests = server.finish().await;
    assert_eq!(requests.len(), 1);
    assert!(sent_images(&requests[0]).is_empty());
    assert!(
        requests[0]
            .to_string()
            .contains(quip_agent::bridge::BLOCKED_IMAGE_TEXT)
    );
    assert_eq!(charges(&rows).len(), 2);
    assert_eq!(rows.sizes.lock().unwrap().len(), 1);
}
