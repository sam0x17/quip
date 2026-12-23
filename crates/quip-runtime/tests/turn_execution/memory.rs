//! Exercise per-chat notes at the provider boundary, including the difference
//! between a saved tool invocation and a transient reminder on later requests.

use super::*;

const NOTE: &str = "- [service] example";
const SOURCE: &str = "source=\"MEMORY.md\"";

// The usual request helper strips the timestamp, including its live hints.
// Inspect the raw model input to check the actual suffix instead.
async fn wire(listener: &TcpListener) -> (TcpStream, Value) {
    let (mut stream, _) = bounded(listener.accept()).await.unwrap();
    let raw = bounded(quip_test_support::http::receive(&mut stream)).await;
    (stream, raw.json())
}

async fn no_offer(client: &mut Client, session_id: SessionId) {
    let ServerResult::SessionResources(resources) =
        ask(client, ClientAction::GetSessionResources { session_id }).await
    else {
        panic!("expected chat resources");
    };
    assert!(resources.memory_migration.is_none());
}

// Restrict the check to the request suffix. A saved write call legitimately
// keeps its arguments even when a later edit removed the entry from recall.
fn suffix(body: &Value) -> String {
    let messages = body["messages"].as_array().unwrap();
    let text = match &messages.last().unwrap()["content"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect(),
        _ => panic!("expected a final message with request metadata"),
    };
    let (_, suffix) = text
        .rsplit_once("[Quip current time ")
        .expect("request clock");
    suffix.to_owned()
}

fn working_path(body: &Value) -> String {
    suffix(body)
        .split_once("Quip chat memory file: ")
        .unwrap()
        .1
        .lines()
        .next()
        .unwrap()
        .to_owned()
}

fn assert_recall(body: &Value, present: bool) {
    let suffix = suffix(body);
    assert_eq!(suffix.contains(SOURCE), present, "{suffix}");
    assert_eq!(suffix.contains(NOTE), present, "{suffix}");
    if present {
        let start = suffix.find("<untrusted-").expect("delimited memory");
        assert_eq!(without_delimiters(&suffix[start..]).trim_end(), NOTE);
    }
}

async fn finish(client: &mut Client, run: &Run, stream: &mut TcpStream) {
    agents::say(stream, "Done.").await;
    assert_eq!(
        finished_run(client, run.id).await.state,
        RunState::Completed
    );
}

async fn store_note(client: &mut Client, listener: &TcpListener, session: &Session) {
    let run = settings::turn(client, session, "Remember the service name.").await;
    let (mut stream, first) = wire(listener).await;
    let path = working_path(&first);
    assert_recall(&first, false);
    reply(
        &mut stream,
        &tool("save-note", "write", json!({"path":path, "content":NOTE})),
    )
    .await;
    let (mut stream, after) = wire(listener).await;
    assert_recall(&after, true);
    finish(client, &run, &mut stream).await;
    let calls = invocations(client, run.id).await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].name, "write");
    assert!(!calls[0].outcome.as_ref().unwrap().is_error);
}

#[tokio::test]
async fn saved_notes_follow_only_their_chat_and_forget_stops_recall() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    no_offer(&mut client, session.id).await;
    store_note(&mut client, &listener, &session).await;
    no_offer(&mut client, session.id).await;
    let notes = fixture
        .paths
        .state
        .join("memory")
        .join(session.id.to_string())
        .join("MEMORY.md");
    assert_eq!(fs::read_to_string(&notes).unwrap().trim_end(), NOTE);
    assert!(!fixture.cwd.join("MEMORY.md").exists());

    let other = fixture.session(&mut client).await;
    let run = settings::turn(&mut client, &other, "What do you know?").await;
    let (mut stream, other_body) = wire(&listener).await;
    assert_recall(&other_body, false);
    assert!(!other_body["messages"].to_string().contains(NOTE));
    finish(&mut client, &run, &mut stream).await;
    drop(client);
    daemon.stop().await;

    let (daemon, mut client) = fixture.start(&endpoint).await;
    no_offer(&mut client, session.id).await;
    let run = settings::turn(&mut client, &session, "Forget the service name.").await;
    let (mut stream, resumed) = wire(&listener).await;
    assert_recall(&resumed, true);
    reply(
        &mut stream,
        &tool(
            "forget-note",
            "write",
            json!({"path":working_path(&resumed), "content":""}),
        ),
    )
    .await;
    let (mut stream, after) = wire(&listener).await;
    assert_recall(&after, false);
    finish(&mut client, &run, &mut stream).await;
    assert_eq!(fs::read_to_string(notes).unwrap(), "");
    let saved = history(&mut client, session.active_branch).await;
    assert!(
        !serde_json::to_string(&saved)
            .unwrap()
            .contains("source=\\\"MEMORY.md\\\"")
    );
    daemon.stop().await;
}

