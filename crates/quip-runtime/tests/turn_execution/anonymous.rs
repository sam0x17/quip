//! An anonymous chat has exactly one owner, even during inference.

use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::path::Path;

fn anonymous(fixture: &Fixture, source: Option<Branch>) -> ClientAction {
    let ClientAction::OpenEphemeral {
        request,
        environment,
    } = fixture.ephemeral_create()
    else {
        unreachable!()
    };
    ClientAction::OpenAnonymous {
        request,
        environment,
        source,
    }
}

async fn open(client: &mut Client, action: ClientAction) -> Session {
    let CommandResult::Session(session) = command(ask(client, action).await).result else {
        panic!("expected session")
    };
    session
}

async fn current(client: &mut Client, chat: &Session) -> Branch {
    let ServerResult::Branch(branch) = ask(
        client,
        ClientAction::GetBranch {
            branch_id: chat.active_branch,
        },
    )
    .await
    else {
        panic!("expected branch")
    };
    branch
}

async fn start(client: &mut Client, chat: &Session, text: &str) -> Run {
    let mut turn = prompt(chat, current(client, chat).await.context_revision);
    let Command::BeginTurn { message, .. } = &mut turn.command else {
        unreachable!()
    };
    *message = Message::text(Role::User, text);
    receipt_run(&command(
        ask(client, ClientAction::StartTurn(Box::new(turn))).await,
    ))
}

