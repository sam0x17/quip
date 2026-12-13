//! `steering_mode` and `follow_up_mode`: queued input reaches the model one
//! message at a time by default, or every queued message of a kind at once,
//! as the saved settings say at each boundary where a run takes it.
use super::*;
use quip_runtime::{ServeOptions, Settings, SettingsBaseline, SettingsSnapshot, SettingsStore};

/// A daemon started from `saved`, so each run reads the saved settings at
/// its boundaries, with `note.txt` in the chat's directory to read.
async fn start_saved(
    fixture: &Fixture,
    endpoint: &str,
    saved: Settings,
) -> (Daemon, Client, SettingsStore, SettingsSnapshot) {
    fs::write(fixture.cwd.join("note.txt"), "note\n").unwrap();
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let startup = store.initialize(saved).unwrap();
    let mut config = ExecutionConfig::qwen(
        endpoint,
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    config.max_active_runs = 1;
    let (daemon, client) = fixture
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
    (daemon, client, store, startup)
}

async fn queue(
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

fn read_note() -> String {
    tool("read-note", "read", json!({"path": "note.txt"}))
}

/// With `steering_mode = "all"`, two steering messages queued while the
/// model answers reach the request after the tool group together, as two
/// adjacent user messages the endpoint accepts. A save that sets
/// `follow_up_mode = "all"` while the next request runs applies at the
/// final response that follows, so both follow-ups arrive together. Once
/// both keys are back at their default, which the file then leaves out, the
/// next turn's steering arrives one message per boundary.
#[tokio::test]
async fn queued_input_follows_the_modes_saved_at_each_boundary() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let saved = Settings {
        steering_mode: QueueMode::All,
        ..Settings::default()
    };
    let (daemon, mut client, store, startup) = start_saved(&fixture, &endpoint, saved).await;
    assert!(
        startup.toml.contains("steering_mode = \"all\""),
        "{}",
        startup.toml
    );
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
    settings.follow_up_mode = QueueMode::All;
    let changed = store.update(&startup.stamp, settings.clone()).unwrap();
    reply(&mut call, &settings::stop()).await;

    let (mut call, body) = request(&listener).await;
    assert_eq!(delivered(&body), ["follow one", "follow two"]);
    reply(&mut call, &settings::stop()).await;
    let finished = finished_run(&mut client, run.id).await;
    assert_eq!(finished.state, RunState::Completed, "{:?}", finished.reason);

    settings.steering_mode = QueueMode::OneAtATime;
    settings.follow_up_mode = QueueMode::OneAtATime;
    let restored = store.update(&changed.stamp, settings).unwrap();
    assert!(!restored.toml.contains("_mode"), "{}", restored.toml);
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
