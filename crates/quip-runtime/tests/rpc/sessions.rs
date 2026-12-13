use super::reads::chat_with_history;
use super::*;

/// Starts the RPC on a saved chat.
async fn bound_to(fixture: &Fixture, session: SessionId) -> Host {
    let options = fixture.options(
        RpcSelection::Existing(session),
        PreparedSetup::default(),
        RpcTuning::default(),
    );
    fixture.rpc(options, 1024 * 1024).await.0
}

/// Checks that a command that bound another chat wrote `resync {reason:
/// "session_changed"}` and then `session_bound` before its response, and
/// returns the chat it bound.
pub(crate) fn rebound(response: &Value, before: &[Value], ephemeral: bool) -> SessionId {
    let answer = data(response);
    assert_eq!(answer["cancelled"], false, "{response}");
    let id = answer["sessionId"].as_str().unwrap();
    let resync = before
        .iter()
        .position(|record| record["type"] == "resync" && record["reason"] == "session_changed")
        .unwrap_or_else(|| panic!("no session_changed resync before {response}: {before:?}"));
    let announced = &before[resync + 1];
    assert_eq!(announced["type"], "session_bound", "{before:?}");
    assert_eq!(announced["session"]["id"], id, "{announced}");
    assert_eq!(announced["session"]["ephemeral"], ephemeral, "{announced}");
    id.parse().unwrap()
}

/// Sends one command and returns its response, past the event records
/// written before it.
async fn call(host: &mut Host, command: Value) -> Value {
    host.call_among_events(command).await.0
}

/// The bound chat's ID and message count.
async fn state(host: &mut Host) -> (SessionId, u64) {
    let response = call(host, json!({"id": random_id(), "type": "get_state"})).await;
    let state = data(&response);
    (
        state["sessionId"].as_str().unwrap().parse().unwrap(),
        state["messageCount"].as_u64().unwrap(),
    )
}

#[tokio::test]
async fn interleaved_renames_and_reads_are_answered_once_and_renames_apply_in_order() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let session = fixture.session(&mut client, "first").await;
    let mut host = bound_to(&fixture, session.id).await;

    let mut commands = Vec::new();
    let mut renames = Vec::new();
    for index in 0..20 {
        let id = random_id();
        commands.push(match index % 3 {
            0 => json!({"id": id, "type": "get_state"}),
            1 => json!({"id": id, "type": "get_messages"}),
            _ => {
                let name = format!("name {index}");
                renames.push((id.clone(), name.clone()));
                // Names are trimmed.
                json!({"id": id, "type": "set_session_name", "name": format!("  {name}\t")})
            }
        });
    }
    host.send_all(&commands).await;
    let mut answered: HashMap<String, usize> = HashMap::new();
    let mut renamed = Vec::new();
    let mut named = Vec::new();
    let mut responses = 0;
    while responses < commands.len() {
        let record = host.next().await;
        match record["type"].as_str().unwrap() {
            "response" => {
                responses += 1;
                let id = record["id"].as_str().unwrap().to_owned();
                *answered.entry(id.clone()).or_default() += 1;
                assert_eq!(record["success"], true, "{record}");
                if record["command"] == "set_session_name" {
                    assert_eq!(record["data"], json!({}));
                    assert!(record["commandId"].is_string(), "{record}");
                    assert!(record["events"]["last"].is_u64(), "{record}");
                    // Each rename is written after the record of its change.
                    let name = &renames.iter().find(|(rename, _)| *rename == id).unwrap().1;
                    assert!(named.contains(name), "{record} before its record");
                    renamed.push(id);
                }
            }
            "session_info_changed" => named.push(record["name"].as_str().unwrap().to_owned()),
            _ => {}
        }
    }
    for command in &commands {
        assert_eq!(answered[command["id"].as_str().unwrap()], 1, "{command}");
    }
    // The renames ran, and were answered, in the order they were read.
    let ids: Vec<_> = renames.iter().map(|(id, _)| id.clone()).collect();
    assert_eq!(renamed, ids);
    let expected: Vec<_> = renames.iter().map(|(_, name)| name.clone()).collect();
    assert_eq!(named, expected);
    let response = call(&mut host, json!({"id": "last", "type": "get_state"})).await;
    assert_eq!(
        data(&response)["sessionName"],
        expected.last().unwrap().as_str()
    );

    let response = call(
        &mut host,
        json!({"id": "blank", "type": "set_session_name", "name": " \n"}),
    )
    .await;
    assert_eq!(
        failure(&response, "invalid_request"),
        "Session name cannot be empty"
    );
    host.close().await;
    daemon.stop().await;
}

