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
fn rebound(response: &Value, before: &[Value], ephemeral: bool) -> SessionId {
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
    let (response, before) = host
        .call_among_events(json!({"id": "new", "type": "new_session"}))
        .await;
    let created = rebound(&response, &before, false);
    assert_ne!(created, session.id);
    assert_eq!(state(&mut host).await, (created, 0));
    let response = call(&mut host, json!({"id": "where", "type": "get_state"})).await;
    assert_eq!(data(&response)["cwd"], fixture.cwd.to_str().unwrap());

    let (response, before) = host
        .call_among_events(json!({
            "id": "back", "type": "switch_session", "sessionPath": session.id.to_string()
        }))
        .await;
    assert_eq!(rebound(&response, &before, false), session.id);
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
    host.close().await;
    daemon.stop().await;
}