async fn finish(client: &mut Client, run: Run, stream: &mut TcpStream, text: &str) {
    reply(
        stream,
        &(delta(json!({"content":text}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    assert_eq!(
        finished_run(client, run.id).await.state,
        RunState::Completed
    );
}

async fn denied(client: &mut Client, action: ClientAction) {
    assert!(matches!(
        bounded(client.request(action)).await,
        Err(RuntimeError::Remote(_))
    ));
}

async fn check_hidden(observer: &mut Client, chat: &Session, action: ClientAction) {
    assert!(
        matches!(ask(observer, ClientAction::ListEphemeral).await, ServerResult::Sessions(rows) if rows.is_empty())
    );
    assert!(matches!(ask(observer, ClientAction::ListActivity).await,
                 ServerResult::Activity(rows) if rows.is_empty()));
    let session_id = chat.id;
    denied(observer, ClientAction::BindSession { session_id }).await;
    denied(observer, ClientAction::PollAnonymousStats { session_id }).await;
    denied(observer, ClientAction::GetSessionCard { session_id }).await;
    denied(observer, action.clone()).await;
    let ClientAction::OpenAnonymous {
        request,
        environment,
        ..
    } = action
    else {
        unreachable!()
    };
    denied(
        observer,
        ClientAction::BindEphemeral {
            session_id,
            creation: request.id,
        },
    )
    .await;
    denied(
        observer,
        ClientAction::OpenEphemeral {
            request,
            environment,
        },
    )
    .await;
}

fn assert_absent(dir: &Path, markers: &[&str]) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            assert_absent(&entry.path(), markers);
        } else if kind.is_file() {
            let bytes = fs::read(entry.path()).unwrap();
            for marker in markers {
                assert!(
                    !bytes
                        .windows(marker.len())
                        .any(|part| part == marker.as_bytes()),
                    "private content in {:?}",
                    entry.path()
                );
            }
        }
    }
}

#[tokio::test]
async fn anonymous_followup_uses_the_snapshot_and_leaves_the_saved_journal_untouched() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut owner) = fixture.start(&endpoint).await;
    let saved = fixture.session(&mut owner).await;
    let stale = current(&mut owner, &saved).await;
    let run = start(&mut owner, &saved, "Remember my cedar tree").await;
    let (mut stream, _) = request(&listener).await;
    finish(&mut owner, run, &mut stream, "It is next to the elm").await;

    // Refusing a stale source must keep the original connection usable.
    denied(&mut owner, anonymous(&fixture, Some(stale))).await;
    let source = current(&mut owner, &saved).await;
    let before = history(&mut owner, source.id).await;
    let ServerResult::Events(events) = ask(
        &mut owner,
        ClientAction::ReadEvents {
            after: 0,
            limit: 100,
        },
    )
    .await
    else {
        panic!("expected events")
    };
    let create = anonymous(&fixture, Some(source.clone()));
    let private = open(&mut owner, create.clone()).await;
    assert_ne!(private.id, saved.id);
    assert_ne!(private.active_branch, saved.active_branch);
    assert!(private.environment.is_none());
    let copy = history(&mut owner, private.active_branch).await;
    assert_eq!(before.len(), copy.len());
    for (old, new) in before.iter().zip(&copy) {
        assert_ne!(new.id, old.id);
        assert_eq!(new.session_id, private.id);
        assert_eq!(new.payload, old.payload);
    }

    // The copied history, including the messages before the visible
    // window, belongs to the owner. A poll for the original must fail.
    denied(
        &mut owner,
        ClientAction::PollAnonymousStats {
            session_id: saved.id,
        },
    )
    .await;
    let poll = ClientAction::PollAnonymousStats {
        session_id: private.id,
    };
    assert!(
        matches!(ask(&mut owner, poll.clone()).await, ServerResult::Session(chat) if chat.id == private.id)
    );
    let (branch, stats) = bounded(async {
        loop {
            match ask(&mut owner, poll.clone()).await {
                ServerResult::Session(chat) if chat.id == private.id => {
                    sleep(Duration::from_millis(5)).await
                }
                ServerResult::AnonymousSession { session, stats } if session.id == private.id => {
                    break (*stats).unwrap();
                }
                _ => panic!("unexpected anonymous count"),
            }
        }
    })
    .await;
    assert_eq!(branch, current(&mut owner, &private).await);
    assert_eq!(stats.user_messages, 1);
    assert!(
        matches!(ask(&mut owner, ClientAction::GetSessionStats { session_id: private.id, aggregate_only: false }).await,
        ServerResult::SessionStats(ordinary) if ordinary == stats)
    );

    // Reads and writes stay scoped to the anonymous journal and blobs.
    denied(
        &mut owner,
        ClientAction::GetBranch {
            branch_id: source.id,
        },
    )
    .await;
    let markers = [
        "private-query-81338",
        "private-answer-97351",
        "private-file-67812",
    ];
    let ServerResult::StoredBlob(blob) = ask(
        &mut owner,
        ClientAction::StoreTextBlob {
            base64: STANDARD.encode(markers[2]),
        },
    )
    .await
    else {
        panic!("expected attachment")
    };
    assert!(
        !fixture
            .paths
            .state
            .join("blobs")
            .join(&blob.sha256)
            .exists()
    );
    let run = start(&mut owner, &private, markers[0]).await;
    let (mut stream, body) = request(&listener).await;
    let messages = body["messages"].to_string();
    for expected in [
        "Remember my cedar tree",
        "It is next to the elm",
        markers[0],
    ] {
        assert!(messages.contains(expected));
    }
    let mut observer = Client::connect(&fixture.paths).await.unwrap();
    check_hidden(&mut observer, &private, create).await;
    finish(&mut owner, run, &mut stream, markers[1]).await;
    assert!(
        serde_json::to_string(&history(&mut owner, private.active_branch).await)
            .unwrap()
            .contains(markers[1])
    );
    let ServerResult::Events(after) = ask(
        &mut observer,
        ClientAction::ReadEvents {
            after: 0,
            limit: 100,
        },
    )
    .await
    else {
        panic!("expected events")
    };
    assert_eq!(events, after);
    assert_eq!(history(&mut observer, source.id).await, before);
    assert_absent(&fixture.paths.state, &markers);
    drop((owner, observer));
    daemon.stop().await;
    assert_absent(&fixture.paths.state, &markers);
    let persisted = quip_store::Store::open_snapshot(fixture.paths.database()).unwrap();
    assert!(persisted.get_session(private.id).is_err());
    assert_eq!(persisted.get_branch(source.id).unwrap(), source);
}