#[tokio::test]
async fn a_chat_archived_by_another_client_stays_readable_and_refuses_renames() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let session = fixture.session(&mut client, "kept").await;
    let mut host = bound_to(&fixture, session.id).await;

    ask(
        &mut client,
        ClientAction::Execute(Box::new(CommandRequest::new(Command::ArchiveSession {
            session_id: session.id,
            expected_revision: session.metadata_revision,
        }))),
    )
    .await;
    let archived = bounded(async {
        loop {
            let record = host.next().await;
            if record["type"] == "session_archived" {
                break record;
            }
        }
    })
    .await;
    assert!(archived["seq"].as_u64().unwrap() > 0, "{archived}");

    let response = call(&mut host, json!({"id": "state", "type": "get_state"})).await;
    let state = data(&response);
    assert_eq!(state["archived"], true);
    assert_eq!(state["sessionName"], "kept");
    let response = call(&mut host, json!({"id": "messages", "type": "get_messages"})).await;
    assert_eq!(data(&response)["messages"], json!([]));
    let response = call(
        &mut host,
        json!({"id": "rename", "type": "set_session_name", "name": "renamed"}),
    )
    .await;
    let message = failure(&response, "conflict");
    assert!(message.contains("session is archived"), "{message}");
    host.close().await;
    daemon.stop().await;
}

#[tokio::test]
async fn new_switched_forked_and_cloned_chats_are_bound_after_a_resync() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let session = chat_with_history(&fixture, &listener, &mut client).await;
    let mut host = bound_to(&fixture, session.id).await;

    let response = call(
        &mut host,
        json!({"id": "parent", "type": "new_session", "parentSession": "/elsewhere"}),
    )
    .await;
    failure(&response, "unsupported");
    let commands = quip_test_support::rpc_fixture::inputs("session-switch");
    let (response, before) = host.call_among_events(commands[0].clone()).await;
    let created = rebound(&response, &before, false);
    let mut records = before;
    records.push(response);
    assert_ne!(created, session.id);
    assert_eq!(state(&mut host).await, (created, 0));
    let response = call(&mut host, json!({"id": "where", "type": "get_state"})).await;
    assert_eq!(data(&response)["cwd"], fixture.cwd.to_str().unwrap());

    let mut back = commands[1].clone();
    back["sessionPath"] = json!(session.id);
    let (response, before) = host.call_among_events(back).await;
    assert_eq!(rebound(&response, &before, false), session.id);
    records.extend(before);
    records.push(response.clone());
    quip_test_support::rpc_fixture::verify("session-switch", &records);
    assert_eq!(data(&response)["imported"], false);
    assert_eq!(state(&mut host).await, (session.id, 2));
    // The bound chat stays bound.
    let (response, before) = host
        .call_among_events(json!({
            "id": "same", "type": "switch_session", "sessionId": session.id.to_string()
        }))
        .await;
    assert_eq!(data(&response)["sessionId"], session.id.to_string());
    assert!(
        before
            .iter()
            .all(|record| record["type"] != "session_bound"),
        "{before:?}"
    );
    let response = call(&mut host, json!({"id": "nowhere", "type": "switch_session", "sessionId": SessionId::new().to_string()}))
        .await;
    failure(&response, "not_found");
    assert_eq!(state(&mut host).await, (session.id, 2));

    let response = call(
        &mut host,
        json!({"id": "prompts", "type": "get_fork_messages"}),
    )
    .await;
    let prompt = data(&response)["messages"][0]["entryId"]
        .as_str()
        .unwrap()
        .to_owned();
    let response = call(
        &mut host,
        json!({"id": "bad", "type": "fork", "entryId": NodeId::new().to_string()}),
    )
    .await;
    assert_eq!(
        failure(&response, "invalid_request"),
        "Invalid entry ID for forking"
    );
    let (response, before) = host
        .call_among_events(json!({"id": "fork", "type": "fork", "entryId": prompt}))
        .await;
    let forked = rebound(&response, &before, false);
    assert_eq!(data(&response)["text"], "Say hello");
    assert!(forked != session.id && forked != created);
    // The fork holds what came before the prompt: nothing.
    assert_eq!(state(&mut host).await, (forked, 0));

    call(
        &mut host,
        json!({"id": "again", "type": "switch_session", "sessionPath": session.id.to_string()}),
    )
    .await;
    let (response, before) = host
        .call_among_events(json!({"id": "clone", "type": "clone"}))
        .await;
    let cloned = rebound(&response, &before, false);
    assert!(![session.id, created, forked].contains(&cloned));
    assert_eq!(state(&mut host).await, (cloned, 2));

    // Deleting archives the bound chat, which stays bound for reads.
    let (response, before) = host
        .call_among_events(json!({"id": "delete", "type": "delete_session"}))
        .await;
    assert_eq!(data(&response), &json!({}));
    assert!(response["commandId"].is_string(), "{response}");
    assert!(
        before
            .iter()
            .any(|record| record["type"] == "session_archived"),
        "{before:?}"
    );
    let response = call(&mut host, json!({"id": "deleted", "type": "get_state"})).await;
    assert_eq!(data(&response)["archived"], true);
    let ServerResult::Session(original) = ask(
        &mut client,
        ClientAction::GetSession {
            session_id: session.id,
        },
    )
    .await
    else {
        panic!("expected the chat");
    };
    assert!(!original.archived);

    // Switching to the deleted chat is refused whether it is bound or not.
    let refusal =
        format!("This chat was deleted. Restore it with quip session unarchive {cloned}.");
    let response = call(
        &mut host,
        json!({"id": "bound", "type": "switch_session", "sessionId": cloned.to_string()}),
    )
    .await;
    assert_eq!(failure(&response, "not_found"), refusal);
    assert_eq!(state(&mut host).await.0, cloned);
    call(
        &mut host,
        json!({"id": "away", "type": "switch_session", "sessionId": session.id.to_string()}),
    )
    .await;
    let response = call(
        &mut host,
        json!({"id": "unbound", "type": "switch_session", "sessionPath": cloned.to_string()}),
    )
    .await;
    assert_eq!(failure(&response, "not_found"), refusal);
    assert_eq!(state(&mut host).await.0, session.id);
    host.close().await;
    daemon.stop().await;
}

