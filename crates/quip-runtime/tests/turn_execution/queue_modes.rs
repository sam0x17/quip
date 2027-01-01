use super::*;
use quip_runtime::{ServeOptions, Settings, SettingsBaseline, SettingsSnapshot, SettingsStore};

/// A daemon started from `saved`, so each run reads the saved settings at
/// its boundaries, with `note.txt` in the chat's directory to read.
async fn start_saved(
    fixture: &Fixture,
    endpoint: &str,
    saved: Settings,
) -> (Daemon, Client, SettingsStore, SettingsSnapshot) {
    fs::write(fixture.cwd.join("note.txt"), "contents of the saved note\n").unwrap();
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let startup = store.initialize(saved).unwrap();
    let (daemon, client) = start_snapshot(fixture, endpoint, &store, &startup).await;
    (daemon, client, store, startup)
}

async fn start_snapshot(
    fixture: &Fixture,
    endpoint: &str,
    store: &SettingsStore,
    startup: &SettingsSnapshot,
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
    fixture
        .start_options(ServeOptions {
            execution: Some(config),
            settings: Some(SettingsBaseline::new(
                store.clone(),
                Some(startup.clone()),
                startup.settings.clone(),
            )),
            ..ServeOptions::default()
        })
        .await
}

pub(super) async fn queue(
    client: &mut Client,
    session: &Session,
    run: &Run,
    kind: QueuedInputKind,
    text: &str,
) {
    command(
        ask(
            client,
            ClientAction::Execute(Box::new(CommandRequest::new(Command::QueueInput {
                session_id: session.id,
                branch_id: session.active_branch,
                lease: run.lease(),
                input: QueuedInput {
                    id: NodeId::new(),
                    kind,
                    text: text.into(),
                    expanded: None,
                    attachments: Vec::new(),
                },
            }))),
        )
        .await,
    );
}

async fn queued(client: &mut Client, session: &Session) -> Vec<String> {
    let ServerResult::QueuedInputs(inputs) = ask(
        client,
        ClientAction::GetQueuedInputs {
            session_id: session.id,
            branch_id: session.active_branch,
        },
    )
    .await
    else {
        panic!("expected queued inputs");
    };
    inputs.into_iter().map(|input| input.preview).collect()
}

/// The texts of the user messages that end `request`, after its last
/// assistant or tool message: what the last boundary delivered.
fn delivered(request: &Value) -> Vec<String> {
    let messages = request["messages"].as_array().unwrap();
    let start = messages
        .iter()
        .rposition(|message| message["role"] != "user")
        .map_or(0, |index| index + 1);
    messages[start..]
        .iter()
        .map(|message| match &message["content"] {
            Value::String(text) => text.clone(),
            Value::Array(parts) => parts
                .iter()
                .filter_map(|part| part["text"].as_str())
                .collect(),
            other => panic!("unexpected user content {other}"),
        })
        .collect()
}

/// An immediate read should finish before a separate tool-free reply
/// starts. Steering goes to the ordinary request with the real result.
fn assert_read_completed(body: &Value) {
    assert!(
        body["tools"]
            .as_array()
            .is_some_and(|tools| !tools.is_empty())
    );
    let result = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|message| message["role"] == "tool")
        .unwrap();
    assert!(
        result["content"]
            .to_string()
            .contains("contents of the saved note"),
        "{result}"
    );
}

fn read_note() -> String {
    tool("read-note", "read", json!({"path": "note.txt"}))
}

/// Even the complete-looking call before the cutoff belongs to the
/// discarded response. Neither write may enter ordinary tool dispatch.
fn unfinished_writes() -> String {
    delta(
        json!({"tool_calls":[
            {"index":0,"id":"discard","type":"function","function":{
                "name":"write","arguments":json!({"path":"discard.txt","content":"discarded payload"}).to_string()
            }},
            {"index":1,"id":"incomplete","type":"function","function":{
                "name":"write","arguments":r#"{"path":"unfinished.txt","content":"partial payload"#
            }}
        ]}),
        json!("length"),
    ) + "data: [DONE]\n\n"
}

