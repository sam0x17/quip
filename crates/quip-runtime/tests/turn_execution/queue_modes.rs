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
    if capacity {
        reply(&mut call, &tool("look", "ls", json!({}))).await;
        let (mut refused, _) = request(&listener).await;
        reject_capacity(&mut refused).await;
    } else {
        let long = delta(json!({"content":settings::long_answer()}), Value::Null);
        reply(&mut call, &(long + &silent_tool("look", "ls", json!({})))).await;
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
    assert!(!body["messages"].to_string().contains("first batch"));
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
    assert_eq!(wire.matches("first batch").count(), 1);
    assert!(!wire.contains("second batch"));
    assert_eq!(queued(&mut client, &session).await, ["second batch"]);
    // The first delivery stays verbatim outside the compacted prefix.
    let nodes = history(&mut client, session.active_branch).await;
    assert!(matches!(
        nodes.last().unwrap().payload,
        NodePayload::Compaction {
            first_kept: Some(_),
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

#[tokio::test]
async fn progress_advice_cannot_merge_one_at_a_time_messages_during_memory_review() {
    Box::pin(steering_order(Tail::Advice)).await;
}

#[tokio::test]
async fn resumed_intervention_cannot_advance_past_unanswered_steering() {
    Box::pin(steering_order(Tail::Intervention)).await;
}

#[tokio::test]
async fn resumed_mail_cannot_advance_past_unanswered_steering() {
    Box::pin(steering_order(Tail::Mail)).await;
}

#[tokio::test]
async fn mail_after_capacity_recovery_still_cannot_advance_past_unanswered_steering() {
    Box::pin(steering_order(Tail::CompactedMail)).await;
}

#[tokio::test]
async fn mail_staged_after_a_checkpoint_cannot_hide_an_unanswered_question_on_restart() {
    Box::pin(steering_order(Tail::LateMail)).await;
}

#[derive(Clone, Copy)]
enum Tail {
    Advice,
    Intervention,
    Mail,
    CompactedMail,
    LateMail,
}

impl Tail {
    fn observer_enabled(self) -> bool {
        matches!(self, Self::Advice | Self::Intervention)
    }
}

async fn send_report(client: &mut Client, session: &Session, run: &Run) {
    let item = external_mail::letter(session.id, REPORT, false);
    let receipt = external_mail::accepted(external_mail::deliver(client, &item).await);
    assert_eq!(receipt.disposition, ExternalDisposition::Queued);
    assert_eq!(receipt.run_id, Some(run.id));
}

// Keep the HTTP receive buffer out of each arm of the restart fixture.
fn wire(listener: &TcpListener) -> impl Future<Output = (TcpStream, Value)> {
    Box::pin(memory::wire(listener))
}

async fn start_ordered(fixture: &Fixture, endpoint: &str) -> (Daemon, Client, SettingsStore) {
    let settings = Settings {
        steering_mode: QueueMode::OneAtATime,
        ..Settings::default()
    };
    let (daemon, client, store, _) = start_saved(fixture, endpoint, settings).await;
    (daemon, client, store)
}

const FIRST: &str = "What is the project name?";
const SECOND: &str = "What is the project date?";
const REPORT: &str = "The build completed.";

async fn deliver_first(
    listener: &TcpListener,
    client: &mut Client,
    session: &Session,
    run: &Run,
    tail: Tail,
) {
    use super::agents::say;

    let observer_enabled = tail.observer_enabled();
    if observer_enabled {
        // The third group triggers a progress review.
        for id in ["one", "two"] {
            let (mut stream, _) = wire(listener).await;
            reply(&mut stream, &tool(id, "ls", json!({}))).await;
        }
    }
    let (mut call, parent) = wire(listener).await;
    let steering = QueuedInputKind::Steering;
    queue(client, session, run, steering, FIRST).await;
    if matches!(tail, Tail::Mail | Tail::CompactedMail) {
        send_report(client, session, run).await;
    }
    let action = if matches!(tail, Tail::Advice) {
        let path = observer::memory_path(&parent);
        tool(
            "save",
            "write",
            json!({"path":path,"content":"- Project Violet.\n"}),
        )
    } else {
        read_note()
    };
    reply(&mut call, &action).await;
    if observer_enabled {
        let (mut review, audit) = wire(listener).await;
        observer::check_observer(&audit);
        assert!(audit["messages"].to_string().contains(FIRST));
        assert!(queued(client, session).await.is_empty());
        let response = match tail {
            Tail::Advice => "ADVISE Answer the project question.",
            Tail::Intervention => "INTERVENE Answer the project question.",
            Tail::Mail | Tail::CompactedMail | Tail::LateMail => unreachable!(),
        };
        say(&mut review, response).await;
    }
}

async fn answer_in_order(
    listener: &TcpListener,
    client: &mut Client,
    session: &Session,
    run: &Run,
    tail: Tail,
    (mut first, body): (TcpStream, Value),
) {
    use super::{agents::say, permissions_live::advertised};

    let observer_enabled = tail.observer_enabled();
    assert!(advertised(&body, "read"));
    let messages = body["messages"].to_string();
    assert_eq!(messages.matches(FIRST).count(), 1);
    if observer_enabled {
        assert!(messages.contains("Answer the project question."));
    } else {
        external_mail::model_mail(&body, REPORT);
    }
    assert!(!messages.contains(SECOND), "premature second delivery");
    assert_eq!(queued(client, session).await, [SECOND]);
    say(&mut first, "The project is Violet.").await;

    let (mut second, body) = wire(listener).await;
    assert!(advertised(&body, "read"));
    let messages = body["messages"].to_string();
    assert_eq!(messages.matches(SECOND).count(), 1);
    assert!(messages.contains("The project is Violet."));
    assert!(queued(client, session).await.is_empty());
    say(&mut second, "The date is unknown.").await;
    if observer_enabled {
        // Only the advice case still has a deferred memory edit to review.
        let reviews = 1 + usize::from(matches!(tail, Tail::Advice));
        for _ in 0..reviews {
            let (mut stream, review) = wire(listener).await;
            observer::check_observer(&review);
            say(&mut stream, "QUIET").await;
        }
    }
    observer::expect_completion(client, run, listener).await;
}

async fn steering_order(tail: Tail) {
    use super::{agents::say, permissions_live::advertised};

    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (mut daemon, mut client, store) = Box::pin(start_ordered(&fixture, &endpoint)).await;
    let session = fixture.session(&mut client).await;
    let observer_enabled = tail.observer_enabled();
    if observer_enabled {
        observer::enable(&mut client, session.id).await;
    }
    let run = settings::turn(&mut client, &session, "Check project Violet.").await;
    Box::pin(deliver_first(&listener, &mut client, &session, &run, tail)).await;
    let steering = QueuedInputKind::Steering;
    let first = if matches!(tail, Tail::Advice) {
        // Advice has been appended. The next question interrupts the memory
        // review before the parent has had any chance to answer the first.
        let (_held, review) = wire(&listener).await;
        observer::check_observer(&review);
        assert!(
            review["messages"]
                .to_string()
                .contains("Current memory excerpt")
        );
        queue(&mut client, &session, &run, steering, SECOND).await;
        wire(&listener).await
    } else {
        // Resume with an unanswered delivery hidden behind a reviewer note
        // or the synthetic call and result for a mail delivery.
        let (held, previous) = wire(&listener).await;
        assert!(advertised(&previous, "read"));
        let messages = previous["messages"].to_string();
        assert!(messages.contains(FIRST));
        if observer_enabled {
            assert!(messages.contains("Observer intervention: Answer the project question."));
        } else if !matches!(tail, Tail::LateMail) {
            external_mail::model_mail(&previous, REPORT);
        }
        let held = if matches!(tail, Tail::CompactedMail | Tail::LateMail) {
            let mut call = held;
            reject_capacity(&mut call).await;
            let (mut summary, body) = wire(&listener).await;
            assert!(settings::summarizes(&body));
            say(&mut summary, "Checked the note.").await;
            let (retry, body) = wire(&listener).await;
            assert!(advertised(&body, "read"));
            if matches!(tail, Tail::LateMail) {
                assert_eq!(body["messages"].to_string().matches(FIRST).count(), 1);
                // The checkpoint kept the first question live.
                // Stage mail on resume, then restart again
                // before the parent can answer either one.
                send_report(&mut client, &session, &run).await;
                drop(client);
                crash(&fixture, daemon).await;
                drop(retry);
                (daemon, client) = Box::pin(restart_saved(&fixture, &endpoint, &store, &run)).await;
                let (staged, body) = wire(&listener).await;
                external_mail::model_mail(&body, REPORT);
                let nodes = history(&mut client, session.active_branch).await;
                assert!(matches!(
                    &nodes[nodes.len() - 2].payload,
                    NodePayload::Compaction {
                        first_kept: Some(_),
                        ..
                    }
                ));
                assert!(matches!(
                    nodes.last().unwrap().payload,
                    NodePayload::AgentMail { .. }
                ));
                staged
            } else {
                external_mail::model_mail(&body, REPORT);
                retry
            }
        } else {
            held
        };
        let current = get_run(&mut client, run.id).await;
        queue(&mut client, &session, &current, steering, SECOND).await;
        drop(client);
        crash(&fixture, daemon).await;
        drop(held);
        (daemon, client) = Box::pin(restart_saved(&fixture, &endpoint, &store, &run)).await;
        wire(&listener).await
    };

    Box::pin(answer_in_order(
        &listener,
        &mut client,
        &session,
        &run,
        tail,
        first,
    ))
    .await;
    daemon.stop().await;
}

#[tokio::test]
async fn answered_observer_questions_let_the_next_steering_message_through() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client, _) = Box::pin(start_ordered(&fixture, &endpoint)).await;
    let session = fixture.session(&mut client).await;
    observer::enable(&mut client, session.id).await;
    let run = settings::turn(&mut client, &session, "Check the notes.").await;
    let (mut call, _) = wire(&listener).await;
    let next = "What did the note say?";
    for input in ["/observer Which project?", "/observer Which date?", next] {
        queue(
            &mut client,
            &session,
            &run,
            QueuedInputKind::Steering,
            input,
        )
        .await;
    }
    reply(&mut call, &read_note()).await;
    for answer in ["REPLY Violet.", "REPLY Unknown."] {
        let (mut review, body) = wire(&listener).await;
        observer::check_observer(&body);
        agents::say(&mut review, answer).await;
    }
    let (mut parent, body) = wire(&listener).await;
    assert!(permissions_live::advertised(&body, "read"));
    let messages = body["messages"].to_string();
    assert_eq!(messages.matches(next).count(), 1);
    assert!(queued(&mut client, &session).await.is_empty());
    agents::say(&mut parent, "I read the note.").await;
    let (mut review, body) = wire(&listener).await;
    observer::check_observer(&body);
    agents::say(&mut review, "QUIET").await;
    Box::pin(observer::expect_completion(&mut client, &run, &listener)).await;
    daemon.stop().await;
}

#[tokio::test]
async fn manual_compaction_preserves_a_stopped_turn_and_its_queued_follow_up() {
    for state in [RunState::Interrupted, RunState::Paused, RunState::Blocked] {
        Box::pin(compact_stopped_turn(state)).await;
    }
}

async fn compact_stopped_turn(state: RunState) {
    const QUESTION: &str = "How many entries did you find?";
    const LATER: &str = "Review the documentation next.";
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (mut daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let padding = "older-turn-padding|".repeat(480);
    chat_models::finish_turn_with(&mut client, &listener, &session, &padding).await;

    let run = settings::turn(&mut client, &session, "List the files.").await;
    let (mut call, _) = request(&listener).await;
    queue(
        &mut client,
        &session,
        &run,
        QueuedInputKind::Steering,
        QUESTION,
    )
    .await;
    reply(&mut call, &tool("list", "ls", json!({}))).await;
    let (mut held, body) = request(&listener).await;
    assert_eq!(delivered(&body), [QUESTION]);
    queue(
        &mut client,
        &session,
        &run,
        QueuedInputKind::FollowUp,
        LATER,
    )
    .await;
    let settled = invocations(&mut client, run.id).await;
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0].state, ToolState::Settled);

    match state {
        RunState::Interrupted => {
            drop(client);
            crash(&fixture, daemon).await;
            drop(held);
            (daemon, client) = fixture.start(&endpoint).await;
        }
        RunState::Paused => {
            let pause = CommandRequest::new(Command::RequestRunPause { lease: run.lease() });
            command(ask(&mut client, ClientAction::CancelTurn(Box::new(pause))).await);
        }
        RunState::Blocked => {
            // The automatic compactor spends its correction allowance on
            // tool calls. None of them may run during recovery or resume.
            reject_capacity(&mut held).await;
            for attempt in 0..3 {
                let (mut summary, body) = request(&listener).await;
                if attempt == 0 {
                    assert!(settings::summarizes(&body));
                } else {
                    assert!(settings::system(&body).contains("No tools ran"));
                }
                reply(&mut summary, &silent_tool("ignored", "ls", json!({}))).await;
            }
        }
        _ => unreachable!(),
    }

    let stopped = finished_run(&mut client, run.id).await;
    assert_eq!(stopped.state, state, "{:?}", stopped.reason);
    let original = history(&mut client, session.active_branch).await;
    assert_eq!(queued(&mut client, &session).await, [LATER]);
    let summary = Box::pin(chat_models::compact(&mut client, &listener, &session, true))
        .await
        .unwrap();
    let transcript = summary["messages"].to_string();
    assert!(transcript.contains("older-turn-padding|"));
    assert!(!transcript.contains(QUESTION));
    assert!(!transcript.contains(LATER));
    assert_eq!(get_run(&mut client, run.id).await, stopped);
    assert_eq!(queued(&mut client, &session).await, [LATER]);
    let after = history(&mut client, session.active_branch).await;
    assert!(after.starts_with(&original));
    assert!(matches!(
        &after[original.len()..],
        [ConversationNode {
            payload: NodePayload::Compaction {
                first_kept: Some(_),
                ..
            },
            ..
        }]
    ));

    let resume = CommandRequest::new(Command::ResumeRun {
        run_id: stopped.id,
        expected_epoch: stopped.epoch,
    });
    command(ask(&mut client, ClientAction::ResumeTurn(Box::new(resume))).await);
    let (mut parent, body) = memory::wire(&listener).await;
    let wire = body["messages"].to_string();
    assert!(wire.contains("Summary of the earlier turns."));
    assert!(!wire.contains("older-turn-padding|"));
    assert_eq!(wire.matches(QUESTION).count(), 1);
    assert!(!wire.contains(LATER));
    agents::say(&mut parent, "No entries.").await;
    let (mut follow_up, body) = request(&listener).await;
    assert_eq!(delivered(&body), [LATER]);
    agents::say(&mut follow_up, "Reviewed.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    assert!(queued(&mut client, &session).await.is_empty());
    assert_eq!(invocations(&mut client, run.id).await, settled);
    drop(client);
    daemon.stop().await;
}
