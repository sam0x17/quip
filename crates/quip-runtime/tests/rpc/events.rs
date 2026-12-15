//! The event stream against a daemon in this process: a turn's session
//! events, a host that stops reading, image blocks, a daemon restart and a
//! rewound stream. Turns start through a plain daemon client.

use super::*;
use base64::Engine as _;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nfixture image";

pub(super) fn delta(value: Value, finish: Value) -> String {
    format!(
        "data: {}\n\n",
        json!({"choices":[{"index":0,"delta":value,"finish_reason":finish}]})
    )
}

/// Starts a streamed answer whose body arrives in chunks.
pub(super) async fn chunked(stream: &mut TcpStream, body: &str) {
    bounded(stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")).await.unwrap();
    chunk(stream, body).await;
}

async fn chunk(stream: &mut TcpStream, body: &str) {
    bounded(stream.write_all(format!("{:x}\r\n{body}\r\n", body.len()).as_bytes()))
        .await
        .unwrap();
}

/// Ends a chunked answer with `text` and its stop.
pub(super) async fn finish(stream: &mut TcpStream, text: &str) {
    chunk(
        stream,
        &(delta(json!({"content": text}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    chunk(stream, "").await;
    bounded(stream.shutdown()).await.unwrap();
}

/// Starts a turn of the chat with `content` as its user message.
async fn begin(client: &mut Client, session: &Session, content: Vec<ContentBlock>) -> RunId {
    let ServerResult::Branch(branch) = ask(
        client,
        ClientAction::GetBranch {
            branch_id: session.active_branch,
        },
    )
    .await
    else {
        panic!("expected the branch");
    };
    let id = RunId::new();
    let turn = CommandRequest::new(Command::BeginTurn {
        id,
        session_id: session.id,
        branch_id: session.active_branch,
        expected_revision: branch.context_revision,
        user_node_id: NodeId::new(),
        message: Message {
            role: Role::User,
            content,
            tool_call_id: None,
            model: None,
            usage: None,
        },
        supersede: None,
        from_queue: None,
    });
    let ServerResult::Command(_) = ask(client, ClientAction::StartTurn(Box::new(turn))).await
    else {
        panic!("expected a turn receipt");
    };
    id
}

fn said(text: &str) -> Vec<ContentBlock> {
    vec![ContentBlock::Text {
        text: text.into(),
        item: None,
    }]
}

async fn finished(client: &mut Client, run_id: RunId) -> Run {
    bounded(async {
        loop {
            let ServerResult::Run(run) = ask(client, ClientAction::GetRun { run_id }).await else {
                panic!("expected a run");
            };
            if !matches!(run.state, RunState::Running | RunState::Waiting) {
                break run;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
}

/// The chat's journal events after `after`, read by a plain client.
async fn journal(client: &mut Client, session_id: SessionId, after: EventSequence) -> Vec<Value> {
    let ServerResult::EventWait(wait) = ask(
        client,
        ClientAction::WaitEvents {
            session_id,
            after,
            limit: 256,
            preview: None,
            wait_ms: 0,
        },
    )
    .await
    else {
        panic!("expected events");
    };
    wait.events
        .iter()
        .map(|event| serde_json::to_value(event).unwrap())
        .collect()
}

/// The event records up to the first that `last` accepts, and the
/// responses written meanwhile.
async fn until(host: &mut Host, last: impl Fn(&Value) -> bool) -> (Vec<Value>, Vec<Value>) {
    let mut records = Vec::new();
    let mut responses = Vec::new();
    loop {
        let record = host.next().await;
        if record["type"] == "response" {
            responses.push(record);
            continue;
        }
        let done = last(&record);
        records.push(record);
        if done {
            return (records, responses);
        }
    }
}

fn settled(record: &Value) -> bool {
    record["type"] == "agent_settled"
}

/// Each record's type, with a message update's event type after a colon.
pub(super) fn kinds(records: &[Value]) -> Vec<String> {
    records
        .iter()
        .map(|record| {
            let kind = record["type"].as_str().unwrap();
            match record["assistantMessageEvent"]["type"].as_str() {
                Some(event) => format!("{kind}:{event}"),
                None => kind.to_owned(),
            }
        })
        .collect()
}

fn session_events(records: &[Value]) -> Vec<Value> {
    records
        .iter()
        .filter(|record| record["type"] != "journal_event")
        .cloned()
        .collect()
}

fn journal_events(records: &[Value]) -> Vec<Value> {
    records
        .iter()
        .filter(|record| record["type"] == "journal_event")
        .map(|record| record["event"].clone())
        .collect()
}

async fn saved_chat(fixture: &Fixture, client: &mut Client) -> (Session, RpcOptions) {
    let session = fixture.session(client, "rpc events").await;
    let options = fixture.options(
        RpcSelection::Existing(session.id),
        PreparedSetup::default(),
        RpcTuning::default(),
    );
    (session, options)
}

#[tokio::test]
async fn a_prompt_streams_its_turn_as_session_events() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let (session, options) = saved_chat(&fixture, &mut client).await;
    let (mut host, ready) = fixture.rpc(options, 1024 * 1024).await;
    let cursor = ready["eventCursor"].as_u64().unwrap();

    let run_id = begin(&mut client, &session, said("Say hello")).await;
    let mut stream = request(&listener).await;
    chunked(&mut stream, &delta(json!({"content": "Hel"}), Value::Null)).await;
    // The first delta reaches the host while the answer is still open.
    let (mut records, _) = until(&mut host, |record| {
        record["assistantMessageEvent"]["type"] == "text_delta"
    })
    .await;
    finish(&mut stream, "lo there").await;
    records.extend(until(&mut host, settled).await.0);
    assert_eq!(
        finished(&mut client, run_id).await.state,
        RunState::Completed
    );

    let kinds = kinds(&records);
    let deltas = kinds
        .iter()
        .filter(|kind| *kind == "message_update:text_delta")
        .count();
    assert!(deltas >= 1, "{kinds:?}");
    let mut expected = vec![
        "agent_start",
        "turn_start",
        "message_start",
        "message_end",
        "message_start",
        "message_update:text_start",
    ];
    expected.extend(std::iter::repeat_n("message_update:text_delta", deltas));
    expected.extend([
        "message_update:text_end",
        "message_end",
        "turn_end",
        "agent_end",
        "agent_settled",
    ]);
    assert_eq!(kinds, expected, "{records:#?}");

    let streamed: String = records
        .iter()
        .filter_map(|record| record["assistantMessageEvent"]["delta"].as_str())
        .collect();
    assert!("Hello there".starts_with(&streamed) && streamed.starts_with("Hel"));
    assert_eq!(records[3]["message"]["role"], "user");
    assert_eq!(
        records[3]["message"]["content"],
        json!([{"type": "text", "text": "Say hello"}])
    );
    let pending = &records[4]["message"];
    assert_eq!(
        (&pending["role"], &pending["stopReason"], &pending["model"]),
        (
            &json!("assistant"),
            &json!("pending"),
            &json!("fixture-qwen")
        )
    );
    let end = records.len() - 5;
    assert_eq!(
        records[end]["assistantMessageEvent"]["content"],
        "Hello there"
    );
    assert_eq!(records[end + 1]["message"]["stopReason"], "stop");
    assert_eq!(
        records[end + 1]["message"]["content"],
        json!([{"type": "text", "text": "Hello there"}])
    );
    assert_eq!(records[end + 2]["message"], records[end + 1]["message"]);
    assert_eq!(records[end + 3]["messages"].as_array().unwrap().len(), 2);
    assert_eq!(records[end + 4]["aborted"], false);

    // Records from the journal carry its sequence, in order; those from
    // previews carry none.
    let sequences: Vec<u64> = records
        .iter()
        .filter_map(|record| record["seq"].as_u64())
        .collect();
    assert!(sequences.iter().all(|seq| *seq > cursor));
    assert!(sequences.is_sorted());
    for record in &records[4..end] {
        assert!(record.get("seq").is_none(), "{record}");
    }

    // A ping reports the cursor the stream has reached.
    let ping = host.call(json!({"id": "ping", "type": "ping"})).await;
    assert_eq!(data(&ping)["eventCursor"], *sequences.last().unwrap());
    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
}

#[tokio::test]
async fn a_host_that_stops_reading_holds_the_stream_back_without_losing_events() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let session = fixture.session(&mut client, "rpc events").await;
    // A queue of four records fills soon after the host stops reading, so
    // the stream stops reading the journal and catches up from it later.
    let tuning = RpcTuning {
        event_records: 4,
        event_bytes: 4096,
        ..RpcTuning::default()
    };
    let options = fixture.options(
        RpcSelection::Existing(session.id),
        PreparedSetup::default(),
        tuning,
    );
    // A pipe smaller than one record stalls the writer.
    let (mut host, ready) = fixture.rpc(options, 256).await;
    let cursor = ready["eventCursor"].as_u64().unwrap();
    let subscribed = host
        .call(json!({"id": "s", "type": "subscribe", "journal": true}))
        .await;
    assert_eq!(data(&subscribed)["cursor"], cursor);

    // The turn streams a reply far longer than a preview holds, in pieces,
    // and runs to its end while the host reads nothing.
    let run_id = begin(&mut client, &session, said("Say a lot")).await;
    let mut stream = request(&listener).await;
    let piece = "0123456789abcdef".repeat(256);
    chunked(&mut stream, &delta(json!({"content": piece}), Value::Null)).await;
    for _ in 1..64 {
        chunk(&mut stream, &delta(json!({"content": piece}), Value::Null)).await;
    }
    finish(&mut stream, "end").await;
    assert_eq!(
        finished(&mut client, run_id).await.state,
        RunState::Completed
    );
    sleep(Duration::from_millis(200)).await;

    let (records, _) = until(&mut host, settled).await;
    let expected = journal(&mut client, session.id, cursor).await;
    assert!(!expected.is_empty());
    assert_eq!(journal_events(&records), expected, "every event, in order");
    let sessions = session_events(&records);
    assert_eq!(kinds(&sessions)[..2], ["agent_start", "turn_start"]);
    let gaps = sessions
        .iter()
        .filter(|record| record["type"] == "resync" && record["reason"] == "stream_gap")
        .count();
    assert!(gaps <= 1, "{gaps} gaps");
    let text = piece.repeat(64) + "end";
    let streamed: String = sessions
        .iter()
        .filter_map(|record| record["assistantMessageEvent"]["delta"].as_str())
        .collect();
    if gaps == 0 {
        assert!(text.starts_with(&streamed));
    }
    let reply = sessions
        .iter()
        .find(|record| record["type"] == "message_end" && record["message"]["role"] == "assistant")
        .expect("the reply ends");
    assert_eq!(reply["message"]["stopReason"], "stop");
    assert_eq!(
        reply["message"]["content"],
        json!([{"type": "text", "text": text}])
    );
    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
}

#[tokio::test]
async fn image_blocks_in_events_are_references_unless_subscribed_inline() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let (session, options) = saved_chat(&fixture, &mut client).await;
    let ServerResult::StoredBlob(image) = ask(
        &mut client,
        ClientAction::StoreImageBlob {
            base64: base64::engine::general_purpose::STANDARD.encode(PNG),
        },
    )
    .await
    else {
        panic!("expected a stored image");
    };
    let (mut host, _) = fixture.rpc(options, 1024 * 1024).await;
    let prompt = || {
        vec![
            ContentBlock::Text {
                text: "Describe it".into(),
                item: None,
            },
            ContentBlock::Image {
                source: image.clone(),
            },
        ]
    };
    let turn = async |host: &mut Host, client: &mut Client| {
        begin(client, &session, prompt()).await;
        let mut stream = request(&listener).await;
        reply(&mut stream, "A picture.").await;
        let (records, _) = until(host, settled).await;
        records
            .into_iter()
            .find(|record| record["type"] == "message_end")
            .expect("the user message ends")
    };

    let user = turn(&mut host, &mut client).await;
    assert_eq!(
        user["message"]["content"][1],
        json!({
            "type": "image",
            "mimeType": "image/png",
            "blob": {"sha256": image.sha256, "bytes": PNG.len(), "mimeType": "image/png"},
        })
    );

    let subscribed = host
        .call(json!({"id": "s", "type": "subscribe", "images": "inline"}))
        .await;
    data(&subscribed);
    let user = turn(&mut host, &mut client).await;
    assert_eq!(
        user["message"]["content"][1],
        json!({
            "type": "image",
            "data": base64::engine::general_purpose::STANDARD.encode(PNG),
            "mimeType": "image/png",
        })
    );
    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
}

#[tokio::test]
async fn a_daemon_restart_mid_stream_loses_and_restores_the_connection_without_losing_events() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let (session, options) = saved_chat(&fixture, &mut client).await;
    let (mut host, ready) = fixture.rpc(options, 1024 * 1024).await;
    let cursor = ready["eventCursor"].as_u64().unwrap();
    host.call(json!({"id": "s", "type": "subscribe", "journal": true}))
        .await;

    begin(&mut client, &session, said("Say hello")).await;
    let mut stream = request(&listener).await;
    chunked(&mut stream, &delta(json!({"content": "Hel"}), Value::Null)).await;
    let (mut records, _) = until(&mut host, |record| {
        record["assistantMessageEvent"]["type"] == "text_delta"
    })
    .await;
    // The user service says it is restarting the daemon, as `quip restart`
    // does while the old daemon stops.
    let service = fixture.paths.config.join("service");
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&service)
        .unwrap();
    let write_record = |name: &str, value: &Value| {
        let temporary = service.join("record.tmp");
        let file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temporary)
            .unwrap();
        serde_json::to_writer(file, value).unwrap();
        fs::rename(temporary, service.join(name)).unwrap();
    };
    let registration = |generation: &str| {
        json!({
            "executable": service.join("bin").join(generation).join("quip"),
            "contents": "", "digest": generation,
            "installed": true, "enabled": true, "inhibited": false,
        })
    };
    // Startup now reads the entire pending update before opening the
    // journal. Keep the ordinary update in place through reconnection.
    let before = json!({
        "application": "quip", "version": 1, "generation": 1,
        "identity": {
            "service_id": "test", "platform": "systemd",
            "uid": rustix::process::geteuid().as_raw(),
            "state": fixture.paths.state, "config": fixture.paths.config,
            "home": fixture.home, "registration": service.join("test.service"),
        },
        "current": registration("previous"),
    });
    let mut stopping = before.clone();
    stopping["pending"] = json!("stopping");
    write_record("owner.json", &stopping);
    drop(client);
    daemon.stop().await;
    drop(stream);
    let (lost, _) = until(&mut host, |record| record["type"] == "connection_state").await;
    assert_eq!(
        lost.last().unwrap(),
        &json!({"type": "connection_state", "state": "lost", "daemon": "restarting"})
    );
    records.extend(lost);
    // The update that follows is written as it begins.
    write_record(
        "update.json",
        &json!({
            "version": 1, "phase": "applying", "restart": true,
            "before": before, "candidate": registration("digest"),
        }),
    );
    let (updating, _) = until(&mut host, |record| record["type"] == "connection_state").await;
    assert_eq!(
        updating.last().unwrap(),
        &json!({"type": "connection_state", "state": "lost", "daemon": "updating"})
    );
    records.extend(updating);

    // The update keeps its record until the new daemon answers, so the
    // stream reconnects without a record in between. Removed before the
    // daemon listened, the records would leave a moment with no service
    // activity, which a retry reports as another `lost`.
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let (back, _) = until(&mut host, settled).await;
    std::fs::remove_dir_all(&service).unwrap();
    let sessions = session_events(&back);
    assert_eq!(
        sessions[..2],
        [
            json!({"type": "connection_state", "state": "restored", "daemonPid": std::process::id()}),
            json!({"type": "resync", "reason": "reconnected", "cursor": sessions[1]["cursor"]}),
        ]
    );
    // The reply the restart cut short ends aborted, and the run with it.
    let kinds = kinds(&sessions[2..]);
    assert_eq!(kinds[kinds.len() - 2..], ["agent_end", "agent_settled"]);
    let end = sessions
        .iter()
        .find(|record| record["type"] == "message_end" && record["message"]["role"] == "assistant")
        .expect("the reply ends");
    assert_eq!(end["message"]["stopReason"], "aborted");
    records.extend(back);
    assert_eq!(
        journal_events(&records),
        journal(&mut client, session.id, cursor).await,
        "no event is lost across the restart"
    );
    let state = host.call(json!({"id": "state", "type": "get_state"})).await;
    assert_eq!(data(&state)["sessionId"], session.id.to_string());
    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
}

#[tokio::test]
async fn an_ephemeral_chat_gone_with_its_daemon_is_lost() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, client) = fixture.start(&endpoint, None).await;
    drop(client);
    let options = fixture.options(
        RpcSelection::New { ephemeral: true },
        PreparedSetup::default(),
        RpcTuning::default(),
    );
    let (mut host, _) = fixture.rpc(options, 1024 * 1024).await;
    daemon.stop().await;
    let (daemon, _client) = fixture.start(&endpoint, None).await;
    // Replaying the chat's creation on the new daemon makes it again, with
    // a later creation time, which the stream recognises.
    let (records, _) = until(&mut host, |record| record["type"] == "resync").await;
    assert_eq!(
        records,
        [
            json!({"type": "connection_state", "state": "lost"}),
            json!({"type": "resync", "reason": "session_lost", "cursor": records[1]["cursor"]}),
        ]
    );
    let state = host.call(json!({"id": "state", "type": "get_state"})).await;
    failure(&state, "session_unavailable");
    let subscribed = host
        .call(json!({"id": "s", "type": "subscribe", "journal": true}))
        .await;
    failure(&subscribed, "session_unavailable");
    let entries = host
        .call(json!({"id": "entries", "type": "get_entries"}))
        .await;
    failure(&entries, "session_unavailable");
    // Commands that need no chat still reach the daemon.
    let ping = host.call(json!({"id": "ping", "type": "ping"})).await;
    assert_eq!(data(&ping)["daemonPid"], std::process::id());
    let models = host
        .call(json!({"id": "models", "type": "get_available_models"}))
        .await;
    data(&models);
    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
}

#[tokio::test]
async fn a_rewound_stream_replays_journal_events_and_the_runs_after_its_cursor() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let (session, options) = saved_chat(&fixture, &mut client).await;
    let (mut host, ready) = fixture.rpc(options, 1024 * 1024).await;
    let cursor = ready["eventCursor"].as_u64().unwrap();
    host.call(json!({"id": "s", "type": "subscribe", "journal": true}))
        .await;
    begin(&mut client, &session, said("Say hello")).await;
    let mut stream = request(&listener).await;
    reply(&mut stream, "Hello again.").await;
    let (original, _) = until(&mut host, settled).await;
    let head = journal(&mut client, session.id, cursor)
        .await
        .last()
        .unwrap()["sequence"]
        .as_u64()
        .unwrap();

    let past = host
        .call(json!({"id": "past", "type": "subscribe", "after": head + 1}))
        .await;
    failure(&past, "invalid_request");
    let mut commands = quip_test_support::rpc_fixture::inputs("resync-replay");
    commands[0]["after"] = json!(cursor);
    host.send_all(&commands).await;
    let (replayed, responses) = until(&mut host, settled).await;
    let response = match responses.as_slice() {
        [response] => response.clone(),
        [] => host.next().await,
        _ => panic!("one response: {responses:?}"),
    };
    assert_eq!(data(&response), &json!({"cursor": cursor, "head": head}));
    let mut replay = replayed.clone();
    replay.push(response.clone());
    quip_test_support::rpc_fixture::verify("resync-replay", &replay);
    assert_eq!(
        replayed[0],
        json!({"type": "resync", "reason": "replay", "cursor": cursor})
    );
    assert_eq!(journal_events(&replayed), journal_events(&original));
    // The records the journal gave the first time come again, in order;
    // a replay adds the starts its previews gave.
    let durable = |records: &[Value]| -> Vec<Value> {
        session_events(records)
            .into_iter()
            .filter(|record| record.get("seq").is_some())
            .collect()
    };
    let again = durable(&replayed);
    let mut rest = again.iter();
    for record in durable(&original) {
        assert!(
            rest.any(|replayed| *replayed == record),
            "{record} comes again"
        );
    }

    let page = host
        .call(json!({"id": "page", "type": "get_events", "after": cursor, "limit": 3}))
        .await;
    let expected = journal_events(&original);
    assert_eq!(data(&page)["events"], json!(expected[..3]));
    assert_eq!(data(&page)["head"], head);
    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
}