#[tokio::test]
async fn a_write_cutoff_keeps_settled_work_and_delivers_steering_once_before_recovery() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client, _, _) = start_saved(&fixture, &endpoint, Settings::default()).await;
    let session = fixture.session(&mut client).await;
    let run = settings::turn(&mut client, &session, "Write the report.").await;
    let (mut first, _) = request(&listener).await;
    reply(
        &mut first,
        &tool(
            "accepted",
            "write",
            json!({"path":"kept.txt","content":"saved"}),
        ),
    )
    .await;
    let (mut cutoff, _) = request(&listener).await;
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("kept.txt")).unwrap(),
        "saved"
    );

    let steering = "Stop writing and summarize the results.";
    queue(
        &mut client,
        &session,
        &run,
        QueuedInputKind::Steering,
        steering,
    )
    .await;
    reply(&mut cutoff, &unfinished_writes()).await;
    let (mut recovery, body) = request(&listener).await;
    assert_eq!(get_run(&mut client, run.id).await.lease(), run.lease());
    assert_eq!(delivered(&body), [steering]);
    assert!(queued(&mut client, &session).await.is_empty());
    let text = body.to_string();
    assert_eq!(text.matches(steering).count(), 1);
    assert!(text.contains("kept.txt"));
    assert!(text.contains("Split large writes"));
    assert!(!text.contains("discard.txt"));
    assert!(!text.contains("unfinished.txt"));
    reply(&mut recovery, &settings::stop()).await;
    let completed = finished_run(&mut client, run.id).await;
    assert_eq!(
        completed.state,
        RunState::Completed,
        "{:?}",
        completed.reason
    );
    assert_eq!(invocations(&mut client, run.id).await.len(), 1);
    assert!(!fixture.cwd.join("discard.txt").exists());
    assert!(!fixture.cwd.join("unfinished.txt").exists());
    let nodes = history(&mut client, session.active_branch).await;
    assert!(nodes.iter().any(|node| matches!(
        &node.payload,
        NodePayload::InterruptedAssistant { partial_response, .. }
            if partial_response["output_recovery"] == true
                && partial_response["tool_calls"][1]["id"] == "incomplete"
    )));
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn cancelling_output_recovery_stops_the_turn_without_executing_the_discarded_writes() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = retry::start_retrying(&fixture, &endpoint, retry::QUICK).await;
    let session = fixture.session(&mut client).await;
    let run = settings::turn(&mut client, &session, "Write a file.").await;
    let (mut first, _) = request(&listener).await;
    reply(&mut first, &unfinished_writes()).await;
    let (_held, _) = request(&listener).await;
    let cancel = CommandRequest::new(Command::RequestRunPause { lease: run.lease() });
    command(ask(&mut client, ClientAction::CancelTurn(Box::new(cancel))).await);
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Paused
    );
    assert!(invocations(&mut client, run.id).await.is_empty());
    drop(client);
    daemon.stop().await;
}