#[tokio::test]
async fn reads_sent_after_a_change_describe_the_chat_it_bound_and_what_it_changed() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let full = chat_with_history(&fixture, &listener, &mut client).await;
    let empty = fixture.session(&mut client, "empty").await;
    let mut host = bound_to(&fixture, empty.id).await;

    for (round, (target, count)) in [(full.id, 2), (empty.id, 0), (full.id, 2)]
        .into_iter()
        .enumerate()
    {
        // One write, so the reads are read while the switch runs.
        let id = |what: &str| format!("{what} {round}");
        let name = format!("round {round}");
        host.send_all(&[
            json!({"id": id("switch"), "type": "switch_session", "sessionId": target.to_string()}),
            json!({"id": id("state"), "type": "get_state"}),
            json!({"id": id("messages"), "type": "get_messages"}),
            json!({"id": id("rename"), "type": "set_session_name", "name": name}),
            json!({"id": id("named"), "type": "get_state"}),
        ])
        .await;
        let mut written = Vec::new();
        let mut responses = HashMap::new();
        while responses.len() < 5 {
            let record = host.next().await;
            if record["type"] == "session_bound" {
                assert_eq!(record["session"]["id"], target.to_string(), "{record}");
                written.push("bound".to_owned());
            } else if record["type"] == "response" {
                let id = record["id"].as_str().unwrap().to_owned();
                written.push(id.clone());
                responses.insert(id, record);
            }
        }
        let at = |what: &str| {
            written
                .iter()
                .position(|record| *record == what)
                .unwrap_or_else(|| panic!("no {what} in {written:?}"))
        };
        // The reads ran on the chat the switch bound, and were answered
        // after it.
        assert!(at("bound") < at(&id("switch")), "{written:?}");
        assert!(at(&id("switch")) < at(&id("state")), "{written:?}");
        assert!(at(&id("switch")) < at(&id("messages")), "{written:?}");
        assert!(at(&id("rename")) < at(&id("named")), "{written:?}");
        let state = data(&responses[&id("state")]);
        assert_eq!(state["sessionId"], target.to_string(), "{state}");
        assert_eq!(state["messageCount"], count, "{state}");
        let messages = data(&responses[&id("messages")])["messages"]
            .as_array()
            .unwrap();
        assert_eq!(messages.len() as u64, count);
        // The read after the rename has the new name.
        let named = data(&responses[&id("named")]);
        assert_eq!(named["sessionId"], target.to_string(), "{named}");
        assert_eq!(named["sessionName"], name.as_str(), "{named}");
    }
    host.close().await;
    daemon.stop().await;
}

