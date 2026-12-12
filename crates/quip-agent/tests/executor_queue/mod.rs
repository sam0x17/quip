//! Queued steering and follow-ups reach the run as the queue modes sampled
//! at each input boundary say, in batches bounded by the recent tail of the
//! policy the last request used.
use super::*;

fn queue(fixture: &Fixture, kind: QueuedInputKind, text: &str) {
    let mut store = fixture.journal.store.lock().unwrap();
    store
        .execute(
            &CommandRequest::new(Command::QueueInput {
                session_id: fixture.run.session_id,
                branch_id: fixture.run.branch_id,
                lease: fixture.run.lease(),
                input: QueuedInput {
                    id: NodeId::new(),
                    kind,
                    text: text.into(),
                    expanded: None,
                    attachments: Vec::new(),
                },
            }),
            1_000,
        )
        .unwrap();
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
    fixture.executor.policy.keep_recent_tokens = 9;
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

/// Without sampled modes, every boundary delivers one input, as before the
/// modes existed.
#[tokio::test]
async fn without_modes_each_boundary_delivers_one_input() {
    let server = FakeServer::start(vec![
        tool_reply("read-note", "read", json!({"path": "note.txt"})),
        answer("One."),
        answer("Two."),
    ])
    .await;
    let fixture = Fixture::new(server.endpoint.clone());
    std::fs::write(fixture.root.path().join("note.txt"), "note\n").unwrap();
    assert!(fixture.executor.queue_modes.is_none());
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
            vec!["steer one".into()],
            vec!["steer two".into()],
        ]
    );
}