/// Both kinds batch by default. A live change applies to the next delivery.
#[tokio::test]
async fn queued_input_follows_the_modes_saved_at_each_boundary() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client, store, startup) =
        start_saved(&fixture, &endpoint, Settings::default()).await;
    assert!(!startup.toml.contains("steering_mode"));
    let session = fixture.session(&mut client).await;

    let run = receipt_run(&command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    ));
    let (mut call, _) = request(&listener).await;
    queue(
        &mut client,
        &session,
        &run,
        QueuedInputKind::Steering,
        "steer one",
    )
    .await;
    queue(
        &mut client,
        &session,
        &run,
        QueuedInputKind::FollowUp,
        "follow one",
    )
    .await;
    queue(
        &mut client,
        &session,
        &run,
        QueuedInputKind::Steering,
        "steer two",
    )
    .await;
    queue(
        &mut client,
        &session,
        &run,
        QueuedInputKind::FollowUp,
        "follow two",
    )
    .await;
    reply(&mut call, &read_note()).await;

    let (mut call, body) = request(&listener).await;
    assert_read_completed(&body);
    assert_eq!(delivered(&body), ["steer one", "steer two"]);
    let messages = body["messages"].as_array().unwrap();
    let tool_result = messages
        .iter()
        .rposition(|message| message["role"] == "tool")
        .expect("the tool result precedes the steering");
    assert_eq!(messages.len(), tool_result + 3, "{body}");
    assert_eq!(
        queued(&mut client, &session).await,
        ["follow one", "follow two"]
    );
    let mut settings = startup.settings.clone();
    assert_eq!(settings.follow_up_mode, QueueMode::All);
    settings.follow_up_mode = QueueMode::OneAtATime;
    let changed = store.update(&startup.stamp, settings.clone()).unwrap();
    reply(&mut call, &settings::stop()).await;

    let (mut call, body) = request(&listener).await;
    assert_eq!(delivered(&body), ["follow one"]);
    assert_eq!(queued(&mut client, &session).await, ["follow two"]);
    reply(&mut call, &settings::stop()).await;
    let (mut call, body) = request(&listener).await;
    assert_eq!(delivered(&body), ["follow two"]);
    assert!(queued(&mut client, &session).await.is_empty());
    reply(&mut call, &settings::stop()).await;
    let finished = finished_run(&mut client, run.id).await;
    assert_eq!(finished.state, RunState::Completed, "{:?}", finished.reason);

    settings.steering_mode = QueueMode::OneAtATime;
    let restored = store.update(&changed.stamp, settings).unwrap();
    assert!(
        restored.toml.contains("steering_mode = \"one-at-a-time\""),
        "{}",
        restored.toml
    );
    let run = settings::turn(&mut client, &session, "again").await;
    let (mut call, _) = request(&listener).await;
    queue(
        &mut client,
        &session,
        &run,
        QueuedInputKind::Steering,
        "steer three",
    )
    .await;
    queue(
        &mut client,
        &session,
        &run,
        QueuedInputKind::Steering,
        "steer four",
    )
    .await;
    reply(&mut call, &read_note()).await;
    let (mut call, body) = request(&listener).await;
    assert_read_completed(&body);
    assert_eq!(delivered(&body), ["steer three"]);
    reply(&mut call, &settings::stop()).await;
    let (mut call, body) = request(&listener).await;
    assert_eq!(delivered(&body), ["steer four"]);
    reply(&mut call, &settings::stop()).await;
    let finished = finished_run(&mut client, run.id).await;
    assert_eq!(finished.state, RunState::Completed, "{:?}", finished.reason);
    drop(client);
    daemon.stop().await;
}

/// An `all` delivery takes no more text than the recent tail compaction
/// keeps: with `[context] keep_recent_tokens = 2000` that is 1,777 bytes,
/// so two of three 800-byte steering messages arrive together and the third
/// stays queued until the next boundary.
#[tokio::test]
async fn an_all_delivery_leaves_what_the_recent_tail_cannot_hold_queued() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let mut saved = Settings {
        steering_mode: QueueMode::All,
        ..Settings::default()
    };
    saved.context.keep_recent_tokens = Some(2_000);
    let (daemon, mut client, _store, _startup) = start_saved(&fixture, &endpoint, saved).await;
    let session = fixture.session(&mut client).await;
    let texts = ["a", "b", "c"].map(|letter| letter.repeat(800));

    let run = receipt_run(&command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    ));
    let (mut call, _) = request(&listener).await;
    for text in &texts {
        queue(&mut client, &session, &run, QueuedInputKind::Steering, text).await;
    }
    reply(&mut call, &read_note()).await;

    let (mut call, body) = request(&listener).await;
    assert_read_completed(&body);
    assert_eq!(delivered(&body), texts[..2]);
    let left = queued(&mut client, &session).await;
    assert_eq!(left.len(), 1);
    assert!(texts[2].starts_with(&left[0]), "the third stays queued");
    reply(&mut call, &settings::stop()).await;

    let (mut call, body) = request(&listener).await;
    assert_eq!(delivered(&body), texts[2..]);
    reply(&mut call, &settings::stop()).await;
    let finished = finished_run(&mut client, run.id).await;
    assert_eq!(finished.state, RunState::Completed, "{:?}", finished.reason);
    assert!(queued(&mut client, &session).await.is_empty());
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn a_final_reply_flushes_all_pending_messages_in_one_request_by_default() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client, _, _) = start_saved(&fixture, &endpoint, Settings::default()).await;
    let session = fixture.session(&mut client).await;
    let run = settings::turn(&mut client, &session, "Initial question").await;
    let (mut call, _) = request(&listener).await;
    for (kind, text) in [
        (QueuedInputKind::FollowUp, "one"),
        (QueuedInputKind::Steering, "first"),
        (QueuedInputKind::FollowUp, "two"),
    ] {
        queue(&mut client, &session, &run, kind, text).await;
    }
    reply(&mut call, &settings::stop()).await;
    let (mut call, body) = request(&listener).await;
    assert_eq!(delivered(&body), ["first", "one", "two"]);
    assert!(queued(&mut client, &session).await.is_empty());
    reply(&mut call, &settings::stop()).await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn steering_queued_during_automatic_compaction_reaches_the_next_request() {
    Box::pin(steer_during_compaction(false)).await;
}