#[tokio::test]
async fn switch_session_imports_a_file_once_and_binds_its_chat() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let session = chat_with_history(&fixture, &listener, &mut client).await;
    let mut host = bound_to(&fixture, session.id).await;

    // Relative paths start in the working directory, and a JSONL export
    // creates its directory.
    let response = call(
        &mut host,
        json!({"id": "jsonl", "type": "export_jsonl", "outputPath": "exports/chat.jsonl"}),
    )
    .await;
    let exported = fixture.cwd.join("exports/chat.jsonl");
    assert_eq!(data(&response)["path"], exported.to_str().unwrap());
    assert!(fs::metadata(&exported).unwrap().len() > 0);
    let response = call(&mut host, json!({"id": "html", "type": "export_html"})).await;
    let page = fixture
        .cwd
        .join(format!("quip-session-{}.html", session.id));
    assert_eq!(data(&response)["path"], page.to_str().unwrap());
    assert!(fs::read_to_string(&page).unwrap().contains("Say hello"));

    let (response, before) = host
        .call_among_events(json!({
            "id": "import", "type": "switch_session", "sessionPath": "exports/chat.jsonl"
        }))
        .await;
    let imported = rebound(&response, &before, false);
    assert_ne!(imported, session.id);
    assert_eq!(data(&response)["imported"], true);
    assert_eq!(state(&mut host).await, (imported, 2));

    call(
        &mut host,
        json!({"id": "back", "type": "switch_session", "sessionPath": session.id.to_string()}),
    )
    .await;
    // The same file again binds the chat its first import created.
    let (response, before) = host
        .call_among_events(json!({
            "id": "again", "type": "switch_session", "sessionPath": exported.to_str().unwrap()
        }))
        .await;
    assert_eq!(rebound(&response, &before, false), imported);
    assert_eq!(data(&response)["imported"], false);

    let response = call(
        &mut host,
        json!({"id": "missing", "type": "switch_session", "sessionPath": "absent.jsonl"}),
    )
    .await;
    let message = failure(&response, "invalid_request");
    assert!(message.starts_with("File not found: "), "{message}");
    assert_eq!(state(&mut host).await, (imported, 2));
    host.close().await;
    daemon.stop().await;
}

