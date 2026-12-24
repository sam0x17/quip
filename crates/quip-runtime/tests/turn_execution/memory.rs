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
async fn large_memory_has_a_small_preview_and_a_searchable_editable_tail() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    store_note(&mut client, &listener, &session).await;
    let saved = fixture
        .paths
        .state
        .join("memory")
        .join(session.id.to_string())
        .join("MEMORY.md");
    // Seed a long document without putting its contents into the transcript.
    let index = "## Index\n- Archive location\n";
    let prefix = format!("{index}{}End\n", "- Search notes.\n".repeat(254));
    assert_eq!(prefix.len(), 4096);
    let body = "- Use the local feed for live reads.\n".repeat(2048);
    let notes = format!("{prefix}{body}- Archive location is cedar.\n");
    fs::write(&saved, &notes).unwrap();

    let run = settings::turn(
        &mut client,
        &session,
        "Find and correct the archive location.",
    )
    .await;
    let (mut stream, first) = wire(&listener).await;
    let path = working_path(&first);
    let preview = suffix(&first);
    assert!(preview.contains(prefix.trim_end()));
    assert!(preview.contains("More notes in MEMORY.md"));
    assert!(!preview.contains("local feed"));
    assert!(!first["messages"].to_string().contains("cedar"));
    reply(
        &mut stream,
        &tool(
            "search-tail",
            "grep",
            json!({"path":path, "pattern":"Archive location is"}),
        ),
    )
    .await;
    let (mut stream, found) = wire(&listener).await;
    assert!(
        found["messages"]
            .to_string()
            .contains("Archive location is cedar")
    );
    reply(
        &mut stream,
        &tool(
            "edit-tail",
            "edit",
            json!({"path":path,"edits":[{"oldText":"cedar","newText":"birch"}]}),
        ),
    )
    .await;
    let (mut stream, after) = wire(&listener).await;
    assert!(!suffix(&after).contains("birch"));
    finish(&mut client, &run, &mut stream).await;
    assert_eq!(
        fs::read_to_string(saved).unwrap(),
        notes.replace("cedar", "birch")
    );
    daemon.stop().await;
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
        (2, Role::User, "Keep the live reader separate."),
        (3, Role::Assistant, "Live reader: willow-stream."),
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
    assert!(prompt.contains("oldest first"));
    assert!(prompt.contains("next_after") && prompt.contains("MEMORY.md"));
    assert!(agents::list(client, session.id).await.is_empty());
    (session, prompt)
}

#[tokio::test]
async fn migration_resumes_the_overview_after_missing_and_stale_cursors() {
    Box::pin(exercise_review_pages()).await;
}

