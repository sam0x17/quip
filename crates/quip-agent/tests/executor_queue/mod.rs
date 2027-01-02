//! Queued steering and follow-ups reach the run as the queue modes sampled
//! at each input boundary say. Mid-turn steering respects the recent tail
//! of the last routed policy or the configured policy on resume.
use super::*;

pub(super) fn queue(fixture: &Fixture, kind: QueuedInputKind, text: &str) -> NodeId {
    let mut store = fixture.journal.store.lock().unwrap();
    let id = NodeId::new();
    store
        .execute(
            &CommandRequest::new(Command::QueueInput {
                session_id: fixture.run.session_id,
                branch_id: fixture.run.branch_id,
                lease: fixture.run.lease(),
                input: QueuedInput {
                    id,
                    kind,
                    text: text.into(),
                    expanded: None,
                    attachments: Vec::new(),
                },
            }),
            1_000,
        )
        .unwrap();
    id
}

/// The user messages that end `request`, oldest first.
fn trailing_user_texts(request: &Value) -> Vec<String> {
    let mut texts: Vec<String> = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .take_while(|message| message["role"] == "user")
        .map(|message| match &message["content"] {
            Value::String(text) => text.clone(),
            Value::Array(parts) => parts
                .iter()
                .filter_map(|part| part["text"].as_str())
                .collect(),
            other => panic!("unexpected user content {other}"),
        })
        .collect();
    texts.reverse();
    texts
}

/// Modes that change from one sample to the next: each input boundary
/// takes the next entry, and the last one stays.
fn scripted(
    modes: Vec<QueueModes>,
) -> (Arc<dyn Fn() -> QueueModes + Send + Sync>, Arc<AtomicUsize>) {
    let samples = Arc::new(AtomicUsize::new(0));
    let counted = samples.clone();
    let sample = Arc::new(move || {
        let index = counted.fetch_add(1, Ordering::SeqCst);
        modes[index.min(modes.len() - 1)]
    });
    (sample, samples)
}

const ALL_STEERING: QueueModes = QueueModes {
    steering: QueueMode::All,
    follow_up: QueueMode::OneAtATime,
};

#[tokio::test]
async fn immediate_steering_replaces_only_the_unaccepted_stream_and_never_dispatches_its_tool() {
    let server = FakeServer::start(vec![
        Reply {
            bytes: delta(
                json!({
                    "content": "unfinished answer",
                    "tool_calls": [{
                        "index": 0, "id": "draft", "type": "function",
                        "function": {"name": "write", "arguments": "{\"path\":\"abandoned.txt\""}
                    }]
                }),
                Value::Null,
            ),
            hold_open: true,
            status: 200,
        },
        answer("Steered."),
        answer("Follow-up done."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let observer = Arc::new(RecordingTurnObserver::new(fixture.journal.clone()));
    fixture.executor.observer = Some(observer.clone());
    let sampled = Arc::new(Notify::new());
    let signal = sampled.clone();
    fixture.executor.queue_modes = Some(Arc::new(move || {
        signal.notify_one();
        QueueModes::default()
    }));
    let lease = fixture.run.lease();
    let (send, receive) = tokio::sync::mpsc::channel(4);
    let steer = async {
        let stream_id = loop {
            let latest = observer
                .previews
                .lock()
                .unwrap()
                .last()
                .filter(|event| !event.snapshot.tools.is_empty())
                .map(|event| event.snapshot.stream_id.clone());
            if let Some(id) = latest {
                break id;
            }
            observer.changed.notified().await;
        };
        queue(&fixture, QueuedInputKind::FollowUp, "later");
        queue(&fixture, QueuedInputKind::Steering, "now");
        let queued = || {
            fixture
                .journal
                .store
                .lock()
                .unwrap()
                .queued_inputs(fixture.run.session_id, fixture.run.branch_id)
                .unwrap()
        };
        let input_id = queued()[0].id.unwrap();

        // A saved edit raced the first keypress. The original request must
        // remain live and the next input must remain in its own queue.
        send.try_send(SteeringRequest {
            lease,
            stream_id: stream_id.clone(),
            input_id: NodeId::new(),
        })
        .unwrap();
        sampled.notified().await;
        assert_eq!(queued()[0].id, Some(input_id));
        assert!(fixture.tools().is_empty());
        // Another client's stale request arrives before the executor
        // polls either signal. It cannot overwrite this valid one.
        for id in [input_id, NodeId::new()] {
            send.try_send(SteeringRequest {
                lease,
                stream_id: stream_id.clone(),
                input_id: id,
            })
            .unwrap();
        }
        input_id
    };
    let options = quip_agent::executor::RunOptions {
        steering: Some(receive),
        ..Default::default()
    };
    let (outcome, input_id) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            fixture
                .executor
                .execute_with(lease, Cancellation::new(), options),
            steer
        )
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), TurnOutcome::Completed);
    assert_eq!(
        fixture
            .history()
            .iter()
            .filter(|node| node.id == input_id)
            .count(),
        1
    );
    assert!(fixture.tools().is_empty());
    assert!(!fixture.root.path().join("abandoned.txt").exists());
    let mut requests = server.finish_payloads(false).await;
    assert_eq!(requests.len(), 3);
    assert!(
        requests[1]
            .to_string()
            .contains("Before any tool call or progress update")
    );
    assert!(
        requests[2]
            .to_string()
            .contains("Before any tool call or progress update")
    );
    for request in &mut requests {
        quip_test_support::http::check_request_clock(request);
    }
    assert!(!requests[1].to_string().contains("unfinished answer"));
    assert!(!requests[1].to_string().contains("abandoned.txt"));
    assert_eq!(trailing_user_texts(&requests[1]).last().unwrap(), "now");
    assert_eq!(trailing_user_texts(&requests[2]), ["later"]);
}