/// The environment snapshots in the state directory.
fn snapshots(fixture: &Fixture) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(fixture.paths.state.join("environments"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// A Claude Code transcript of one exchange recorded in `cwd`, named as
/// Claude Code names a session's file.
fn claude_transcript(cwd: &std::path::Path) -> (String, String) {
    let session = "5b0e8c1e-0000-4000-8000-000000000000";
    let messages = [
        json!({"role": "user", "content": "List the files."}),
        json!({"role": "assistant", "id": "msg_1", "model": "claude-test",
            "content": [{"type": "text", "text": "There are two files."}]}),
    ];
    let mut lines = String::new();
    for (index, message) in messages.iter().enumerate() {
        let line = json!({
            "type": message["role"],
            "uuid": format!("00000000-0000-4000-8000-{:012}", index + 1),
            "parentUuid": (index > 0).then(|| format!("00000000-0000-4000-8000-{index:012}")),
            "sessionId": session,
            "cwd": cwd.to_str().unwrap(),
            "timestamp": format!("2026-12-01T10:0{index}:00.000Z"),
            "message": message,
        });
        lines.push_str(&format!("{line}\n"));
    }
    (format!("{session}.jsonl"), lines)
}

#[tokio::test]
async fn switch_session_imports_a_claude_transcript_once_with_the_snapshot_of_its_chat() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let session = fixture.session(&mut client, "native").await;
    let mut host = bound_to(&fixture, session.id).await;
    let (name, transcript) = claude_transcript(&fixture.cwd);
    fs::write(fixture.cwd.join(&name), transcript).unwrap();
    let before = snapshots(&fixture);

    // A Claude Code transcript goes through the interchange importer, and
    // its chat keeps the environment captured for it.
    let (response, records) = host
        .call_among_events(json!({"id": "import", "type": "switch_session", "sessionPath": name}))
        .await;
    let imported = rebound(&response, &records, false);
    assert_ne!(imported, session.id);
    assert_eq!(data(&response)["imported"], true);
    let ServerResult::Session(chat) = ask(
        &mut client,
        ClientAction::GetSession {
            session_id: imported,
        },
    )
    .await
    else {
        panic!("expected the chat");
    };
    let environment = chat.environment.expect("an imported chat has a snapshot");
    let after = snapshots(&fixture);
    assert_eq!(after.len(), before.len() + 1, "{after:?}");
    assert!(after.contains(&format!("{environment}.json")), "{after:?}");
    let messages = call(&mut host, json!({"id": "messages", "type": "get_messages"})).await;
    let messages = data(&messages)["messages"].to_string();
    assert!(messages.contains("There are two files."), "{messages}");

    call(
        &mut host,
        json!({"id": "back", "type": "switch_session", "sessionId": session.id.to_string()}),
    )
    .await;
    // The same transcript again binds the chat its first import made, and
    // the snapshot captured for the second import is removed.
    let (response, records) = host
        .call_among_events(json!({
            "id": "again", "type": "switch_session",
            "sessionPath": fixture.cwd.join(&name).to_str().unwrap()
        }))
        .await;
    assert_eq!(rebound(&response, &records, false), imported);
    assert_eq!(data(&response)["imported"], false);
    assert_eq!(snapshots(&fixture), after);
    let ServerResult::Sessions(chats) =
        ask(&mut client, ClientAction::ListSessions { limit: 10 }).await
    else {
        panic!("expected chats");
    };
    let mut ids: Vec<_> = chats.iter().map(|chat| chat.id).collect();
    ids.sort();
    let mut expected = vec![session.id, imported];
    expected.sort();
    assert_eq!(ids, expected);
    host.close().await;
    daemon.stop().await;
}

/// Whether the daemon still holds an ephemeral chat, which it tells a
/// connection not bound to it apart from a chat it never had.
async fn held(client: &mut Client, session_id: SessionId) -> bool {
    match bounded(client.request(ClientAction::GetChatModels { session_id })).await {
        Err(RuntimeError::Remote(error)) => error.message.contains("bind the ephemeral session"),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn an_ephemeral_chat_is_renamed_but_never_forked_cloned_or_exported() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let options = fixture.options(
        RpcSelection::New { ephemeral: true },
        PreparedSetup::default(),
        RpcTuning::default(),
    );
    let (mut host, ready) = fixture.rpc(options, 1024 * 1024).await;
    let first: SessionId = ready["session"]["id"].as_str().unwrap().parse().unwrap();

    let (response, before) = host
        .call_among_events(json!({"id": "name", "type": "set_session_name", "name": "scratch"}))
        .await;
    assert_eq!(data(&response), &json!({}));
    assert!(
        before
            .iter()
            .any(|record| record["type"] == "session_info_changed" && record["name"] == "scratch"),
        "{before:?}"
    );
    for command in [
        json!({"id": "fork", "type": "fork", "entryId": NodeId::new().to_string()}),
        json!({"id": "clone", "type": "clone"}),
        json!({"id": "html", "type": "export_html"}),
        json!({"id": "jsonl", "type": "export_jsonl", "outputPath": "chat.jsonl"}),
    ] {
        let response = call(&mut host, command).await;
        failure(&response, "unsupported");
    }
    assert!(fs::read_dir(&fixture.cwd).unwrap().next().is_none());

    // A deleted ephemeral chat stays bound, and switching to it is refused
    // as the daemon refuses its holder, without the restore hint.
    let response = call(&mut host, json!({"id": "delete", "type": "delete_session"})).await;
    data(&response);
    let response = call(
        &mut host,
        json!({"id": "same", "type": "switch_session", "sessionId": first.to_string()}),
    )
    .await;
    assert_eq!(failure(&response, "not_found"), "This chat was deleted.");
    assert_eq!(state(&mut host).await.0, first);

    // A new chat is ephemeral too, and the last one ends with its
    // connections.
    let (response, before) = host
        .call_among_events(json!({"id": "new", "type": "new_session"}))
        .await;
    let second = rebound(&response, &before, true);

    assert_ne!(second, first);
    assert!(held(&mut client, second).await);
    bounded(async {
        while held(&mut client, first).await {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert_eq!(state(&mut host).await, (second, 0));
    host.close().await;
    daemon.stop().await;
}

#[tokio::test]
async fn model_commands_change_the_chat_with_the_revision_rule() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let session = fixture.session(&mut client, "models").await;
    let mut host = bound_to(&fixture, session.id).await;

    let response = call(&mut host, json!({"id": "state", "type": "get_state"})).await;
    let provider = data(&response)["model"]["provider"]
        .as_str()
        .unwrap()
        .to_owned();
    let response = call(
        &mut host,
        json!({"id": "set", "type": "set_model", "provider": provider, "modelId": "fixture-qwen"}),
    )
    .await;
    assert_eq!(data(&response)["id"], "fixture-qwen");
    let response = call(
        &mut host,
        json!({"id": "unknown", "type": "set_model", "provider": "nowhere", "modelId": "x"}),
    )
    .await;
    assert_eq!(
        failure(&response, "not_found"),
        "Model not found: nowhere/x"
    );
    // The daemon routes one model, so there is no other to cycle to.
    let response = call(&mut host, json!({"id": "cycle", "type": "cycle_model"})).await;
    assert_eq!(response["data"], Value::Null, "{response}");

    let response = call(
        &mut host,
        json!({"id": "levels", "type": "get_available_thinking_levels"}),
    )
    .await;
    let levels: Vec<String> = data(&response)["levels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|level| level.as_str().unwrap().to_owned())
        .collect();
    let response = call(
        &mut host,
        json!({"id": "bad", "type": "set_thinking_level", "level": "telepathy"}),
    )
    .await;
    assert!(
        failure(&response, "invalid_request").starts_with("Invalid thinking level \"telepathy\""),
        "{response}"
    );
    // The strongest level is clamped to the strongest the model offers.
    let response = call(
        &mut host,
        json!({"id": "max", "type": "set_thinking_level", "level": "max"}),
    )
    .await;
    let strongest = levels.last().unwrap();
    assert_eq!(data(&response)["level"], strongest.as_str());
    let response = call(&mut host, json!({"id": "now", "type": "get_state"})).await;
    assert_eq!(data(&response)["thinkingLevel"], strongest.as_str());
    let response = call(
        &mut host,
        json!({"id": "next", "type": "cycle_thinking_level"}),
    )
    .await;
    if levels.iter().any(|level| level != "off") {
        // After the strongest comes the weakest.
        assert_eq!(data(&response)["level"], levels[0].as_str());
    } else {
        assert_eq!(response["data"], Value::Null, "{response}");
    }

    let response = call(
        &mut host,
        json!({"id": "auto", "type": "set_context_tokens", "tokens": null}),
    )
    .await;
    assert!(data(&response)["contextTokens"].as_u64().unwrap() > 0);
    let response = call(
        &mut host,
        json!({"id": "tiny", "type": "set_context_tokens", "tokens": 7}),
    )
    .await;
    assert!(
        failure(&response, "invalid_request").contains("context size 7 is unavailable"),
        "{response}"
    );
    let response = call(
        &mut host,
        json!({"id": "none", "type": "set_context_tokens"}),
    )
    .await;
    failure(&response, "invalid_request");

    // With expectedRevision a change is compare-and-set.
    let response = call(&mut host, json!({"id": "revisions", "type": "get_state"})).await;
    let models = data(&response)["modelRevision"].as_u64().unwrap();
    let chat = data(&response)["sessionRevision"].as_u64().unwrap();
    assert!(models > 0, "{response}");
    let response = call(&mut host, json!({
            "id": "stale", "type": "set_thinking_level", "level": "off", "expectedRevision": models - 1
        }))
        .await;
    failure(&response, "conflict");
    let response = call(
        &mut host,
        json!({
            "id": "fresh", "type": "set_thinking_level", "level": "off", "expectedRevision": models
        }),
    )
    .await;
    // "off" applies as the weakest level the model offers.
    assert_eq!(data(&response)["level"], levels[0].as_str());
    let response = call(&mut host, json!({
            "id": "stale name", "type": "set_session_name", "name": "a", "expectedRevision": chat + 1
        }))
        .await;
    failure(&response, "conflict");
    let response = call(
        &mut host,
        json!({
            "id": "fresh name", "type": "set_session_name", "name": "a", "expectedRevision": chat
        }),
    )
    .await;
    data(&response);
    host.close().await;
    daemon.stop().await;
}