async fn exercise_review_pages() {
    // Inspect each new tool result in isolation. Earlier pages remain in
    // the prompt and must not satisfy assertions about the current page.
    async fn page(
        listener: &TcpListener,
        stream: &mut TcpStream,
        call: &str,
        args: Value,
    ) -> Value {
        reply(stream, &tool(call, "read_history", args)).await;
        let (next, body) = Box::pin(wire(listener)).await;
        *stream = next;
        let result = child_permissions::last_result(&body);
        result
            .lines()
            .find_map(|line| serde_json::from_str::<Value>(line).ok())
            .unwrap_or_else(|| panic!("expected a history page for {call}, got {result}"))
    }

    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let (parent, prompt) = legacy_chat(&fixture, &mut client).await;
    // Split inside a UTF-8 character. Even at the approved head, a
    // delivered prefix alone must never count as a completed walk.
    let long = format!("{}雪 changed the rule.", "a".repeat(11_999));
    for (revision, role) in [(4, Role::User), (5, Role::Assistant)] {
        command(
            ask(
                &mut client,
                ClientAction::Execute(Box::new(CommandRequest::new(Command::AppendNode {
                    session_id: parent.id,
                    branch_id: parent.active_branch,
                    expected_revision: revision,
                    id: NodeId::new(),
                    payload: NodePayload::Message(Message::text(role, &long)),
                    lease: None,
                    consume_mail: None,
                }))),
            )
            .await,
        );
    }
    let ServerResult::MemoryMigrationDecided {
        agent_id: Some(child),
    } = ask(
        &mut client,
        ClientAction::DecideMemoryMigration {
            session_id: parent.id,
            prompt,
            run: true,
        },
    )
    .await
    else {
        panic!("expected an approved reviewer");
    };
    let (mut stream, _) = wire(&listener).await;
    let first = page(&listener, &mut stream, "oldest", json!({"limit":1})).await;
    assert_eq!(first["messages"].as_array().unwrap().len(), 1);
    assert_eq!(
        first["messages"][0]["text"],
        "Remember the historical reader."
    );
    let cursor = first["next_after"].as_str().unwrap();

    // Searches still show the newest match first and do not advance the overview.
    let found = page(&listener, &mut stream, "find", json!({"keyword":"reader"})).await;
    let newest = found["messages"][0]["id"].as_str().unwrap();
    assert_eq!(found["messages"][0]["text"], "Live reader: willow-stream.");
    let second = page(&listener, &mut stream, "resume", json!({"limit":1})).await;
    assert_eq!(
        second["messages"][0]["text"],
        "Previously verified: cedar-stream."
    );
    assert_ne!(second["next_after"].as_str().unwrap(), cursor);

    let lookup = page(&listener, &mut stream, "lookup", json!({"id":newest})).await;
    assert_eq!(lookup["messages"][0]["id"], newest);
    // A reviewer may remember only its first cursor after compaction.
    let stale = json!({"after":cursor,"limit":1});
    let third = page(&listener, &mut stream, "stale", stale.clone()).await;
    assert_eq!(
        third["messages"][0]["text"],
        "Keep the live reader separate."
    );
    let fourth = page(&listener, &mut stream, "repeat", stale).await;
    assert_eq!(fourth["messages"][0]["id"], newest);
    for role in ["user", "assistant"] {
        let first = page(&listener, &mut stream, &format!("{role}-first"), json!({})).await;
        let part = &first["messages"][0];
        assert_eq!(part["role"], role);
        assert_eq!(part["continues_automatically"], true);
        assert!(first["next_after"].is_string());
        let last = page(
            &listener,
            &mut stream,
            &format!("{role}-last"),
            json!({"limit":1}),
        )
        .await;
        let tail = &last["messages"][0];
        assert_eq!(tail["id"], part["id"]);
        assert_eq!(tail["offset"], part["next_offset"]);
        assert_eq!(
            format!(
                "{}{}",
                part["text"].as_str().unwrap(),
                tail["text"].as_str().unwrap()
            ),
            long
        );
        assert_eq!(last["next_after"].is_null(), role == "assistant");
    }
    let done = page(&listener, &mut stream, "done", json!({})).await;
    assert_eq!(done["messages"], json!([]));
    assert_eq!(done.get("next_after"), Some(&Value::Null));
    agents::say(&mut stream, "Reviewed the branch.").await;
    agents::child_at(&mut client, child, AgentState::Complete).await;
    daemon.stop().await;
}

#[tokio::test]
async fn migration_is_passive_skip_persists_and_run_binds_only_the_approved_child() {
    Box::pin(exercise_migration()).await;
}