#[tokio::test]
async fn immediate_steering_can_compact_the_changed_request_once() {
    const LIMIT: u64 = 65_536;
    for still_over in [false, true] {
        let mut replies = vec![
            local_count(55_000, LIMIT),
            local_count(512, LIMIT), // Fixed prompt before the first summary.
            answer("Original task."),
            local_count(1_024, LIMIT),
            Reply {
                bytes: delta(json!({"content":"Discard this draft."}), Value::Null),
                hold_open: true,
                status: 200,
            },
            // The new input pushes the request over the window with output reserved.
            local_count(58_000, LIMIT),
            answer("Original task retained."),
            local_count(if still_over { 58_000 } else { 1_024 }, LIMIT),
        ];
        if !still_over {
            replies.push(answer("Done."));
        }
        let server = FakeServer::start(replies).await;
        let mut fixture = counted_fixture(&server, false, LIMIT);
        let observer = Arc::new(RecordingTurnObserver::new(fixture.journal.clone()));
        fixture.executor.observer = Some(observer.clone());
        let lease = fixture.run.lease();
        let (send, receive) = tokio::sync::mpsc::channel(1);
        let steer = async {
            server.http.wait_for_replies(5).await;
            let previews = observer.previews.lock().unwrap();
            let preview = &previews.last().unwrap().snapshot;
            assert_eq!(preview.phase, TurnPhase::Generating);
            let input_id = queue(&fixture, QueuedInputKind::Steering, "Add a chart.");
            send.try_send(SteeringRequest {
                lease,
                stream_id: preview.stream_id.clone(),
                input_id,
            })
            .unwrap();
            input_id
        };
        let options = quip_agent::executor::RunOptions {
            steering: Some(receive),
            ..Default::default()
        };
        let (outcome, id) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                fixture
                    .executor
                    .execute_with(lease, Cancellation::new(), options),
                steer
            )
        })
        .await
        .unwrap();
        let outcome = outcome.unwrap();
        if still_over {
            assert!(matches!(
                outcome,
                TurnOutcome::Blocked { reason } if reason.contains("exceeds model capacity")
            ));
        } else {
            assert_eq!(outcome, TurnOutcome::Completed);
        }
        let history = fixture.history();
        assert_eq!(history.iter().filter(|node| node.id == id).count(), 1);
        assert_eq!(
            history
                .iter()
                .filter(|node| matches!(node.payload, NodePayload::Compaction { .. }))
                .count(),
            2
        );
        let requests = server.finish().await;
        let summary = requests[6]["messages"].to_string();
        assert!(summary.contains("Original task."));
        // The latest steering survives verbatim outside the summary.
        assert!(!summary.contains("Add a chart."));
        assert!(!summary.contains("Discard this draft."));
        if !still_over {
            assert_eq!(
                requests[8]["messages"]
                    .to_string()
                    .matches("Add a chart.")
                    .count(),
                1
            );
            assert!(
                requests[8]["messages"]
                    .to_string()
                    .contains("Original task retained.")
            );
        }
    }
}

