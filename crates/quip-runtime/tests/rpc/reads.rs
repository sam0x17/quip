use super::*;
use base64::Engine as _;

const ANSWER: &str = "Hello from the fixture.";
const STORED: &str = "stored text for read_blob";

/// A saved chat with one finished turn, a project prompt template and a
/// user one.
pub(crate) async fn chat_with_history(
    fixture: &Fixture,
    listener: &TcpListener,
    client: &mut Client,
) -> Session {
    let project = fixture.cwd.join(".quip/prompts");
    let user = fixture.paths.config.join("prompts");
    for directory in [&project, &user] {
        fs::create_dir_all(directory).unwrap();
    }
    fs::write(
        project.join("review.md"),
        "---\ndescription: Review the change\n---\nReview $1",
    )
    .unwrap();
    fs::write(
        user.join("summarize.md"),
        "---\ndescription: Summarize the chat\n---\nSummarize it",
    )
    .unwrap();
    let session = fixture.session(client, "rpc reads").await;
    let turn = CommandRequest::new(Command::BeginTurn {
        id: RunId::new(),
        session_id: session.id,
        branch_id: session.active_branch,
        expected_revision: 0,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, "Say hello"),
        from_queue: None,
        supersede: None,
    });
    let ServerResult::Command(outcome) = ask(client, ClientAction::StartTurn(Box::new(turn))).await
    else {
        panic!("expected a turn receipt");
    };
    let CommandResult::Run(run) = outcome.result else {
        panic!("expected a run");
    };
    let mut stream = request(listener).await;
    reply(&mut stream, ANSWER).await;
    bounded(async {
        loop {
            let ServerResult::Run(run) = ask(client, ClientAction::GetRun { run_id: run.id }).await
            else {
                panic!("expected a run");
            };
            if !matches!(run.state, RunState::Running | RunState::Waiting) {
                assert_eq!(run.state, RunState::Completed);
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    session
}

/// The entries of a `get_tree` result in depth-first order, with each
/// entry's parent in the tree.
fn walk(tree: &Value) -> Vec<(Value, Option<String>)> {
    let mut entries = Vec::new();
    let mut stack: Vec<(&Value, Option<String>)> = tree
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .map(|node| (node, None))
        .collect();
    while let Some((node, parent)) = stack.pop() {
        let id = node["entry"]["id"].as_str().unwrap().to_owned();
        for child in node["children"].as_array().unwrap().iter().rev() {
            stack.push((child, Some(id.clone())));
        }
        entries.push((node["entry"].clone(), parent));
    }
    entries
}

#[tokio::test]
async fn interleaved_reads_are_each_answered_once_by_id_in_the_upstream_shapes() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let session = chat_with_history(&fixture, &listener, &mut client).await;
    let ServerResult::StoredBlob(blob) = ask(
        &mut client,
        ClientAction::StoreTextBlob {
            base64: base64::engine::general_purpose::STANDARD.encode(STORED),
        },
    )
    .await
    else {
        panic!("expected a stored blob");
    };
    let options = fixture.options(
        RpcSelection::Existing(session.id),
        PreparedSetup::default(),
        RpcTuning::default(),
    );
    let (mut host, ready) = fixture.rpc(options, 1024 * 1024).await;
    assert_eq!(ready["type"], "rpc_ready");
    assert_eq!(ready["protocol"], "quip-rpc");
    assert_eq!(
        (&ready["version"], &ready["minVersion"]),
        (&json!(1), &json!(1))
    );
    assert_eq!(
        ready["session"],
        json!({
            "id": session.id.to_string(),
            "ephemeral": false,
            "cwd": fixture.cwd.to_str().unwrap(),
            "name": "rpc reads",
        })
    );
    assert_eq!(
        ready["capabilities"],
        json!([
            "cancel",
            "subscribe",
            "get_events",
            "journal_events",
            "inline_images"
        ])
    );
    assert_eq!(ready["limits"]["maxInFlight"], 32);
    let cursor = ready["eventCursor"].as_u64().unwrap();
    assert!(cursor > 0, "{ready}");

    let ids: Vec<String> = (0..18).map(|_| random_id()).collect();
    let blob_ref =
        json!({"sha256": blob.sha256, "bytes": blob.byte_length, "mimeType": blob.media_type});
    let commands = vec![
        json!({"id": ids[0], "type": "get_state"}),
        json!({"id": ids[1], "type": "get_messages"}),
        json!({"id": ids[2], "type": "get_entries"}),
        json!({"id": ids[3], "type": "get_tree"}),
        json!({"id": ids[4], "type": "get_available_models"}),
        json!({"id": ids[5], "type": "get_available_thinking_levels"}),
        json!({"id": ids[6], "type": "get_session_stats"}),
        json!({"id": ids[7], "type": "get_fork_messages"}),
        json!({"id": ids[8], "type": "get_commands"}),
        json!({"id": ids[9], "type": "get_queue"}),
        json!({"id": ids[10], "type": "get_last_assistant_text"}),
        json!({"id": ids[11], "type": "ping"}),
        json!({"id": ids[12], "type": "set_steering_mode", "mode": "all"}),
        json!({"id": ids[13], "type": "set_follow_up_mode", "mode": "one-at-a-time"}),
        json!({"id": ids[14], "type": "get_messages", "offset": 1, "limit": 1}),
        json!({"id": ids[15], "type": "read_blob", "blob": blob_ref, "offset": 7, "length": 4}),
        json!({"id": ids[16], "type": "hello", "protocol": "quip-rpc", "versions": [1],
               "capabilities": ["cancel", "subscribe", "telepathy"]}),
        json!({"id": ids[17], "type": "cancel", "targetId": "nobody"}),
        json!({"type": "get_queue", "unknownField": true}),
    ];
    host.send_all(&commands).await;
    let responses = host.responses(commands.len()).await;
    for (id, command) in ids.iter().zip(&commands) {
        assert_eq!(responses[id].len(), 1, "{id} answered once");
        assert_eq!(responses[id][0]["command"], command["type"]);
    }
    let anonymous = &responses[""];
    assert_eq!(anonymous.len(), 1);
    assert!(anonymous[0].get("id").is_none());
    assert_eq!(
        data(&anonymous[0]),
        &json!({"steering": [], "followUp": []})
    );
    let answer = |index: usize| &responses[&ids[index]][0];

    let state = data(answer(0));
    assert_eq!(state["model"]["id"], "fixture-qwen");
    assert_eq!(state["model"]["api"], "openai-completions");
    assert!(state["thinkingLevel"].is_string());
    assert_eq!(
        (&state["isStreaming"], &state["isCompacting"]),
        (&json!(false), &json!(false))
    );
    assert_eq!(state["steeringMode"], "all");
    assert_eq!(state["followUpMode"], "all");
    assert_eq!(state["sessionFile"], Value::Null);
    assert_eq!(state["sessionId"], session.id.to_string());
    assert_eq!(state["sessionName"], "rpc reads");
    assert_eq!(state["messageCount"], 2);
    assert_eq!(state["pendingMessageCount"], 0);
    assert_eq!(state["cwd"], fixture.cwd.to_str().unwrap());
    assert_eq!(state["branchId"], session.active_branch.to_string());
    assert_eq!(
        (&state["ephemeral"], &state["archived"]),
        (&json!(false), &json!(false))
    );
    // The turn finished, so no run is active.
    assert_eq!(
        (&state["runState"], &state["runId"]),
        (&Value::Null, &Value::Null)
    );
    assert_eq!(state["goal"], Value::Null);
    assert!(state["contextTokens"].as_u64().unwrap() > 0);
    assert!(state["eventCursor"].as_u64().unwrap() >= cursor);

    let messages = data(answer(1))["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(
        messages[0]["content"][0],
        json!({"type": "text", "text": "Say hello"})
    );
    assert!(messages[0]["timestamp"].is_u64());
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["content"][0]["text"], ANSWER);
    assert_eq!(messages[1]["model"], "fixture-qwen");
    assert_eq!(messages[1]["api"], "openai-completions");
    assert_eq!(messages[1]["stopReason"], "stop");
    assert!(messages[1]["usage"]["cost"].is_object());
    assert_eq!(data(answer(14))["messages"], json!([messages[1]]));

    let entries = data(answer(2))["entries"].as_array().unwrap().clone();
    let leaf = data(answer(2))["leafId"].clone();
    // The turn's instructions are a system message between the two.
    let roles: Vec<&str> = entries
        .iter()
        .map(|entry| {
            assert_eq!(entry["type"], "message", "{entry}");
            entry["message"]["role"].as_str().unwrap()
        })
        .collect();
    assert_eq!(roles, ["user", "system", "assistant"]);
    let (prompt, reply) = (&entries[0], &entries[2]);
    assert_eq!(prompt["parentId"], Value::Null);
    assert_eq!(reply["message"]["content"][0]["text"], ANSWER);
    for pair in entries.windows(2) {
        assert_eq!(pair[1]["parentId"], pair[0]["id"]);
    }
    assert_eq!(leaf, reply["id"]);
    for entry in &entries {
        let time = entry["timestamp"].as_str().unwrap();
        assert!(time.ends_with('Z') && time.len() == 24, "{time}");
    }

    let tree = data(answer(3));
    assert_eq!(tree["leafId"], leaf);
    let walked = walk(&tree["tree"]);
    assert_eq!(walked.len(), entries.len());
    for (entry, parent) in &walked {
        assert!(entries.contains(entry), "{entry}");
        assert_eq!(entry["parentId"].as_str().map(str::to_owned), *parent);
    }

    let models = data(answer(4))["models"].as_array().unwrap();
    let model = models
        .iter()
        .find(|model| model["id"] == "fixture-qwen")
        .unwrap();
    assert_eq!(model["api"], "openai-completions");
    assert_eq!(
        model["cost"],
        json!({"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0})
    );
    assert!(model.get("baseUrl").is_none());
    let levels = data(answer(5))["levels"].as_array().unwrap();
    assert!(!levels.is_empty() && levels.iter().all(Value::is_string));

    let stats = data(answer(6));
    assert_eq!(stats["sessionId"], session.id.to_string());
    assert_eq!(stats["sessionFile"], Value::Null);
    assert_eq!(
        (&stats["userMessages"], &stats["assistantMessages"]),
        (&json!(1), &json!(1))
    );
    assert!(stats["tokens"]["total"].is_u64());
    assert!(stats["cost"].is_number());
    assert!(stats["contextUsage"]["contextWindow"].as_u64().unwrap() > 0);

    assert_eq!(
        data(answer(7))["messages"],
        json!([{"entryId": prompt["id"], "text": "Say hello"}])
    );
    let commands = data(answer(8))["commands"].as_array().unwrap();
    let listed: Vec<_> = commands
        .iter()
        .map(|command| {
            (
                command["name"].as_str().unwrap(),
                command["description"].as_str().unwrap(),
                command["source"].as_str().unwrap(),
                command["sourceInfo"]["scope"].as_str().unwrap(),
            )
        })
        .collect();
    assert!(
        listed[2..]
            .iter()
            .all(|(name, description, source, _)| name.starts_with("skill:")
                && !description.is_empty()
                && *source == "skill")
    );
    assert!(
        listed[2..]
            .iter()
            .any(|(name, _, _, scope)| *name == "skill:conversation-transfer" && *scope == "user")
    );
    assert_eq!(
        &listed[..2],
        &[
            ("review", "Review the change", "prompt", "project"),
            ("summarize", "Summarize the chat", "prompt", "user"),
        ]
    );
    assert_eq!(data(answer(9)), &json!({"steering": [], "followUp": []}));
    assert_eq!(data(answer(10)), &json!({"text": ANSWER}));
    assert_eq!(data(answer(11))["daemonPid"], std::process::id());
    assert!(data(answer(11))["eventCursor"].is_u64());
    assert_eq!(answer(12)["success"], true);
    assert!(answer(12).get("data").is_none());
    failure(answer(13), "unsupported");
    let read = data(answer(15));
    assert_eq!(read["offset"], 7);
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(read["base64"].as_str().unwrap())
        .unwrap();
    assert_eq!(bytes, b"text");
    assert_eq!(
        data(answer(16)),
        &json!({"version": 1, "capabilities": ["cancel", "subscribe"]})
    );
    assert_eq!(data(answer(17)), &json!({"state": "not_found"}));

    // Failures repeat the id and say why.
    host.send_line("{not json").await;
    let parse = host.next().await;
    assert!(parse.get("id").is_none());
    failure(&parse, "parse_error");
    let unknown = host.call(json!({"id": "u", "type": "teleport"})).await;
    assert_eq!(
        failure(&unknown, "unknown_command"),
        "Unknown command: teleport"
    );
    let untyped = host.call(json!({"id": "t"})).await;
    failure(&untyped, "invalid_request");
    let missing = host
        .call(json!({"id": "m", "type": "get_entries", "since": "nope"}))
        .await;
    assert_eq!(failure(&missing, "not_found"), "Entry not found: nope");
    let mode = host
        .call(json!({"id": "q", "type": "set_steering_mode", "mode": "sometimes"}))
        .await;
    failure(&mode, "invalid_request");
    let past = host
        .call(json!({"id": "b", "type": "read_blob", "blob": blob_ref, "offset": STORED.len() + 1}))
        .await;
    failure(&past, "invalid_request");
    let versions = host
        .call(json!({"id": "h", "type": "hello", "protocol": "quip-rpc", "versions": [2]}))
        .await;
    failure(&versions, "version_mismatch");

    // Paging.
    let since = host
        .call(json!({"id": "s", "type": "get_entries", "since": entries[0]["id"]}))
        .await;
    assert_eq!(data(&since)["entries"], json!(entries[1..]));
    let first = host
        .call(json!({"id": "l", "type": "get_entries", "limit": 1}))
        .await;
    assert_eq!(data(&first)["entries"], json!(entries[..1]));
    let references = host
        .call(json!({"id": "r", "type": "get_messages", "blobs": "ref"}))
        .await;
    assert_eq!(data(&references)["messages"], json!(messages));

    // A finished request reports completed.
    let completed = host
        .call(json!({"id": random_id(), "type": "cancel", "targetId": ids[0]}))
        .await;
    assert_eq!(data(&completed), &json!({"state": "completed"}));

    // The process reads both lines before either runs: the second use of the
    // id is refused while the first is in flight, and a cancel sent right
    // after a read stops it.
    host.send_all(&[
        json!({"id": "same", "type": "get_tree"}),
        json!({"id": "same", "type": "get_state"}),
    ])
    .await;
    let same = host.responses(2).await.remove("same").unwrap();
    let (tree, duplicate): (Vec<_>, Vec<_>) = same
        .iter()
        .partition(|response| response["command"] == "get_tree");
    data(tree[0]);
    assert_eq!(duplicate[0]["command"], "get_state");
    failure(duplicate[0], "duplicate_id");
    host.send_all(&[
        json!({"id": "slow", "type": "get_messages"}),
        json!({"id": "stop", "type": "cancel", "targetId": "slow"}),
    ])
    .await;
    let mut stopped = host.responses(2).await;
    assert_eq!(
        data(&stopped.remove("stop").unwrap()[0]),
        &json!({"state": "cancelled"})
    );
    assert_eq!(
        failure(&stopped.remove("slow").unwrap()[0], "cancelled"),
        "Request cancelled"
    );

    assert_eq!(host.close().await, RpcExit::InputClosed);
    drop(client);
    daemon.stop().await;
}

/// Appends a node to the end of `branch_id` and returns its ID.
async fn append(
    client: &mut Client,
    session_id: SessionId,
    branch_id: BranchId,
    payload: NodePayload,
) -> NodeId {
    let ServerResult::Branch(branch) = ask(client, ClientAction::GetBranch { branch_id }).await
    else {
        panic!("expected a branch");
    };
    let id = NodeId::new();
    let command = CommandRequest::new(Command::AppendNode {
        session_id,
        branch_id,
        expected_revision: branch.context_revision,
        id,
        payload,
        lease: None,
        consume_mail: None,
    });
    let response = ask(client, ClientAction::Execute(Box::new(command))).await;
    assert!(matches!(response, ServerResult::Command(_)), "{response:?}");
    id
}

fn said(role: Role, text: &str) -> NodePayload {
    NodePayload::Message(Message::text(role, text))
}

#[tokio::test]
async fn session_stats_wait_for_a_measured_reply_after_a_checkpoint_on_an_older_page() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let session = fixture.session(&mut client, "compacted").await;
    let branch = session.active_branch;
    let reply = |input, cache_read, output| {
        let mut message = Message::text(Role::Assistant, "Answer");
        message.model = Some("claude/fixture".into());
        message.usage = Some(TokenUsage {
            input,
            cache_read,
            output,
            ..Default::default()
        });
        NodePayload::Message(message)
    };
    let kept = append(&mut client, session.id, branch, reply(40_000, 10, 14)).await;
    let checkpoint =
        quip_store::checkpoint_payload("Summary".into(), Some(kept), 1, SystemPatch::default())
            .unwrap();
    append(&mut client, session.id, branch, checkpoint).await;
    // Fill a whole history page. Neither a missing usage record nor output
    // alone can measure the new prompt, even if the old reply was retained.
    for _ in 0..256 {
        append(&mut client, session.id, branch, said(Role::User, "More")).await;
    }
    append(
        &mut client,
        session.id,
        branch,
        said(Role::Assistant, "Okay"),
    )
    .await;
    append(&mut client, session.id, branch, reply(0, 0, 7)).await;

    let options = fixture.options(
        RpcSelection::Existing(session.id),
        PreparedSetup::default(),
        RpcTuning::default(),
    );
    let (mut host, _) = fixture.rpc(options, 1024 * 1024).await;
    let pending = host
        .call(json!({"id": "pending", "type": "get_session_stats"}))
        .await;
    let stats = data(&pending);
    let window = stats["contextUsage"]["contextWindow"].as_u64().unwrap();
    assert!(window > 0);
    assert_eq!(
        stats["contextUsage"],
        json!({"contextWindow": window, "tokens": null, "percent": null})
    );
    assert_eq!(stats["tokens"]["total"], 40_031);

    append(&mut client, session.id, branch, reply(1000, 10, 14)).await;
    let (fresh, _) = host
        .call_among_events(json!({"id": "fresh", "type": "get_session_stats"}))
        .await;
    let stats = data(&fresh);
    assert_eq!(stats["contextUsage"]["tokens"], 1024);
    assert_eq!(
        stats["contextUsage"]["percent"],
        1024.0 / window as f64 * 100.0
    );
    assert_eq!(stats["tokens"]["total"], 41_055);
    assert_eq!(host.close().await, RpcExit::InputClosed);
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn the_last_assistant_text_passes_over_a_reply_that_only_calls_tools() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let session = fixture.session(&mut client, "paused after a tool").await;
    let branch = session.active_branch;
    append(&mut client, session.id, branch, said(Role::User, "Show X")).await;
    let shown = said(Role::Assistant, "  Here is X\n");
    append(&mut client, session.id, branch, shown).await;
    append(&mut client, session.id, branch, said(Role::User, "Run it")).await;
    let call = NodePayload::Message(Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Thinking {
                text: "run it".into(),
                seal: None,
            },
            ContentBlock::ToolCall {
                call_id: "call-1".into(),
                name: "bash".into(),
                arguments: json!({"command": "x"}),
                item: None,
            },
        ],
        tool_call_id: None,
        model: None,
        usage: None,
    });
    append(&mut client, session.id, branch, call).await;
    let result = NodePayload::Message(Message {
        role: Role::Tool,
        content: vec![ContentBlock::text("Tool reported an error:\nx: not found")],
        tool_call_id: Some("call-1".into()),
        model: None,
        usage: None,
    });
    append(&mut client, session.id, branch, result).await;
    let options = fixture.options(
        RpcSelection::Existing(session.id),
        PreparedSetup::default(),
        RpcTuning::default(),
    );
    let (mut host, _) = fixture.rpc(options, 1024 * 1024).await;
    let text = host
        .call(json!({"id": "text", "type": "get_last_assistant_text"}))
        .await;
    assert_eq!(data(&text), &json!({"text": "Here is X"}));
    // The tool's error line, written at the start of its text as an import
    // writes it, is the upstream flag.
    let messages = host
        .call(json!({"id": "messages", "type": "get_messages"}))
        .await;
    let result = data(&messages)["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert_eq!(result["role"], "toolResult");
    assert_eq!(result["toolName"], "bash");
    assert_eq!(result["isError"], true);
    assert_eq!(
        result["content"],
        json!([{"type": "text", "text": "x: not found"}])
    );
    assert_eq!(host.close().await, RpcExit::InputClosed);
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn fork_messages_list_the_user_messages_of_every_branch_in_the_order_they_were_written() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let session = fixture.session(&mut client, "forked").await;
    let main = session.active_branch;
    let first = append(&mut client, session.id, main, said(Role::User, "first")).await;
    append(&mut client, session.id, main, said(Role::Assistant, "one")).await;
    let other = BranchId::new();
    let fork = CommandRequest::new(Command::ForkBranch {
        session_id: session.id,
        id: other,
        from: Some(first),
    });
    let response = ask(&mut client, ClientAction::Execute(Box::new(fork))).await;
    assert!(matches!(response, ServerResult::Command(_)), "{response:?}");
    let aside = append(&mut client, session.id, other, said(Role::User, "aside")).await;
    let second = append(&mut client, session.id, main, said(Role::User, "second")).await;
    let blank = append(&mut client, session.id, main, said(Role::User, "  ")).await;
    let options = fixture.options(
        RpcSelection::Existing(session.id),
        PreparedSetup::default(),
        RpcTuning::default(),
    );
    let (mut host, _) = fixture.rpc(options, 1024 * 1024).await;
    let forks = host
        .call(json!({"id": "forks", "type": "get_fork_messages"}))
        .await;
    assert_eq!(
        data(&forks)["messages"],
        json!([
            {"entryId": first.to_string(), "text": "first"},
            {"entryId": aside.to_string(), "text": "aside"},
            {"entryId": second.to_string(), "text": "second"},
            // Upstream keeps a prompt whose text is blank but not empty.
            {"entryId": blank.to_string(), "text": "  "},
        ])
    );
    assert_eq!(host.close().await, RpcExit::InputClosed);
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn damaged_system_sections_stay_references_beside_readable_history() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let session = fixture.session(&mut client, "section recovery").await;
    let mut blobs = Vec::new();
    let mut sections = Vec::new();
    for name in ["missing", "damaged", "good"] {
        let ServerResult::StoredBlob(mut blob) = ask(
            &mut client,
            ClientAction::StoreTextBlob {
                base64: base64::engine::general_purpose::STANDARD.encode(name),
            },
        )
        .await
        else {
            panic!("expected a stored blob");
        };
        blob.media_type = SECTION_MEDIA_TYPE.into();
        sections.push((
            name.to_owned(),
            Some(SectionText::Blob { blob: blob.clone() }),
        ));
        blobs.push(blob);
    }
    append(
        &mut client,
        session.id,
        session.active_branch,
        NodePayload::SystemPatch(SystemPatch {
            sections,
            ..Default::default()
        }),
    )
    .await;
    append(
        &mut client,
        session.id,
        session.active_branch,
        said(Role::User, "visible"),
    )
    .await;
    let options = fixture.options(
        RpcSelection::Existing(session.id),
        PreparedSetup::default(),
        RpcTuning::default(),
    );
    let (mut host, _) = fixture.rpc(options, 1024 * 1024).await;
    let saved = fixture.paths.state.join("blobs");
    fs::remove_file(saved.join(&blobs[0].sha256)).unwrap();
    fs::write(saved.join(&blobs[1].sha256), b"changed").unwrap();
    let response = host
        .call(json!({"type":"get_entries","id":"history"}))
        .await;
    let entries = data(&response)["entries"].as_array().unwrap();
    let system = &entries[0]["message"]["sections"];
    assert_eq!(system["missing"]["blob"]["sha256"], blobs[0].sha256);
    assert_eq!(system["damaged"]["blob"]["sha256"], blobs[1].sha256);
    assert_eq!(system["good"], "good");
    assert_eq!(entries[1]["message"]["content"][0]["text"], "visible");
    let reference = host
        .call(json!({"type":"get_entries","id":"refs","blobs":"ref"}))
        .await;
    assert_eq!(
        data(&reference)["entries"][0]["message"]["sections"]["good"]["blob"]["sha256"],
        blobs[2].sha256
    );
    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
}