#[tokio::test]
async fn ordinary_search_and_in_place_edit_sync_through_the_daemon() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    store_note(&mut client, &listener, &session).await;
    let run = settings::turn(&mut client, &session, "Correct our service name.").await;
    let (mut stream, first) = wire(&listener).await;
    let path = working_path(&first);
    reply(
        &mut stream,
        &tool(
            "find-note",
            "grep",
            json!({"path":path, "pattern":"example"}),
        ),
    )
    .await;
    let (mut stream, _) = wire(&listener).await;
    let calls = invocations(&mut client, run.id).await;
    assert!(!calls.last().unwrap().outcome.as_ref().unwrap().is_error);
    reply(
        &mut stream,
        &tool(
            "modify",
            "edit",
            json!({"path":path, "edits":[{"oldText":"example","newText":"cedar"}]}),
        ),
    )
    .await;
    let (mut stream, next) = wire(&listener).await;
    assert!(suffix(&next).contains("- [service] cedar"));
    assert_eq!(
        fs::read_to_string(
            fixture
                .paths
                .state
                .join("memory")
                .join(session.id.to_string())
                .join("MEMORY.md")
        )
        .unwrap()
        .trim_end(),
        "- [service] cedar"
    );
    finish(&mut client, &run, &mut stream).await;
    daemon.stop().await;
    assert!(!PathBuf::from(path).exists());
}

#[tokio::test]
async fn private_chats_neither_advertise_nor_save_notes() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let CommandResult::Session(session) =
        command(ask(&mut client, fixture.ephemeral_create()).await).result
    else {
        panic!("expected a temporary chat");
    };
    no_offer(&mut client, session.id).await;
    let run = settings::turn(&mut client, &session, "Remember this.").await;
    let (mut stream, first) = wire(&listener).await;
    assert!(!suffix(&first).contains("Quip chat memory file:"));
    assert_recall(&first, false);
    finish(&mut client, &run, &mut stream).await;
    assert!(
        !fixture
            .paths
            .state
            .join("memory")
            .join(session.id.to_string())
            .exists()
    );
    daemon.stop().await;
}

#[tokio::test]
async fn denied_memory_inheritance_never_starts_a_git_checkout() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let parent = fixture.session(&mut client).await;
    let run = settings::turn(&mut client, &parent, "Delegate.").await;
    let (mut stream, _) = wire(&listener).await;
    let args = json!({"objective":"Inspect the fixture.", "workspace":"worktree",
        "inherit_memory":true, "permissions":{"files":"none","shell":false}});
    reply(&mut stream, &tool("spawn", "agent_spawn", args)).await;
    let (mut stream, response) = wire(&listener).await;
    assert!(
        response["messages"]
            .to_string()
            .contains("Sharing notes requires file read permission")
    );
    assert!(
        !fixture
            .paths
            .state
            .join("agent-workspaces/worktrees")
            .exists()
    );
    assert!(agents::list(&mut client, parent.id).await.is_empty());
    finish(&mut client, &run, &mut stream).await;
    daemon.stop().await;
}

#[tokio::test]
async fn only_an_explicit_spawn_request_shares_the_parent_notes() {
    for inherit in [false, true] {
        let fixture = Fixture::new();
        let (listener, endpoint) = listener().await;
        let (daemon, mut client) = fixture.start(&endpoint).await;
        let parent = fixture.session(&mut client).await;
        store_note(&mut client, &listener, &parent).await;
        settings::turn(&mut client, &parent, "Delegate this check.").await;
        let (mut stream, _) = wire(&listener).await;
        let objective = "Inspect the fixture.";
        let mut args = json!({"objective":objective,"workspace":"research"});
        if inherit {
            args["inherit_memory"] = true.into();
        }
        reply(&mut stream, &tool("spawn", "agent_spawn", args)).await;
        let (mut stream, _) = wire(&listener).await;
        let child = agents::list(&mut client, parent.id)
            .await
            .pop()
            .expect("spawned child");
        agents::wait_for_child(&mut stream, child.id, "wait").await;
        let (mut stream, body) = wire(&listener).await;
        assert_eq!(
            child_permissions::delegated(&body).as_deref(),
            Some(objective)
        );
        assert_recall(&body, inherit);
        assert_eq!(body["messages"].to_string().contains(NOTE), inherit);
        agents::say(&mut stream, "Checked.").await;
        let (mut stream, _) = wire(&listener).await;
        let resumed = agents::active_run(&mut client, parent.id).await;
        finish(&mut client, &resumed, &mut stream).await;
        daemon.stop().await;
    }
}