async fn exercise_migration() {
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
    let decision = fixture
        .paths
        .state
        .join("memory")
        .join(parent.id.to_string())
        .join("migration.json");
    let approval = fs::read(&decision).unwrap();
    let (mut stream, first) = Box::pin(wire(&listener)).await;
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
                Some("read" | "read_history" | "write" | "edit" | "grep" | "finish_memory_review")
            ),
            "{tool}"
        );
    }
    assert!(
        first["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["function"]["name"] == "finish_memory_review")
    );
    assert!(prompt.contains("finish_memory_review"));
    let submit = |id| {
        tool(
            id,
            "finish_memory_review",
            json!({"summary": "Historical queries use cedar-stream. Keep live requests on willow-stream."}),
        )
    };
    reply(&mut stream, &submit("too-early")).await;
    let (mut stream, early) = Box::pin(wire(&listener)).await;
    assert!(child_permissions::last_result(&early).contains("Continue the approved history"));
    // Seeing the end of the scan in the journal is insufficient when
    // this same response predicted a summary before reading that page.
    let mixed = delta(
        json!({"tool_calls":[
            {"index":0,"id":"history","type":"function","function":{"name":"read_history","arguments":"{}"}},
            {"index":1,"id":"guess","type":"function","function":{"name":"finish_memory_review","arguments":json!({"summary":"Unseen final page."}).to_string()}}
        ]}),
        json!("tool_calls"),
    ) + "data: [DONE]\n\n";
    reply(&mut stream, &mixed).await;
    let (mut stream, body) = Box::pin(wire(&listener)).await;
    assert!(body["messages"].to_string().contains("cedar-stream"));
    assert!(child_permissions::last_result(&body).contains("on its own"));
    reply(
        &mut stream,
        &tool(
            "not-allowed",
            "write",
            json!({"path":"other.md","content":"must not write"}),
        ),
    )
    .await;
    let (mut stream, _) = Box::pin(wire(&listener)).await;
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
    let (mut stream, _) = Box::pin(wire(&listener)).await;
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
    // Parent messages arriving during review stay outside the checkpoint.
    let before = history(&mut client, parent.active_branch).await;
    assert_eq!(before.len(), 4);
    let later = NodeId::new();
    command(
        ask(
            &mut client,
            ClientAction::Execute(Box::new(CommandRequest::new(Command::AppendNode {
                session_id: parent.id,
                branch_id: parent.active_branch,
                expected_revision: 4,
                id: later,
                payload: NodePayload::Message(Message::text(
                    Role::User,
                    "New instruction during the review.",
                )),
                lease: None,
                consume_mail: None,
            }))),
        )
        .await,
    );
    reply(&mut stream, &submit("handoff")).await;
    let (mut stream, accepted) = Box::pin(wire(&listener)).await;
    assert!(child_permissions::last_result(&accepted).contains("Draft accepted"));
    reply(&mut stream, &submit("again")).await;
    let (mut stream, duplicate) = Box::pin(wire(&listener)).await;
    assert!(child_permissions::last_result(&duplicate).contains("already accepted"));
    assert_eq!(history(&mut client, parent.active_branch).await.len(), 5);
    agents::say(&mut stream, "Reviewed the branch.").await;
    agents::child_at(&mut client, child, AgentState::Complete).await;
    let nodes = bounded(async {
        loop {
            let nodes = history(&mut client, parent.active_branch).await;
            if nodes.len() > 5 {
                break nodes;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert_eq!(nodes.len(), 6);
    assert_eq!(&nodes[..4], before);
    let NodePayload::Compaction {
        summary,
        first_kept: Some(kept),
        source_revision,
        ..
    } = &nodes[5].payload
    else {
        panic!("expected the review checkpoint")
    };
    assert!(summary.contains("Historical queries use cedar-stream."));
    assert_eq!(*source_revision, 5);
    assert!(nodes[..5].iter().any(|node| node.id == *kept));
    assert_eq!(nodes[4].id, later);
    no_offer(&mut client, parent.id).await;
    drop(client);
    daemon.stop().await;
    // Recreate the crash window after SQLite commits the new checkpoint
    // and before the separate migration decision is marked applied.
    fs::write(&decision, approval).unwrap();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    bounded(async {
        loop {
            let marker: Value = serde_json::from_slice(&fs::read(&decision).unwrap()).unwrap();
            if marker["status"] == "applied" {
                assert_eq!(marker["checkpoint"], nodes[5].id.to_string());
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert_eq!(history(&mut client, parent.active_branch).await, nodes);
    no_offer(&mut client, parent.id).await;

    // The first ordinary parent turn should see all three sources together.
    let run = Box::pin(settings::turn(&mut client, &parent, "Continue the work.")).await;
    let (mut stream, next) = Box::pin(wire(&listener)).await;
    let sent = next["messages"].to_string();
    assert!(sent.contains("Historical queries use cedar-stream."));
    assert!(sent.contains("New instruction during the review."));
    assert!(suffix(&next).contains("Historical reader is cedar-stream."));
    assert!(!next["tools"].to_string().contains("finish_memory_review"));
    Box::pin(finish(&mut client, &run, &mut stream)).await;
    daemon.stop().await;
}

#[tokio::test]
async fn reviewer_resumes_after_actual_compaction_even_when_the_summary_forgets_the_cursor() {
    Box::pin(review_across_compaction()).await;
}

async fn review_across_compaction() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let (parent, prompt) = legacy_chat(&fixture, &mut client).await;
    // Fill more than the 65,536 token reviewer window. The child alone
    // compacts. Its summarizer deliberately omits all progress information.
    for index in 0..80 {
        let text = format!("Entry {index}. {}", "history ".repeat(115));
        command(
            ask(
                &mut client,
                ClientAction::Execute(Box::new(CommandRequest::new(Command::AppendNode {
                    session_id: parent.id,
                    branch_id: parent.active_branch,
                    expected_revision: 4 + index,
                    id: NodeId::new(),
                    payload: NodePayload::Message(Message::text(
                        if index % 2 == 0 {
                            Role::User
                        } else {
                            Role::Assistant
                        },
                        text,
                    )),
                    lease: None,
                    consume_mail: None,
                }))),
            )
            .await,
        );
    }
    let ServerResult::MemoryMigrationDecided {
        agent_id: Some(child),
    } = ask(
        &mut client,
        ClientAction::DecideMemoryMigration {
            session_id: parent.id,
            prompt,
            run: true,
        },
    )
    .await
    else {
        panic!("expected approved reviewer")
    };
    let (mut stream, _) = Box::pin(wire(&listener)).await;
    let reviewer = Box::pin(agents::active_run(&mut client, child)).await;
    let mut summaries = 0;
    for page in 0..9 {
        reply(
            &mut stream,
            &tool(&format!("page-{page}"), "read_history", json!({"limit":10})),
        )
        .await;
        loop {
            let (next, body) = Box::pin(wire(&listener)).await;
            stream = next;
            if body["messages"][0]["content"]
                .as_str()
                .is_some_and(|text| text.starts_with(quip_agent::compaction::SUMMARY_SYSTEM))
            {
                summaries += 1;
                assert!(summaries < 24, "reviewer failed to make progress");
                agents::say(&mut stream, "Read the remaining history.").await;
                continue;
            }
            // The latest result itself may have been folded into a
            // checkpoint. The next live hint is based on journal receipts.
            let expected = format!(
                "Parent history fetched in {} pages ({} messages)",
                page + 1,
                ((page + 1) * 10).min(84)
            );
            assert!(suffix(&body).contains(&expected), "missing {expected}");
            break;
        }
    }
    assert!(summaries > 0);
    agents::say(&mut stream, "Stopped before submitting my handoff.").await;
    agents::child_at(&mut client, child, AgentState::Complete).await;
    // A result sentence cannot stand in for an approved checkpoint tool.
    let resources = bounded(async {
        loop {
            if let ServerResult::SessionResources(resources) = ask(
                &mut client,
                ClientAction::GetSessionResources {
                    session_id: parent.id,
                },
            )
            .await
                && resources.memory_migration.is_some()
            {
                break resources;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(
        resources
            .memory_migration
            .unwrap()
            .contains("finish_memory_review")
    );
    let saved = history(&mut client, parent.active_branch).await;
    assert_eq!(saved.len(), 84, "{:?}", saved.last().unwrap().payload);
    // The reviewer may no longer see every page in its context. Check the
    // actual IDs in the saved responses, in delivery order across compactions.
    let mut reviewed = Vec::new();
    for node in Box::pin(history(&mut client, reviewer.branch_id)).await {
        if let NodePayload::Message(message) = node.payload
            && message.role == Role::Tool
        {
            let [ContentBlock::Text { text, .. }] = message.content.as_slice() else {
                panic!("expected a history page");
            };
            let page: Value = serde_json::from_str(text).unwrap();
            for row in page["messages"].as_array().unwrap() {
                reviewed.push(row["id"].clone());
            }
        }
    }
    assert_eq!(
        reviewed,
        saved.iter().map(|node| json!(node.id)).collect::<Vec<_>>()
    );
    assert!(
        !saved
            .iter()
            .any(|node| matches!(node.payload, NodePayload::Compaction { .. }))
    );
    daemon.stop().await;
}

#[tokio::test]
async fn cancelling_an_approved_reviewer_keeps_the_parent_idle_and_allows_a_retry() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let (parent, prompt) = legacy_chat(&fixture, &mut client).await;
    let ServerResult::MemoryMigrationDecided {
        agent_id: Some(child),
    } = ask(
        &mut client,
        ClientAction::DecideMemoryMigration {
            session_id: parent.id,
            prompt: prompt.clone(),
            run: true,
        },
    )
    .await
    else {
        panic!("expected an approved reviewer")
    };
    let (stream, _) = Box::pin(wire(&listener)).await;
    let record = agents::child_at(&mut client, child, AgentState::Running).await;
    ask(
        &mut client,
        ClientAction::AgentCommand(Box::new(AgentControlRequest {
            id: CommandId::new(),
            session_id: parent.id,
            command: AgentUserCommand::Cancel {
                agent_id: child,
                expected_revision: record.revision,
            },
        })),
    )
    .await;
    drop(stream);
    agents::child_at(&mut client, child, AgentState::Cancelled).await;
    let ServerResult::SessionResources(resources) = ask(
        &mut client,
        ClientAction::GetSessionResources {
            session_id: parent.id,
        },
    )
    .await
    else {
        panic!()
    };
    assert_eq!(resources.memory_migration, Some(prompt));
    assert!(
        timeout(Duration::from_millis(250), listener.accept())
            .await
            .is_err()
    );
    assert_eq!(history(&mut client, parent.active_branch).await.len(), 4);
    daemon.stop().await;
}