#[tokio::test]
async fn steering_queued_during_capacity_recovery_reaches_the_retry() {
    Box::pin(steer_during_compaction(true)).await;
}

async fn steer_during_compaction(capacity: bool) {
    const QUESTION: &str = "What did the directory listing show?";
    const LATER: &str = "Review the documentation after this turn.";
    const REMINDER: &str = "The user spoke while you were working";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client, _store) = settings::context_daemon(&fixture, &endpoint).await;
    let session = fixture.session(&mut client).await;
    let run = settings::turn(&mut client, &session, "List the files.").await;
    let (mut call, _) = request(&listener).await;
    let list = tool("look", "ls", json!({}));
    if capacity {
        reply(&mut call, &list).await;
        let (mut refused, _) = request(&listener).await;
        reject_capacity(&mut refused).await;
    } else {
        let long = delta(json!({"content":settings::long_answer()}), Value::Null);
        reply(&mut call, &(long + &list)).await;
    }
    let (mut summary, body) = request(&listener).await;
    assert!(settings::summarizes(&body));
    // The last tool settled and the queue was empty when this summary began.
    queue(
        &mut client,
        &session,
        &run,
        QueuedInputKind::Steering,
        QUESTION,
    )
    .await;
    queue(
        &mut client,
        &session,
        &run,
        QueuedInputKind::FollowUp,
        LATER,
    )
    .await;
    assert_eq!(queued(&mut client, &session).await, [QUESTION, LATER]);
    agents::say(&mut summary, "The listing completed.").await;

    let (mut parent, body) = memory::wire(&listener).await;
    let wire = body["messages"].to_string();
    assert!(wire.contains("The listing completed."));
    assert_eq!(wire.matches(QUESTION).count(), 1);
    assert_eq!(wire.matches(REMINDER).count(), 1);
    assert!(!wire.contains(LATER));
    assert_eq!(queued(&mut client, &session).await, [LATER]);
    assert_eq!(get_run(&mut client, run.id).await.lease(), run.lease());
    agents::say(&mut parent, "No files.").await;
    let (mut follow_up, body) = request(&listener).await;
    assert_eq!(delivered(&body), [LATER]);
    agents::say(&mut follow_up, "Reviewed.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    assert!(queued(&mut client, &session).await.is_empty());
    assert_eq!(invocations(&mut client, run.id).await.len(), 1);
    let nodes = history(&mut client, session.active_branch).await;
    assert_eq!(
        nodes
            .iter()
            .filter(|node| matches!(node.payload, NodePayload::Compaction { .. }))
            .count(),
        1
    );
    assert_eq!(
        serde_json::to_string(&nodes)
            .unwrap()
            .matches(QUESTION)
            .count(),
        1
    );
    daemon.stop().await;
}

#[tokio::test]
async fn steering_queued_while_compacting_a_fresh_prompt_is_delivered_before_its_retry() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client, _store) = settings::context_daemon(&fixture, &endpoint).await;
    let session = fixture.session(&mut client).await;
    let run = settings::turn(&mut client, &session, "Review the directory.").await;
    let (mut first, _) = request(&listener).await;
    reject_capacity(&mut first).await;
    let (mut summary, body) = request(&listener).await;
    assert!(settings::summarizes(&body));
    let question = "Which directory are you checking?";
    queue(
        &mut client,
        &session,
        &run,
        QueuedInputKind::Steering,
        question,
    )
    .await;
    agents::say(&mut summary, "Review the directory.").await;

    let (mut parent, body) = memory::wire(&listener).await;
    let wire = body["messages"].to_string();
    assert_eq!(wire.matches(question).count(), 1);
    assert!(wire.contains("The user spoke while you were working"));
    assert!(queued(&mut client, &session).await.is_empty());
    agents::say(&mut parent, "The working directory.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    daemon.stop().await;
}

