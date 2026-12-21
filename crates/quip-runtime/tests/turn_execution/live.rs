use super::*;
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use quip_store::BlobStore;

async fn preview(
    client: &mut Client,
    run_id: RunId,
    after: Option<PreviewCursor>,
) -> Option<TurnPreview> {
    let ServerResult::TurnPreview(preview) =
        ask(client, ClientAction::GetTurnPreview { run_id, after }).await
    else {
        panic!("expected preview");
    };
    preview
}

pub(super) async fn preview_matching(
    client: &mut Client,
    run_id: RunId,
    after: Option<PreviewCursor>,
    matches: impl Fn(&TurnPreview) -> bool,
) -> TurnPreview {
    bounded(async {
        loop {
            if let Some(preview) = preview(client, run_id, after.clone()).await
                && matches(&preview)
            {
                break preview;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
}

fn position(preview: &TurnPreview) -> PreviewCursor {
    PreviewCursor {
        stream_id: preview.stream_id.clone(),
        revision: preview.revision,
    }
}

async fn admitted(client: &mut Client, action: ClientAction) -> CommandOutcome {
    // A durable Paused/Completed record can precede its actor's final cleanup.
    // Retry only the documented transient refusal, keeping the same command ID.
    bounded(async {
        loop {
            match client.request(action.clone()).await {
                Ok(response) => break command(response),
                Err(RuntimeError::Remote(ProtocolError {
                    code: ErrorCode::Busy,
                    ..
                })) => {
                    sleep(Duration::from_millis(5)).await;
                }
                Err(error) => panic!("unexpected admission failure: {error}"),
            }
        }
    })
    .await
}

async fn last_event(client: &mut Client) -> EventSequence {
    let ServerResult::Status { last_event, .. } = ask(client, ClientAction::Status).await else {
        panic!("expected status");
    };
    last_event
}

pub(super) async fn chunked(stream: &mut TcpStream, body: &str) {
    bounded(stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")).await.unwrap();
    chunk(stream, body).await;
}

async fn chunk(stream: &mut TcpStream, body: &str) {
    bounded(stream.write_all(format!("{:x}\r\n{body}\r\n", body.len()).as_bytes()))
        .await
        .unwrap();
}

async fn closed(stream: &mut TcpStream) {
    let mut byte = [0];
    match bounded(stream.read(&mut byte)).await {
        Ok(0) => {}
        Err(error) if error.kind() == ErrorKind::ConnectionReset => {}
        result => panic!("expected closed inference stream: {result:?}"),
    }
}

#[tokio::test]
async fn activity_shows_a_live_run_without_preview_text_or_journal_writes() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let run = receipt_run(&command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    ));
    let (mut stream, _) = request(&listener).await;
    chunked(
        &mut stream,
        &delta(json!({"content":"private reply"}), Value::Null),
    )
    .await;
    preview_matching(&mut client, run.id, None, |p| p.text == "private reply").await;
    let before = last_event(&mut client).await;
    let ServerResult::Activity(rows) = ask(&mut client, ClientAction::ListActivity).await else {
        panic!("expected live activity");
    };
    assert_eq!(last_event(&mut client).await, before);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, session.id);
    assert_eq!(rows[0].run_id, Some(run.id));
    assert_eq!(rows[0].state, "Thinking");
    assert_eq!(rows[0].started_at, run.attempt_started_at);
    assert!(!rows[0].model.is_empty());
    assert!(
        !serde_json::to_string(&rows)
            .unwrap()
            .contains("private reply")
    );
    chunk(
        &mut stream,
        &(delta(json!({"content":"."}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    bounded(stream.write_all(b"0\r\n\r\n")).await.unwrap();
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    assert!(matches!(ask(&mut client, ClientAction::ListActivity).await,
                     ServerResult::Activity(rows) if rows.is_empty()));
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn inspecting_a_bound_live_stream_is_read_only_and_expires() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let run = receipt_run(&command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    ));
    let (mut stream, _) = request(&listener).await;
    // A single event exceeds the usual preview. Watching cannot reconstruct
    // the prefix, even if every publication reaches the first terminal.
    let full = "🦊思".repeat(5400);
    chunked(&mut stream, &delta(json!({"content":full}), Value::Null)).await;
    let first = preview_matching(&mut client, run.id, None, |p| p.truncated).await;
    assert_eq!(&full[first.text_offset as usize..], first.text);

    // A second terminal can attach mid-stream and inspect the prefix,
    // without changing the regular watcher or the durable journal.
    let mut reader = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let inspect = ClientAction::InspectTurnPreview {
        lease: first.lease,
        stream_id: first.stream_id.clone(),
    };
    assert!(matches!(
        ask(&mut reader, inspect.clone()).await,
        ServerResult::TurnPreview(None)
    ));
    let other = fixture.session(&mut reader).await;
    ask(
        &mut reader,
        ClientAction::BindSession {
            session_id: other.id,
        },
    )
    .await;
    assert!(matches!(
        ask(&mut reader, inspect.clone()).await,
        ServerResult::TurnPreview(None)
    ));
    ask(
        &mut reader,
        ClientAction::BindSession {
            session_id: session.id,
        },
    )
    .await;
    let before = last_event(&mut client).await;
    for stale in [
        ClientAction::InspectTurnPreview {
            lease: RunLease {
                epoch: first.lease.epoch + 1,
                ..first.lease
            },
            stream_id: first.stream_id.clone(),
        },
        ClientAction::InspectTurnPreview {
            lease: first.lease,
            stream_id: "expired".into(),
        },
    ] {
        assert!(matches!(
            ask(&mut reader, stale).await,
            ServerResult::TurnPreview(None)
        ));
    }
    let ServerResult::TurnPreview(Some(expanded)) = ask(&mut reader, inspect.clone()).await else {
        panic!("expected a live inspection");
    };
    assert_eq!(expanded.text, full);
    assert_eq!(expanded.text_offset, 0);
    assert!(!expanded.truncated && expanded.notices.is_empty());
    assert_eq!(last_event(&mut client).await, before);
    assert!(
        preview(&mut client, run.id, Some(position(&first)))
            .await
            .is_none()
    );
    let tail = preview(&mut client, run.id, None).await.unwrap();
    assert_eq!(tail.revision, expanded.revision);
    assert!(tail.truncated && tail.text_offset > 0);
    chunk(
        &mut stream,
        &(delta(json!({}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    bounded(stream.write_all(b"0\r\n\r\n")).await.unwrap();
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    // An executor can still be publishing its final phase after the last
    // journal write. The completed tail may remain, the expansion cannot.
    bounded(async {
        while let ServerResult::TurnPreview(Some(_)) = ask(&mut reader, inspect.clone()).await {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(matches!(
        ask(&mut reader, inspect).await,
        ServerResult::TurnPreview(None)
    ));
    drop(reader);
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn steering_a_live_generation_closes_its_stream_and_reuses_its_lease() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let run = receipt_run(&command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    ));
    let (mut first, _) = request(&listener).await;
    chunked(
        &mut first,
        &delta(json!({"content":"provisional reply"}), Value::Null),
    )
    .await;
    let preview =
        preview_matching(&mut client, run.id, None, |p| p.text == "provisional reply").await;

    let input_id = NodeId::new();
    command(
        ask(
            &mut client,
            ClientAction::Execute(Box::new(CommandRequest::new(Command::QueueInput {
                session_id: session.id,
                branch_id: run.branch_id,
                lease: run.lease(),
                input: QueuedInput {
                    id: input_id,
                    kind: QueuedInputKind::Steering,
                    text: "new direction".into(),
                    expanded: None,
                    attachments: Vec::new(),
                },
            }))),
        )
        .await,
    );
    let ServerResult::QueuedInputs(inputs) = ask(
        &mut client,
        ClientAction::GetQueuedInputs {
            session_id: session.id,
            branch_id: run.branch_id,
        },
    )
    .await
    else {
        panic!("expected queued inputs");
    };
    assert_eq!(inputs[0].id, Some(input_id));
    let steer = ClientAction::SteerTurn(SteeringRequest {
        lease: preview.lease,
        stream_id: preview.stream_id.clone(),
        input_id,
    });
    assert!(matches!(
        ask(&mut client, steer.clone()).await,
        ServerResult::SteeringRequested(true)
    ));
    closed(&mut first).await;
    let (mut second, body) = request(&listener).await;
    let messages = body["messages"].to_string();
    assert_eq!(messages.matches("new direction").count(), 1);
    assert!(!messages.contains("provisional reply"));
    chunked(
        &mut second,
        &delta(json!({"content":"changed"}), Value::Null),
    )
    .await;
    let replacement = preview_matching(&mut client, run.id, Some(position(&preview)), |p| {
        p.text == "changed"
    })
    .await;
    assert_eq!(replacement.lease, run.lease());
    assert_ne!(replacement.stream_id, preview.stream_id);
    assert!(matches!(
        ask(&mut client, steer).await,
        ServerResult::SteeringRequested(false)
    ));
    chunk(
        &mut second,
        &(delta(json!({"content":" direction"}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    bounded(second.write_all(b"0\r\n\r\n")).await.unwrap();
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    let saved = history(&mut client, run.branch_id).await;
    assert_eq!(saved.iter().filter(|node| node.id == input_id).count(), 1);
    assert!(
        !saved
            .iter()
            .any(|node| matches!(node.payload, NodePayload::InterruptedAssistant { .. }))
    );
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn live_preview_is_ephemeral_and_old_cursor_receives_a_resumed_epoch() {
    let (listener, endpoint) = listener().await;
    let (release, finish_resumed) = oneshot::channel();
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let (mut stream, first) = request(&listener).await;
        chunked(&mut stream, &delta(json!({
            "content":"Preview while the backend waits α.",
            "reasoning_content":"Unfinished reasoning.",
            "tool_calls":[{"index":0,"id":"preview-only","type":"function","function":{"name":"write","arguments":"{\"path\":\"never-created.txt\","}}]
        }), Value::Null)).await;
        // There are no further events to incidentally flush a throttled preview.
        closed(&mut stream).await;
        let (mut stream, second) = request(&listener).await;
        chunked(
            &mut stream,
            &delta(json!({"content":"Resumed preview"}), Value::Null),
        )
        .await;
        bounded(finish_resumed).await.unwrap();
        chunk(
            &mut stream,
            &(delta(json!({"content":" completed."}), json!("stop")) + "data: [DONE]\n\n"),
        )
        .await;
        bounded(stream.write_all(b"0\r\n\r\n")).await.unwrap();
        vec![first, second]
    })));
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let accepted = command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    );
    let run = receipt_run(&accepted);
    let first = preview_matching(&mut client, run.id, None, |preview| {
        preview.text.contains("Preview while")
            && preview.thinking.contains("Unfinished reasoning.")
            && preview
                .tools
                .first()
                .is_some_and(|tool| tool.arguments.ends_with(','))
    })
    .await;
    assert_eq!(first.lease, run.lease());
    assert_eq!(first.phase, TurnPhase::Generating);
    assert_eq!(first.thinking, "Unfinished reasoning.");
    assert_eq!(first.tools.len(), 1);
    assert_eq!(first.tools[0].arguments, "{\"path\":\"never-created.txt\",");
    let event_cursor = last_event(&mut client).await;
    assert!(
        preview(&mut client, run.id, Some(position(&first)))
            .await
            .is_none()
    );
    assert_eq!(last_event(&mut client).await, event_cursor);
    let ServerResult::Events(events) = ask(
        &mut client,
        ClientAction::ReadEvents {
            after: 0,
            limit: 100,
        },
    )
    .await
    else {
        panic!("expected events");
    };
    assert!(
        !serde_json::to_string(&events)
            .unwrap()
            .contains("Preview while")
    );
    let initial_history = history(&mut client, session.active_branch).await;
    assert!(!initial_history.iter().any(|node| matches!(&node.payload, NodePayload::Message(message) if message.role == Role::Assistant)));
    assert!(invocations(&mut client, run.id).await.is_empty());
    drop(client);

    let mut client = bounded(Client::connect(&fixture.paths)).await.unwrap();
    assert_eq!(
        preview(&mut client, run.id, None).await,
        Some(first.clone())
    );
    let cancel = CommandRequest::new(Command::RequestRunPause { lease: run.lease() });
    ask(&mut client, ClientAction::CancelTurn(Box::new(cancel))).await;
    let paused = finished_run(&mut client, run.id).await;
    assert_eq!(paused.state, RunState::Paused);
    let paused_history = history(&mut client, session.active_branch).await;
    assert!(paused_history.iter().any(|node| matches!(&node.payload,
        NodePayload::InterruptedAssistant { content, .. } if content.iter().any(|block|
            matches!(block, ContentBlock::Text { text, .. } if text.contains("Preview while"))))));
    let resumed = admitted(
        &mut client,
        ClientAction::ResumeTurn(Box::new(CommandRequest::new(Command::ResumeRun {
            run_id: run.id,
            expected_epoch: paused.epoch,
        }))),
    )
    .await;
    let resumed_run = receipt_run(&resumed);
    // Revisions are meaningful only within a stream. Even a high stale revision
    // must receive a new stream rather than suppressing resumed output forever.
    let old_cursor = PreviewCursor {
        stream_id: first.stream_id.clone(),
        revision: u64::MAX,
    };
    let second = preview_matching(&mut client, run.id, Some(old_cursor), |preview| {
        preview.text.contains("Resumed preview")
    })
    .await;
    assert_eq!(second.lease, resumed_run.lease());
    assert!(second.lease.epoch > first.lease.epoch);
    assert_ne!(second.stream_id, first.stream_id);
    assert!(
        preview(&mut client, run.id, Some(position(&second)))
            .await
            .is_none()
    );
    release.send(()).unwrap();
    let completed = finished_run(&mut client, run.id).await;
    assert_eq!(
        completed.state,
        RunState::Completed,
        "{:?}",
        completed.reason
    );
    assert!(!fixture.cwd.join("never-created.txt").exists());
    assert!(invocations(&mut client, run.id).await.is_empty());
    let saved = history(&mut client, session.active_branch).await;
    assert!(
        saved
            .iter()
            .any(|node| matches!(&node.payload, NodePayload::Message(message)
        if message.role == Role::Assistant && message.content.iter().any(|block|
            matches!(block, ContentBlock::Text { text, .. } if text == "Resumed preview completed."))))
    );
    provider.finish().await;
    drop(client);
    daemon.stop().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    assert!(preview(&mut client, run.id, None).await.is_none());
    assert_eq!(get_run(&mut client, run.id).await, completed);
    assert_eq!(history(&mut client, session.active_branch).await, saved);
    drop(client);
    daemon.stop().await;
}

async fn read_blob(client: &mut Client, reference: &BlobRef, offset: u64, length: u32) -> Vec<u8> {
    let ServerResult::BlobChunk {
        reference: returned,
        offset: returned_offset,
        bytes,
    } = ask(
        client,
        ClientAction::ReadBlob {
            reference: reference.clone(),
            offset,
            length,
        },
    )
    .await
    else {
        panic!("expected blob chunk");
    };
    assert_eq!(&returned, reference);
    assert_eq!(returned_offset, offset);
    bytes
}

async fn rejected(client: &mut Client, action: ClientAction, code: ErrorCode) {
    let error = bounded(client.request(action)).await.unwrap_err();
    assert!(
        matches!(error, RuntimeError::Remote(ProtocolError { code: actual, .. }) if actual == code),
        "unexpected rejection: {error}"
    );
}

#[tokio::test]
async fn journal_only_blob_reads_preserve_bytes_and_validate_bounds_and_integrity() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start_config(None).await;
    let store = BlobStore::open(fixture.paths.state.join("blobs")).unwrap();
    let bytes = (0..70_003)
        .map(|index| (index % 256) as u8)
        .collect::<Vec<_>>();
    let reference = store
        .put(&bytes[..], "application/octet-stream", bytes.len() as u64)
        .unwrap();
    let mut received = read_blob(&mut client, &reference, 0, MAX_BLOB_CHUNK_BYTES).await;
    assert_eq!(received.len(), MAX_BLOB_CHUNK_BYTES as usize);
    received.extend(
        read_blob(
            &mut client,
            &reference,
            MAX_BLOB_CHUNK_BYTES.into(),
            MAX_BLOB_CHUNK_BYTES,
        )
        .await,
    );
    assert_eq!(received, bytes);
    assert!(
        read_blob(&mut client, &reference, reference.byte_length, 1)
            .await
            .is_empty()
    );
    for (offset, length) in [
        (0, 0),
        (0, MAX_BLOB_CHUNK_BYTES + 1),
        (reference.byte_length + 1, 1),
        (u64::MAX, 1),
    ] {
        rejected(
            &mut client,
            ClientAction::ReadBlob {
                reference: reference.clone(),
                offset,
                length,
            },
            ErrorCode::InvalidRequest,
        )
        .await;
    }
    let mut wrong_length = reference.clone();
    wrong_length.byte_length += 1;
    rejected(
        &mut client,
        ClientAction::ReadBlob {
            reference: wrong_length,
            offset: 0,
            length: 1,
        },
        ErrorCode::Internal,
    )
    .await;
    let mut invalid_digest = reference.clone();
    invalid_digest.sha256 = "../not-a-blob".into();
    rejected(
        &mut client,
        ClientAction::ReadBlob {
            reference: invalid_digest,
            offset: 0,
            length: 1,
        },
        ErrorCode::InvalidRequest,
    )
    .await;
    let mut absent = reference.clone();
    absent.sha256 = "0".repeat(64);
    rejected(
        &mut client,
        ClientAction::ReadBlob {
            reference: absent,
            offset: 0,
            length: 1,
        },
        ErrorCode::NotFound,
    )
    .await;
    let target = fixture.paths.state.join("blobs").join(&reference.sha256);
    let mut damaged = bytes.clone();
    damaged[0] ^= 1;
    fs::write(target, damaged).unwrap();
    rejected(
        &mut client,
        ClientAction::ReadBlob {
            reference: reference.clone(),
            offset: reference.byte_length,
            length: 1,
        },
        ErrorCode::Internal,
    )
    .await;
    assert_eq!(
        last_event(&mut client).await,
        0,
        "artifact reads must not create transcript events"
    );
    drop(client);
    daemon.stop().await;
}

async fn store_text(client: &mut Client, bytes: &[u8]) -> BlobRef {
    let ServerResult::StoredBlob(reference) = ask(
        client,
        ClientAction::StoreTextBlob {
            base64: BASE64.encode(bytes),
        },
    )
    .await
    else {
        panic!("expected stored blob");
    };
    reference
}

#[tokio::test]
async fn text_upload_roundtrip_deduplicates_and_invalid_input_creates_no_artifact() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start_config(None).await;
    let text = "private fixture text λ\n".repeat(4000);
    let reference = store_text(&mut client, text.as_bytes()).await;
    assert_eq!(reference.media_type, "text/plain");
    assert_eq!(reference.byte_length, text.len() as u64);
    assert_eq!(store_text(&mut client, text.as_bytes()).await, reference);
    let bytes = bounded(async {
        let mut bytes = Vec::new();
        while bytes.len() < text.len() {
            let chunk = read_blob(
                &mut client,
                &reference,
                bytes.len() as u64,
                MAX_BLOB_CHUNK_BYTES,
            )
            .await;
            assert!(!chunk.is_empty(), "blob retrieval must advance before EOF");
            bytes.extend(chunk);
        }
        bytes
    })
    .await;
    assert_eq!(bytes, text.as_bytes());
    let at_limit = store_text(&mut client, &vec![b'x'; 4 * 1024 * 1024]).await;
    assert_eq!(at_limit.byte_length, 4 * 1024 * 1024);
    assert_eq!(
        read_blob(&mut client, &at_limit, at_limit.byte_length - 1, 1).await,
        b"x"
    );
    let empty = store_text(&mut client, b"").await;
    assert_eq!(empty.byte_length, 0);
    assert!(read_blob(&mut client, &empty, 0, 1).await.is_empty());
    let files = || {
        let mut files = fs::read_dir(fixture.paths.state.join("blobs"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        files.sort();
        files
    };
    let before = files();
    for base64 in [
        "not valid base64!".into(),
        BASE64.encode([0xff, 0xfe]),
        BASE64.encode(vec![b'x'; 4 * 1024 * 1024 + 1]),
    ] {
        rejected(
            &mut client,
            ClientAction::StoreTextBlob { base64 },
            ErrorCode::InvalidRequest,
        )
        .await;
        assert_eq!(files(), before);
    }
    // The client can reject oversized text before starting a transfer.
    // Check the daemon independently with a well-formed first part.
    rejected(
        &mut client,
        ClientAction::StoreBlobPart {
            upload_id: CommandId::new(),
            image: false,
            offset: 0,
            total: MAX_STORED_TEXT_BYTES + 1,
            base64: BASE64.encode(vec![b'x'; UPLOAD_PART_BYTES]),
        },
        ErrorCode::InvalidRequest,
    )
    .await;
    assert_eq!(files(), before);
    assert_eq!(last_event(&mut client).await, 0);
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn skill_checkpoint_uses_captured_home_and_keeps_instruction_bodies_lazy() {
    let (listener, endpoint) = listener().await;
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let mut requests = Vec::new();
        for _ in 0..2 {
            let (mut stream, request) = request(&listener).await;
            reply(
                &mut stream,
                &(delta(json!({"content":"Fixture complete."}), json!("stop"))
                    + "data: [DONE]\n\n"),
            )
            .await;
            requests.push(request);
        }
        requests
    })));
    let fixture = Fixture::new();
    let home = fixture._directory.path().join("captured home");
    let codex = fixture._directory.path().join("captured codex override");
    for (path, name, description) in [
        (
            home.join(".codex/skills/shadow"),
            "must-not-be-selected",
            "Default root is overridden.",
        ),
        (
            codex.join("skills/captured"),
            "runtime-captured-skill",
            "Use this fixture skill to inspect a saved runtime.",
        ),
    ] {
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("SKILL.md"), format!("---\nname: {name}\ndescription: {description}\n---\nPRIVATE_SKILL_BODY_ONLY_AFTER_LOAD\n")).unwrap();
    }
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture
        .session_with_environment(
            &mut client,
            vec![
                (OsString::from("HOME"), home.clone().into_os_string()),
                (OsString::from("CODEX_HOME"), codex.clone().into_os_string()),
                (OsString::from("SHELL"), OsString::from("/bin/sh")),
            ],
        )
        .await;
    let accepted = command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    );
    let run = finished_run(&mut client, receipt_run(&accepted).id).await;
    assert_eq!(run.state, RunState::Completed, "{:?}", run.reason);
    let saved = history(&mut client, session.active_branch).await;
    let index = saved
        .iter()
        .filter_map(|node| match &node.payload {
            NodePayload::SystemPatch(patch) => patch
                .sections
                .iter()
                .find(|(name, _)| name == "skills")
                .and_then(|(_, text)| text.as_ref()?.as_inline()),
            _ => None,
        })
        .next_back()
        .expect("skill metadata must be checkpointed before inference");
    assert!(index.contains("runtime-captured-skill"));
    assert!(!index.contains("must-not-be-selected"));
    let metadata: Vec<Value> = serde_json::from_str(index.rsplit("\n\n").next().unwrap()).unwrap();
    assert_eq!(
        metadata.len(),
        1 + quip_tools::skills::BUILTIN_SKILLS.len(),
        "the captured catalog must exclude daemon ambient sources"
    );
    assert_eq!(metadata[0]["name"], "runtime-captured-skill");
    // Quip's own skills come last, from its state directory.
    for (entry, skill) in metadata[1..].iter().zip(quip_tools::skills::BUILTIN_SKILLS) {
        assert_eq!(entry["name"], skill.name);
        assert_eq!(entry["source"]["kind"], "builtin");
    }
    assert_eq!(
        metadata[0]["path"],
        "quip-resource://codex/skills/captured/SKILL.md"
    );
    assert!(!index.contains(codex.to_str().unwrap()));
    assert!(
        !serde_json::to_string(&saved)
            .unwrap()
            .contains("PRIVATE_SKILL_BODY_ONLY_AFTER_LOAD")
    );
    // A second session has no captured HOME. It must not discover skills from
    // the daemon's ambient environment or reuse the first session's catalog.
    let second = fixture.session(&mut client).await;
    let accepted = admitted(
        &mut client,
        ClientAction::StartTurn(Box::new(prompt(&second, 0))),
    )
    .await;
    assert_eq!(
        finished_run(&mut client, receipt_run(&accepted).id)
            .await
            .state,
        RunState::Completed
    );
    let requests = provider.finish().await;
    let first = serde_json::to_string(&requests[0]).unwrap();
    assert!(first.contains("runtime-captured-skill"));
    assert!(!first.contains("must-not-be-selected"));
    assert!(!first.contains("PRIVATE_SKILL_BODY_ONLY_AFTER_LOAD"));
    let advertised = |request: &Value| {
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "load_skill")
    };
    assert!(advertised(&requests[0]));
    assert!(!advertised(&requests[1]));
    assert!(
        !serde_json::to_string(&requests[1])
            .unwrap()
            .contains("runtime-captured-skill")
    );
    drop(client);
    daemon.stop().await;
}

/// The session RPC's long-poll, with a preview watch on `run`.
async fn wait_events(
    client: &mut Client,
    session_id: SessionId,
    after: EventSequence,
    limit: u32,
    preview: PreviewWatch,
) -> EventWait {
    let ServerResult::EventWait(wait) = ask(
        client,
        ClientAction::WaitEvents {
            session_id,
            after,
            limit,
            preview: Some(preview),
            wait_ms: MAX_EVENT_WAIT_MS,
        },
    )
    .await
    else {
        panic!("expected an event wait");
    };
    *wait
}

/// Where the next wait starts once `wait` has been applied.
fn next_cursor(after: EventSequence, wait: &EventWait) -> EventSequence {
    match wait.events.last() {
        Some(last) if last.sequence < wait.session_head => last.sequence,
        _ => wait.head.max(after),
    }
}

#[tokio::test]
async fn a_long_poll_wakes_on_streamed_previews_whose_offsets_match_the_stream() {
    let piece = "🦊λ思 streamed ".repeat(64);
    let pieces = 40;
    let full = piece.repeat(pieces);
    assert!(full.len() > 2 * 16 * 1024);
    let (listener, endpoint) = listener().await;
    let (send, mut sends) = tokio::sync::mpsc::unbounded_channel::<usize>();
    let provider = ProviderTask(Some(tokio::spawn({
        let piece = piece.clone();
        async move {
            let (mut stream, request) = request(&listener).await;
            bounded(stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")).await.unwrap();
            // Each message from the test releases that many pieces.
            let mut sent = 0;
            while sent < pieces {
                let count = bounded(sends.recv()).await.unwrap();
                for _ in 0..count {
                    chunk(&mut stream, &delta(json!({"content": piece}), Value::Null)).await;
                    sent += 1;
                }
            }
            bounded(sends.recv()).await.unwrap();
            chunk(
                &mut stream,
                &(delta(json!({}), json!("stop")) + "data: [DONE]\n\n"),
            )
            .await;
            bounded(stream.write_all(b"0\r\n\r\n")).await.unwrap();
            vec![request]
        }
    })));
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let run = receipt_run(&command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    ));
    let watch = |after: Option<PreviewCursor>| PreviewWatch {
        run_id: run.id,
        after,
    };

    // Follow the run until its stream has begun. The executor commits
    // nothing more until the provider answers, so the chat's head then holds.
    let mut cursor = 0;
    let mut followed = None;
    let started = bounded(async {
        loop {
            let wait = wait_events(
                &mut client,
                session.id,
                cursor,
                100,
                watch(followed.clone()),
            )
            .await;
            cursor = next_cursor(cursor, &wait);
            if let Some(preview) = wait.preview {
                followed = Some(position(&preview));
                if preview.phase == TurnPhase::Generating {
                    break preview;
                }
            }
        }
    })
    .await;
    assert!(started.text.is_empty());
    let ServerResult::EventWait(heads) = ask(
        &mut client,
        ClientAction::WaitEvents {
            session_id: session.id,
            after: 0,
            limit: 0,
            preview: None,
            wait_ms: 0,
        },
    )
    .await
    else {
        panic!("expected an event wait");
    };
    let cursor = heads.head;

    // A parked wait wakes on the first streamed text, long before 25 s.
    let mut waiter = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let parked = tokio::spawn({
        let (session_id, after) = (session.id, followed.clone());
        async move {
            let wait = wait_events(
                &mut waiter,
                session_id,
                cursor,
                100,
                PreviewWatch {
                    run_id: run.id,
                    after,
                },
            )
            .await;
            (wait, std::time::Instant::now())
        }
    });
    sleep(Duration::from_millis(200)).await;
    let released = std::time::Instant::now();
    send.send(1).unwrap();
    let (woken, at) = bounded(parked).await.unwrap();
    assert!(at.duration_since(released) < Duration::from_secs(2));
    let first = woken.preview.expect("the wait woke for the preview");
    assert_eq!(first.stream_id, started.stream_id);
    assert!(woken.events.is_empty() && !woken.timed_out);
    assert!(piece.starts_with(&first.text) && first.text_offset == 0);

    // Every later snapshot covers exactly offset..offset + len of the
    // stream, cut on character boundaries, until the whole stream is seen.
    // Releasing the rest in batches lets several snapshots go out.
    for batch in [3; 13] {
        send.send(batch).unwrap();
        sleep(Duration::from_millis(30)).await;
    }
    let mut cursor = cursor;
    let mut followed = Some(position(&first));
    let mut offsets = vec![first.text_offset];
    bounded(async {
        loop {
            let wait = wait_events(
                &mut client,
                session.id,
                cursor,
                100,
                watch(followed.clone()),
            )
            .await;
            cursor = next_cursor(cursor, &wait);
            let Some(preview) = wait.preview else {
                continue;
            };
            followed = Some(position(&preview));
            let start = preview.text_offset as usize;
            assert_eq!(&full[start..start + preview.text.len()], preview.text);
            assert!(
                offsets
                    .last()
                    .is_none_or(|last| *last <= preview.text_offset)
            );
            offsets.push(preview.text_offset);
            if start + preview.text.len() == full.len() {
                break;
            }
        }
    })
    .await;
    assert!(
        *offsets.last().unwrap() > 0,
        "the tail dropped bytes: {offsets:?}"
    );
    send.send(0).unwrap();
    let completed = finished_run(&mut client, run.id).await;
    assert_eq!(
        completed.state,
        RunState::Completed,
        "{:?}",
        completed.reason
    );
    // The saved reply is the whole stream, kept as a text blob at this size.
    let saved = history(&mut client, session.active_branch).await;
    let source = saved
        .iter()
        .find_map(|node| match &node.payload {
            NodePayload::Message(message) if message.role == Role::Assistant => {
                message.content.iter().find_map(|block| match block {
                    ContentBlock::TextBlob {
                        source,
                        kind: TextBlobKind::Text,
                        ..
                    } => Some(source.clone()),
                    _ => None,
                })
            }
            _ => None,
        })
        .expect("the reply is saved");
    let mut bytes = Vec::new();
    while bytes.len() < full.len() {
        let next = read_blob(
            &mut client,
            &source,
            bytes.len() as u64,
            MAX_BLOB_CHUNK_BYTES,
        )
        .await;
        assert!(!next.is_empty());
        bytes.extend(next);
    }
    assert_eq!(bytes, full.as_bytes());
    provider.finish().await;
    drop(client);
    daemon.stop().await;
}

/// Follows a chat with short pages, applying each answer's events before its
/// preview, until a preview shows the final answer's stream. Fails if that
/// stream's preview comes before the tool call committed ahead of it.
/// Returns the streams whose previews it saw, in order.
async fn follow_to_final_answer(
    client: &mut Client,
    session_id: SessionId,
    run_id: RunId,
) -> Vec<String> {
    let mut cursor = 0;
    let mut followed: Option<PreviewCursor> = None;
    let mut tool_call_seen = false;
    let mut streams = Vec::new();
    bounded(async {
        loop {
            let wait = wait_events(
                client,
                session_id,
                cursor,
                2,
                PreviewWatch {
                    run_id,
                    after: followed.clone(),
                },
            )
            .await;
            cursor = next_cursor(cursor, &wait);
            tool_call_seen |= wait.events.iter().any(|event| matches!(&event.event,
                Event::NodeAppended { node, .. } if matches!(&node.payload,
                    NodePayload::Message(message) if message.role == Role::Assistant
                        && message.content.iter().any(|block| matches!(block, ContentBlock::ToolCall { .. })))));
            let Some(preview) = wait.preview else {
                continue;
            };
            followed = Some(position(&preview));
            if streams.last() != Some(&preview.stream_id) {
                streams.push(preview.stream_id.clone());
            }
            if preview.text.contains("Final answer") {
                assert!(
                    tool_call_seen,
                    "the second stream's preview arrived before the tool call that preceded it"
                );
                break streams;
            }
        }
    })
    .await
}

#[tokio::test]
async fn a_new_streams_preview_never_reaches_a_client_before_the_message_ahead_of_it() {
    let (listener, endpoint) = listener().await;
    let (release, released) = oneshot::channel();
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let (mut stream, first) = request(&listener).await;
        reply(
            &mut stream,
            &tool(
                "call-1",
                "write",
                json!({"path":"ordered.txt","content":"x"}),
            ),
        )
        .await;
        let (mut stream, second) = request(&listener).await;
        chunked(
            &mut stream,
            &delta(json!({"content":"Final answer streaming"}), Value::Null),
        )
        .await;
        bounded(released).await.unwrap();
        chunk(
            &mut stream,
            &(delta(json!({"content":"."}), json!("stop")) + "data: [DONE]\n\n"),
        )
        .await;
        bounded(stream.write_all(b"0\r\n\r\n")).await.unwrap();
        vec![first, second]
    })));
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let run = receipt_run(&command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    ));
    // Follow live, applying events before previews as the session RPC does.
    let streams = follow_to_final_answer(&mut client, session.id, run.id).await;
    assert!(streams.len() >= 2, "{streams:?}");
    // A client that starts late reads the backlog in short pages while the
    // second stream's preview already exists: it must still get the tool
    // call first.
    let mut late = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let streams = follow_to_final_answer(&mut late, session.id, run.id).await;
    assert_eq!(streams.len(), 1);
    release.send(()).unwrap();
    let completed = finished_run(&mut client, run.id).await;
    assert_eq!(
        completed.state,
        RunState::Completed,
        "{:?}",
        completed.reason
    );
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("ordered.txt")).unwrap(),
        "x"
    );
    provider.finish().await;
    drop(client);
    daemon.stop().await;
}
