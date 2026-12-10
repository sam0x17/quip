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

async fn preview_matching(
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

async fn chunked(stream: &mut TcpStream, body: &str) {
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
                .and_then(|(_, text)| text.as_ref()),
            _ => None,
        })
        .next_back()
        .expect("skill metadata must be checkpointed before inference");
    assert!(index.contains("runtime-captured-skill"));
    assert!(!index.contains("must-not-be-selected"));
    let metadata: Vec<Value> = serde_json::from_str(index.rsplit("\n\n").next().unwrap()).unwrap();
    assert_eq!(
        metadata.len(),
        2,
        "the captured catalog must exclude daemon ambient sources"
    );
    assert_eq!(metadata[0]["name"], "runtime-captured-skill");
    // Quip's own skill comes last, from its state directory.
    assert_eq!(metadata[1]["name"], "conversation-transfer");
    assert_eq!(metadata[1]["source"]["kind"], "builtin");
    assert!(
        PathBuf::from(metadata[0]["path"].as_str().unwrap())
            .starts_with(fs::canonicalize(&codex).unwrap())
    );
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