#[tokio::test]
async fn disconnect_cancels_only_the_anonymous_turn() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut owner) = fixture.start(&endpoint).await;
    let mut observer = Client::connect(&fixture.paths).await.unwrap();
    let saved = fixture.session(&mut owner).await;
    let saved_run = start(&mut owner, &saved, "keep this turn going").await;
    let (mut stream, _) = request(&listener).await;
    let branch = current(&mut owner, &saved).await;
    denied(&mut owner, anonymous(&fixture, Some(branch))).await;
    let empty = open(&mut owner, anonymous(&fixture, None)).await;
    assert!(history(&mut owner, empty.active_branch).await.is_empty());
    drop(owner);
    finish(&mut observer, saved_run, &mut stream, "saved answer").await;

    let mut owner = Client::connect(&fixture.paths).await.unwrap();
    let create = anonymous(&fixture, None);
    let private = open(&mut owner, create.clone()).await;
    let run = start(&mut owner, &private, "private-while-active-83510").await;
    let (mut stream, _) = request(&listener).await;
    check_hidden(&mut observer, &private, create).await;
    // A refresh by the owner must leave the current generation running.
    assert!(matches!(
        ask(
            &mut owner,
            ClientAction::BindSession {
                session_id: private.id
            }
        )
        .await,
        ServerResult::BoundSession {
            ephemeral: true,
            ..
        }
    ));
    assert_eq!(get_run(&mut owner, run.id).await.state, RunState::Running);
    drop(owner);
    let mut byte = [0];
    match bounded(stream.read(&mut byte)).await {
        Ok(0) => {}
        Err(err) if err.kind() == ErrorKind::ConnectionReset => {}
        other => panic!("disconnect did not close inference: {other:?}"),
    }
    denied(
        &mut observer,
        ClientAction::BindSession {
            session_id: private.id,
        },
    )
    .await;
    assert!(
        serde_json::to_string(&history(&mut observer, saved.active_branch).await)
            .unwrap()
            .contains("saved answer")
    );
    drop(observer);
    daemon.stop().await;
    assert_absent(&fixture.paths.state, &["private-while-active-83510"]);
}

#[tokio::test]
async fn a_bound_ephemeral_source_can_only_copy_its_own_branch() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start_config(None).await;
    let saved = fixture.session(&mut client).await;
    let other = current(&mut client, &saved).await;
    let source = open(&mut client, fixture.ephemeral_create()).await;
    let text = "private-source-68413";
    ask(
        &mut client,
        ClientAction::Execute(Box::new(CommandRequest::new(Command::AppendNode {
            session_id: source.id,
            branch_id: source.active_branch,
            expected_revision: 0,
            id: NodeId::new(),
            payload: NodePayload::Message(Message::text(Role::User, text)),
            lease: None,
            consume_mail: None,
        }))),
    )
    .await;
    denied(&mut client, anonymous(&fixture, Some(other))).await;
    let branch = current(&mut client, &source).await;
    let private = open(&mut client, anonymous(&fixture, Some(branch))).await;
    let nodes = history(&mut client, private.active_branch).await;
    assert_eq!(nodes.len(), 1);
    assert_eq!(
        nodes[0].payload,
        NodePayload::Message(Message::text(Role::User, text))
    );
    assert!(matches!(
        ask(
            &mut client,
            ClientAction::BindSession {
                session_id: saved.id
            }
        )
        .await,
        ServerResult::BoundSession {
            ephemeral: false,
            ..
        }
    ));
    denied(
        &mut client,
        ClientAction::BindSession {
            session_id: private.id,
        },
    )
    .await;
    assert!(history(&mut client, saved.active_branch).await.is_empty());
    drop(client);
    daemon.stop().await;
    assert_absent(&fixture.paths.state, &[text]);
}