#[tokio::test]
async fn queued_messages_get_one_reply_reminder_before_work_continues() {
    let server = FakeServer::start(vec![
        tool_reply("read-note", "read", json!({"path": "note.txt"})),
        tool_reply("read-other", "read", json!({"path": "other.txt"})),
        answer("Both checked."),
    ])
    .await;
    let fixture = Fixture::new(server.endpoint.clone());
    for name in ["note.txt", "other.txt"] {
        std::fs::write(fixture.root.path().join(name), "note").unwrap();
    }
    queue(
        &fixture,
        QueuedInputKind::Steering,
        "Keep both files private.",
    );
    queue(&fixture, QueuedInputKind::Steering, "Can you confirm?");
    let result = fixture
        .executor
        .execute(fixture.run.lease(), Cancellation::new())
        .await
        .unwrap();
    assert_eq!(result, TurnOutcome::Completed);

    let reminder = "The user spoke while you were working";
    let mut requests = server.finish_payloads(false).await;
    assert_eq!(requests.len(), 3);
    for (index, request) in requests.iter_mut().enumerate() {
        let wire = request["messages"].to_string();
        assert_eq!(wire.matches(reminder).count(), usize::from(index == 1));
        quip_test_support::http::check_request_clock(request);
    }
    assert_eq!(
        trailing_user_texts(&requests[1]),
        ["Keep both files private.", "Can you confirm?"]
    );
    assert!(
        !serde_json::to_string(&fixture.history())
            .unwrap()
            .contains(reminder)
    );
}