#[tokio::test]
async fn every_cursor_the_stream_reports_rewinds_it_while_another_chat_writes() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let (_session, options) = saved_chat(&fixture, &mut client).await;
    let (mut host, ready) = fixture.rpc(options, 1024 * 1024).await;
    let head = ready["eventCursor"].as_u64().unwrap();
    // Another chat writes after the bound chat's newest event.
    let other = fixture.session(&mut client, "another chat").await;
    let written = journal(&mut client, other.id, head).await;
    assert!(!written.is_empty(), "the journal moves past the bound chat");

    // A rewind reads the bound chat's events again, with the head of the
    // whole journal, which the other chat moved.
    host.send_all(&[json!({"id": "rewind", "type": "subscribe", "after": 0, "journal": true})])
        .await;
    let mut rewound = None;
    let mut reached = false;
    while rewound.is_none() || !reached {
        let record = host.next().await;
        if record["type"] == "response" {
            rewound = Some(record);
        } else if record["type"] == "journal_event" && record["seq"] == head {
            reached = true;
        }
    }
    assert_eq!(data(&rewound.unwrap()), &json!({"cursor": 0, "head": head}));

    // The stream's cursor stops at the chat's head, as the others do, and
    // rewinds the stream there.
    let (current, _) = host
        .call_among_events(json!({"id": "current", "type": "subscribe"}))
        .await;
    assert_eq!(data(&current), &json!({"cursor": head, "head": head}));
    let (state, _) = host
        .call_among_events(json!({"id": "state", "type": "get_state"}))
        .await;
    assert_eq!(data(&state)["eventCursor"], head);
    let (ping, _) = host
        .call_among_events(json!({"id": "ping", "type": "ping"}))
        .await;
    assert_eq!(data(&ping)["eventCursor"], head);
    let (again, records) = host
        .call_among_events(json!({"id": "again", "type": "subscribe", "after": head}))
        .await;
    assert_eq!(data(&again), &json!({"cursor": head, "head": head}));
    assert_eq!(
        records,
        [json!({"type": "resync", "reason": "replay", "cursor": head})]
    );
    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
}