#[tokio::test]
async fn compaction_cannot_take_a_second_one_at_a_time_batch() {
    Box::pin(restart_between_batches(false)).await;
}

#[tokio::test]
async fn recovery_of_an_unanswered_batch_after_restart_cannot_take_a_new_batch() {
    Box::pin(restart_between_batches(true)).await;
}

async fn restart_saved(
    fixture: &Fixture,
    endpoint: &str,
    store: &SettingsStore,
    run: &Run,
) -> (Daemon, Client) {
    let snapshot = store.load().unwrap();
    assert_eq!(snapshot.settings.steering_mode, QueueMode::OneAtATime);
    let (daemon, mut client) = start_snapshot(fixture, endpoint, store, &snapshot).await;
    retry::resume_interrupted(&mut client, run).await;
    (daemon, client)
}

async fn restart_between_batches(restart_before_summary: bool) {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let settings = Settings {
        steering_mode: QueueMode::OneAtATime,
        ..Settings::default()
    };
    let (mut daemon, mut client, store, _) = start_saved(&fixture, &endpoint, settings).await;
    let session = fixture.session(&mut client).await;
    let run = settings::turn(&mut client, &session, "List the files.").await;
    let (mut call, _) = request(&listener).await;
    let steering = QueuedInputKind::Steering;
    queue(&mut client, &session, &run, steering, "first batch").await;
    if !restart_before_summary {
        queue(&mut client, &session, &run, steering, "second batch").await;
    }
    reply(&mut call, &tool("list", "ls", json!({}))).await;
    let (mut refused, body) = request(&listener).await;
    assert_eq!(delivered(&body), ["first batch"]);
    if restart_before_summary {
        drop(client);
        crash(&fixture, daemon).await;
        drop(refused);
        (daemon, client) = restart_saved(&fixture, &endpoint, &store, &run).await;
        let (resumed, body) = request(&listener).await;
        assert_eq!(delivered(&body), ["first batch"]);
        assert!(queued(&mut client, &session).await.is_empty());
        refused = resumed;
    }
    reject_capacity(&mut refused).await;
    let (mut summary, body) = request(&listener).await;
    assert!(settings::summarizes(&body));
    if restart_before_summary {
        let current = get_run(&mut client, run.id).await;
        queue(&mut client, &session, &current, steering, "second batch").await;
    }
    agents::say(&mut summary, "The listing completed.").await;
    let (mut parent, body) = memory::wire(&listener).await;
    let wire = body["messages"].to_string();
    if !restart_before_summary {
        assert!(wire.contains("The user spoke while you were working"));
    }
    assert!(wire.contains("first batch"));
    assert!(!wire.contains("second batch"));
    assert_eq!(queued(&mut client, &session).await, ["second batch"]);
    // A checkpoint can hide the first delivery. It still needs a response.
    let nodes = history(&mut client, session.active_branch).await;
    assert!(matches!(
        nodes.last().unwrap().payload,
        NodePayload::Compaction {
            first_kept: None,
            ..
        }
    ));
    if !restart_before_summary {
        drop(client);
        crash(&fixture, daemon).await;
        drop(parent);
        (daemon, client) = restart_saved(&fixture, &endpoint, &store, &run).await;
        let (resumed, body) = request(&listener).await;
        assert!(body["messages"].to_string().contains("first batch"));
        assert!(!body["messages"].to_string().contains("second batch"));
        assert_eq!(queued(&mut client, &session).await, ["second batch"]);
        parent = resumed;
    }
    agents::say(&mut parent, "First response.").await;
    let (mut second, body) = request(&listener).await;
    assert_eq!(delivered(&body), ["second batch"]);
    agents::say(&mut second, "Second response.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    daemon.stop().await;
}