/// Steering queued during a turn arrives together after its tool group, each
/// input its own user message; the follow-ups wait for the final response,
/// one at a time until a changed mode delivers the rest together.
#[tokio::test]
async fn each_boundary_delivers_as_the_modes_sampled_there_say() {
    let server = FakeServer::start(vec![
        tool_reply("read-note", "read", json!({"path": "note.txt"})),
        answer("Steered."),
        answer("First follow-up done."),
        answer("Rest done."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    std::fs::write(fixture.root.path().join("note.txt"), "note\n").unwrap();
    let (sample, samples) = scripted(vec![
        ALL_STEERING,
        ALL_STEERING,
        QueueModes {
            steering: QueueMode::OneAtATime,
            follow_up: QueueMode::All,
        },
    ]);
    fixture.executor.queue_modes = Some(sample);
    queue(&fixture, QueuedInputKind::FollowUp, "follow one");
    queue(&fixture, QueuedInputKind::Steering, "steer one");
    queue(&fixture, QueuedInputKind::FollowUp, "follow two");
    queue(&fixture, QueuedInputKind::Steering, "steer two");
    queue(&fixture, QueuedInputKind::FollowUp, "follow three");

    let outcome = fixture
        .executor
        .execute(fixture.run.lease(), Cancellation::new())
        .await
        .unwrap();
    assert_eq!(outcome, TurnOutcome::Completed);
    let requests = server.finish().await;
    let delivered: Vec<Vec<String>> = requests.iter().map(trailing_user_texts).collect();
    assert_eq!(
        delivered,
        [
            vec!["Write a file, read it, and report.".to_owned()],
            vec!["steer one".into(), "steer two".into()],
            vec!["follow one".into()],
            vec!["follow two".into(), "follow three".into()],
        ]
    );
    // The boundary after the tool group, then the final response of each
    // of the three answers.
    assert_eq!(samples.load(Ordering::SeqCst), 4);
    assert!(
        fixture
            .journal
            .store
            .lock()
            .unwrap()
            .queued_inputs(fixture.run.session_id, fixture.run.branch_id)
            .unwrap()
            .is_empty()
    );
}

/// An `all` delivery takes no more text than the recent tail of the last
/// request's policy holds, and always at least one input; the rest wait for
/// the next boundary.
#[tokio::test]
async fn an_all_delivery_fits_the_recent_tail_of_the_last_request() {
    let server = FakeServer::start(vec![
        tool_reply("read-note", "read", json!({"path": "note.txt"})),
        answer("Two read."),
        answer("Third read."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    std::fs::write(fixture.root.path().join("note.txt"), "note\n").unwrap();
    // Nine tokens of recent tail hold eight bytes of text.
    fixture.executor.policy = fixture.executor.policy.with_overrides(ContextOverrides {
        keep_recent: Some(100),
        reconstruction: Some(18),
        ..Default::default()
    });
    assert_eq!(fixture.executor.policy.view().keep_recent.tokens, 9);
    assert_eq!(fixture.executor.policy.recent_tail_bytes(), 8);
    fixture.executor.queue_modes = Some(Arc::new(|| ALL_STEERING));
    for text in ["aaaa", "bbbb", "cccc"] {
        queue(&fixture, QueuedInputKind::Steering, text);
    }

    let outcome = fixture
        .executor
        .execute(fixture.run.lease(), Cancellation::new())
        .await
        .unwrap();
    assert_eq!(outcome, TurnOutcome::Completed);
    let requests = server.finish().await;
    let delivered: Vec<Vec<String>> = requests.iter().map(trailing_user_texts).collect();
    assert_eq!(
        delivered,
        [
            vec!["Write a file, read it, and report.".to_owned()],
            vec!["aaaa".into(), "bbbb".into()],
            vec!["cccc".into()],
        ]
    );
}

/// A chat ceiling below the configured window keeps a smaller recent tail.
/// Steering after a tool group is bounded by the tail of the request before
/// it, made under that ceiling, not by the configured policy's.
#[tokio::test]
async fn a_batch_follows_the_ceiling_of_the_request_before_it() {
    let server = FakeServer::start(vec![
        tool_reply("read-note", "read", json!({"path": "note.txt"})),
        answer("Two read."),
        answer("Third read."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    std::fs::write(fixture.root.path().join("note.txt"), "note\n").unwrap();
    fixture.executor.inference_router = Some(Arc::new(CeilingRouter {
        full_context: false,
        provider: fixture.executor.provider.clone(),
        ceiling: Some(65_536),
        limit: None,
        estimator: None,
    }));
    // The configured policy's tail would hold all three inputs; the
    // ceiling's holds two.
    let configured = fixture.executor.policy;
    assert_eq!(configured.recent_tail_bytes(), 29_127);
    let ceiling = configured.with_ceiling(Some(65_536)).unwrap();
    assert_eq!(ceiling.recent_tail_bytes(), 3_640);
    fixture.executor.queue_modes = Some(Arc::new(|| ALL_STEERING));
    let texts = ["a", "b", "c"].map(|letter| letter.repeat(1_500));
    for text in &texts {
        queue(&fixture, QueuedInputKind::Steering, text);
    }

    let outcome = fixture
        .executor
        .execute(fixture.run.lease(), Cancellation::new())
        .await
        .unwrap();
    assert_eq!(outcome, TurnOutcome::Completed);
    let requests = server.finish().await;
    let delivered: Vec<Vec<String>> = requests.iter().map(trailing_user_texts).collect();
    assert_eq!(
        delivered,
        [
            vec!["Write a file, read it, and report.".to_owned()],
            vec![texts[0].clone(), texts[1].clone()],
            vec![texts[2].clone()],
        ]
    );
}

/// After a restart the executor can deliver the pending batch together
/// even before the first provider request resolves the route.
#[tokio::test]
async fn a_resumed_run_delivers_its_follow_ups_in_one_request() {
    let server = FakeServer::start(vec![answer("All done.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    fixture.executor.inference_router = Some(Arc::new(CeilingRouter {
        full_context: false,
        provider: fixture.executor.provider.clone(),
        ceiling: Some(65_536),
        limit: None,
        estimator: None,
    }));
    fixture.append(NodePayload::Message(Message::text(
        Role::Assistant,
        "Reported before the restart.",
    )));
    fixture.executor.queue_modes = Some(Arc::new(|| QueueModes {
        steering: QueueMode::All,
        follow_up: QueueMode::All,
    }));
    // The batch fits the window but exceeds even the configured recent tail.
    let texts = ["a", "b", "c"].map(|letter| letter.repeat(10_000));
    assert!(fixture.executor.policy.recent_tail_bytes() < 30_000);
    for text in &texts {
        queue(&fixture, QueuedInputKind::FollowUp, text);
    }

    let outcome = fixture
        .executor
        .execute(fixture.run.lease(), Cancellation::new())
        .await
        .unwrap();
    assert_eq!(outcome, TurnOutcome::Completed);
    let requests = server.finish().await;
    let delivered: Vec<Vec<String>> = requests.iter().map(trailing_user_texts).collect();
    assert_eq!(delivered, [texts.to_vec()]);
}

/// With no sampler, the executor uses the settings defaults.
#[tokio::test]
async fn default_modes_batch_steering_after_tools_and_follow_ups_at_the_end() {
    let server = FakeServer::start(vec![
        tool_reply("read-note", "read", json!({"path": "note.txt"})),
        answer("Steered."),
        answer("Both follow-ups."),
    ])
    .await;
    let fixture = Fixture::new(server.endpoint.clone());
    std::fs::write(fixture.root.path().join("note.txt"), "note\n").unwrap();
    assert!(fixture.executor.queue_modes.is_none());
    queue(&fixture, QueuedInputKind::FollowUp, "follow one");
    queue(&fixture, QueuedInputKind::FollowUp, "follow two");
    queue(&fixture, QueuedInputKind::Steering, "steer one");
    queue(&fixture, QueuedInputKind::Steering, "steer two");

    let outcome = fixture
        .executor
        .execute(fixture.run.lease(), Cancellation::new())
        .await
        .unwrap();
    assert_eq!(outcome, TurnOutcome::Completed);
    let requests = server.finish().await;
    let delivered: Vec<Vec<String>> = requests.iter().map(trailing_user_texts).collect();
    assert_eq!(
        delivered,
        [
            vec!["Write a file, read it, and report.".to_owned()],
            vec!["steer one".into(), "steer two".into()],
            vec!["follow one".into(), "follow two".into()],
        ]
    );
}
