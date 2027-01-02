//! A parent can check a child's work without sending a question or waking it.
use super::*;

const PRIVATE: &str = "private reasoning about the fixture";
const FILE: &str = "fixture-rows.txt";
const OUTPUT: &str = "raw fixture row 282";

/// Inspect only the latest reply, even when a previous page is still in context.
async fn page(listener: &TcpListener, call: &mut TcpStream, id: &str, args: Value) -> Value {
    reply(call, &tool(id, "read_history", args)).await;
    let (next, request) = request(listener).await;
    *call = next;
    assert!(!from_child(&request));
    let result = child_permissions::call_results(&request).pop().unwrap();
    for hidden in [PRIVATE, FILE, OUTPUT] {
        assert!(!result.contains(hidden), "child history exposed {hidden}");
    }
    result
        .lines()
        .find_map(|line| serde_json::from_str(line).ok())
        .unwrap_or_else(|| panic!("expected a history page for {id}, got {result}"))
}

#[tokio::test]
async fn parent_reads_live_progress_then_pages_the_finished_child_without_waking_it() {
    let fixture = Fixture::new();
    fs::write(fixture.cwd.join(FILE), OUTPUT).unwrap();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let parent = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, parent.id, "Check the fixture.").await;
    let (mut call, _) = request(&listener).await;
    let progress = format!("Checking rows. {} Last row verified.", "12345 ".repeat(210));
    let response = delta(json!({"reasoning_content": PRIVATE}), Value::Null)
        + &delta(json!({"content": progress}), Value::Null)
        + &silent_tool("look", "read", json!({"path":FILE}));
    reply(&mut call, &response).await;

    // Hold the next inference open so the parent sees the work before the report.
    let (mut child_call, body) = request(&listener).await;
    assert!(child_permissions::last_result(&body).contains(OUTPUT));
    let child_run = active_run(&mut client, child.id).await;
    let original = mailbox(&mut client, child.id).await;
    let run = start_turn(&mut client, &parent).await;
    let (mut call, _) = request(&listener).await;
    let live = page(
        &listener,
        &mut call,
        "live",
        json!({"agent_id":child.id, "keyword":"checking rows"}),
    )
    .await;
    assert_eq!(live["child"]["agent_id"], json!(child.id));
    assert_eq!(live["child"]["state"], "running");
    assert_eq!(live["child"]["run"]["state"], "running");
    assert_eq!(live["messages"][0]["role"], "assistant");
    assert!(
        live["messages"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("Checking rows.")
    );
    let tools = page(
        &listener,
        &mut call,
        "receipts",
        json!({"agent_id":child.id, "role":"tool"}),
    )
    .await;
    let receipt = &tools["messages"][0];
    assert_eq!(receipt["role"], "tool");
    assert!(receipt.to_string().contains("read"), "{receipt}");
    assert_eq!(active_run(&mut client, child.id).await.id, child_run.id);
    assert_eq!(mailbox(&mut client, child.id).await, original);
    acknowledge(&mut client, call, &run).await;

    say(&mut child_call, RESULT).await;
    let (mut call, _) = request(&listener).await;
    let run = active_run(&mut client, parent.id).await;
    let completed = child_at(&mut client, child.id, AgentState::Complete).await;
    let saved = history(&mut client, child.branch_id).await;
    let mailbox_before = mailbox(&mut client, child.id).await;
    let mut args = json!({"agent_id":child.id, "role":"assistant", "limit":1});
    let newest = page(&listener, &mut call, "newest", args.clone()).await;
    assert_eq!(newest["child"]["state"], "complete");
    assert_eq!(newest["messages"].as_array().unwrap().len(), 1);
    assert_eq!(newest["messages"][0]["text"], RESULT);
    args["before"] = newest["next_before"].clone();
    let older = page(&listener, &mut call, "older", args).await;
    let row = &older["messages"][0];
    assert_eq!(row["id"], live["messages"][0]["id"]);
    let offset = row["next_offset"].as_u64().unwrap();
    let tail = page(
        &listener,
        &mut call,
        "tail",
        json!({"agent_id":child.id, "id":row["id"], "offset":offset}),
    )
    .await;
    let prefix = row["text"].as_str().unwrap();
    assert_eq!(
        prefix.to_owned() + tail["messages"][0]["text"].as_str().unwrap(),
        progress
    );

    acknowledge(&mut client, call, &run).await;
    assert_eq!(mailbox(&mut client, child.id).await, mailbox_before);
    assert_eq!(history(&mut client, child.branch_id).await, saved);
    assert_eq!(list(&mut client, parent.id).await, [completed]);
    assert!(client_idle(&mut client, child.id).await);
    root_is_idle(&mut client, &listener, parent.id).await;
    daemon.stop().await;
}

#[tokio::test]
async fn a_sibling_cannot_inspect_an_agent_and_the_parent_cannot_mix_their_cursors() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let finished = answers::finished_child(&mut client, &listener, root.id).await;
    let report = history(&mut client, finished.branch_id)
        .await
        .into_iter()
        .find(|node| {
            matches!(&node.payload, NodePayload::Message(message) if message.role == Role::Assistant)
        })
        .unwrap();
    let sibling = spawn_research_child(&mut client, root.id, "Check the archive.").await;
    let (mut call, _) = request(&listener).await;
    let active = active_run(&mut client, sibling.id).await;
    let args = json!({"agent_id":finished.id});
    reply(&mut call, &silent_tool("sibling", "read_history", args)).await;
    let (mut call, body) = request(&listener).await;
    assert!(from_child(&body));
    assert!(!known_refusal(&mut client, active.id).await.contains(RESULT));
    assert!(!child_permissions::last_result(&body).contains(RESULT));
    say(&mut call, "Archive checked.").await;

    // Both assignments belong to this parent, but a lookup must stay on the selected branch.
    let (mut call, _) = request(&listener).await;
    let run = active_run(&mut client, root.id).await;
    for (id, args) in [
        ("message", json!({"agent_id":sibling.id, "id":report.id})),
        ("cursor", json!({"agent_id":sibling.id, "before":report.id})),
    ] {
        reply(&mut call, &silent_tool(id, "read_history", args)).await;
        let (next, body) = request(&listener).await;
        call = next;
        assert!(!from_child(&body));
        assert!(!known_refusal(&mut client, run.id).await.contains(RESULT));
        assert!(!child_permissions::last_result(&body).contains(RESULT));
    }
    acknowledge(&mut client, call, &run).await;
    daemon.stop().await;
}