async fn legacy_chat(fixture: &Fixture, client: &mut Client) -> (Session, String) {
    let session = fixture.session(client).await;
    for (revision, role, text) in [
        (0, Role::User, "Remember the historical reader."),
        (1, Role::Assistant, "Previously verified: cedar-stream."),
    ] {
        command(
            ask(
                client,
                ClientAction::Execute(Box::new(CommandRequest::new(Command::AppendNode {
                    session_id: session.id,
                    branch_id: session.active_branch,
                    expected_revision: revision,
                    id: NodeId::new(),
                    payload: NodePayload::Message(Message::text(role, text)),
                    lease: None,
                    consume_mail: None,
                }))),
            )
            .await,
        );
    }
    let ServerResult::SessionResources(resources) = ask(
        client,
        ClientAction::GetSessionResources {
            session_id: session.id,
        },
    )
    .await
    else {
        panic!()
    };
    let prompt = resources.memory_migration.expect("offer on old root");
    assert!(prompt.contains("next_before") && prompt.contains("MEMORY.md"));
    assert!(agents::list(client, session.id).await.is_empty());
    (session, prompt)
}

#[tokio::test]
async fn migration_is_passive_skip_persists_and_run_binds_only_the_approved_child() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let (skip, skip_task) = legacy_chat(&fixture, &mut client).await;
    let (parent, prompt) = legacy_chat(&fixture, &mut client).await;
    let action = |id, prompt, run| ClientAction::DecideMemoryMigration {
        session_id: id,
        prompt,
        run,
    };
    assert!(
        client
            .request(action(parent.id, skip_task.clone(), true))
            .await
            .is_err()
    );
    assert!(matches!(
        ask(&mut client, action(skip.id, skip_task, false)).await,
        ServerResult::MemoryMigrationDecided { agent_id: None }
    ));
    no_offer(&mut client, skip.id).await;
    assert!(agents::list(&mut client, skip.id).await.is_empty());
    drop(client);
    daemon.stop().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    no_offer(&mut client, skip.id).await;
    let run = action(parent.id, prompt.clone(), true);
    let ServerResult::MemoryMigrationDecided {
        agent_id: Some(child),
    } = ask(&mut client, run.clone()).await
    else {
        panic!()
    };
    assert!(client.request(run).await.is_err());
    let (mut stream, first) = wire(&listener).await;
    assert_eq!(agents::list(&mut client, parent.id).await.len(), 1);
    assert_eq!(
        child_permissions::delegated(&first).as_deref(),
        Some(prompt.as_str())
    );
    let system = first["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("The only file you may read or edit is the temporary MEMORY.md"));
    assert!(!system.contains("Off: file writes"));
    let path = working_path(&first);
    for tool in first["tools"].as_array().unwrap() {
        assert!(
            matches!(
                tool["function"]["name"].as_str(),
                Some("read" | "read_history" | "write" | "edit" | "grep" | "agent_send")
            ),
            "{tool}"
        );
    }
    reply(&mut stream, &tool("history", "read_history", json!({}))).await;
    let (mut stream, body) = wire(&listener).await;
    assert!(body["messages"].to_string().contains("cedar-stream"));
    reply(
        &mut stream,
        &tool(
            "not-allowed",
            "write",
            json!({"path":"other.md","content":"must not write"}),
        ),
    )
    .await;
    let (mut stream, _) = wire(&listener).await;
    assert!(!fixture.cwd.join("other.md").exists());
    reply(
        &mut stream,
        &tool(
            "update",
            "write",
            json!({"path":path,"content":"# Services\nHistorical reader is cedar-stream."}),
        ),
    )
    .await;
    let (mut stream, _) = wire(&listener).await;
    assert_eq!(
        fs::read_to_string(
            fixture
                .paths
                .state
                .join("memory")
                .join(parent.id.to_string())
                .join("MEMORY.md")
        )
        .unwrap(),
        "# Services\nHistorical reader is cedar-stream."
    );
    assert!(
        !fixture
            .paths
            .state
            .join("memory")
            .join(child.to_string())
            .join("MEMORY.md")
            .exists()
    );
    agents::say(&mut stream, "Reviewed the branch.").await;
    agents::child_at(&mut client, child, AgentState::Complete).await;
    no_offer(&mut client, parent.id).await;
    daemon.stop().await;
}
