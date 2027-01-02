use super::*;

async fn ask_patch(
    client: &mut Client,
    tool_id: ToolInvocationId,
    max_bytes: u32,
) -> Result<ServerResult, RuntimeError> {
    bounded(client.request(ClientAction::GetToolPatch { tool_id, max_bytes })).await
}

fn patch(result: Result<ServerResult, RuntimeError>) -> (Option<String>, bool, Option<BlobRef>) {
    match result {
        Ok(ServerResult::ToolPatch {
            patch,
            truncated,
            blob,
            ..
        }) => (patch, truncated, blob),
        other => panic!("expected a tool patch, got {other:?}"),
    }
}

/// The display facts sent with a patch.
fn facts(result: Result<ServerResult, RuntimeError>) -> Option<ToolDisplay> {
    match result {
        Ok(ServerResult::ToolPatch { display, .. }) => display,
        other => panic!("expected a tool patch, got {other:?}"),
    }
}

fn refused(result: Result<ServerResult, RuntimeError>, expected: ErrorCode) {
    assert!(
        matches!(&result, Err(RuntimeError::Remote(ProtocolError { code, .. })) if *code == expected),
        "{result:?}"
    );
}

fn stop() -> String {
    delta(json!({"content":"Done."}), json!("stop")) + "data: [DONE]\n\n"
}

#[tokio::test]
async fn edit_patches_are_read_inline_or_from_their_moved_details_without_arguments() {
    let original = (0..1500)
        .map(|index| format!("original line {index:04} with padding\n"))
        .collect::<String>();
    let revised = original.replace("original", "replaced");
    let large = original.clone();
    let (listener, endpoint) = listener().await;
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let mut requests = Vec::new();
        for body in [
            tool(
                "write-1",
                "write",
                json!({"path":"notes.txt","content":"alpha\nbeta\n"}),
            ),
            silent_tool(
                "edit-1",
                "edit",
                json!({"path":"notes.txt","edits":[{"oldText":"beta","newText":"gamma"}]}),
            ),
            silent_tool(
                "edit-2",
                "edit",
                json!({"path":"large.txt","edits":[{"oldText":original,"newText":revised}]}),
            ),
            silent_tool(
                "write-2",
                "write",
                json!({"path":"notes.txt","content":"replacement line\n".repeat(4_000)}),
            ),
            stop(),
        ] {
            let (mut stream, request) = request(&listener).await;
            requests.push(request);
            reply(&mut stream, &body).await;
        }
        requests
    })));
    let fixture = Fixture::new();
    fs::write(fixture.cwd.join("large.txt"), &large).unwrap();
    // The large edit's arguments must fit the context without compaction.
    let config = ExecutionConfig::qwen(
        &endpoint,
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        1 << 20,
        4096,
    )
    .unwrap();
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let session = fixture.session(&mut client).await;
    let run = receipt_run(&command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    ));
    let finished = finished_run(&mut client, run.id).await;
    assert_eq!(finished.state, RunState::Completed, "{finished:?}");
    provider.finish().await;
    let tools = invocations(&mut client, run.id).await;
    let [write, small, large] = [0, 1, 2].map(|index| tools[index].id);

    // A small patch is in the journal record.
    let result = ask_patch(&mut client, small, MAX_TOOL_PATCH_BYTES).await;
    let text = format!("{result:?}");
    let (small_patch, truncated, blob) = patch(result);
    assert_eq!(
        small_patch.as_deref(),
        Some("--- a/notes.txt\n+++ b/notes.txt\n@@ -1,2 +1,2 @@\n alpha\n-beta\n+gamma\n")
    );
    assert!(!truncated && blob.is_none());
    assert!(
        !text.contains("oldText") && !text.contains("edits"),
        "{text}"
    );
    // With the edit's display facts, which say how long the file is.
    let display = facts(ask_patch(&mut client, small, MAX_TOOL_PATCH_BYTES).await).unwrap();
    assert_eq!(
        (display.diff(), display.file_lines, display.final_newline),
        (
            Some(DiffStat {
                added: 1,
                removed: 1,
                hunks: 1
            }),
            Some(2),
            Some(true)
        )
    );

    // A long patch is displayed only in part, and the structured content
    // holding that part is moved to a blob, which the daemon reads.
    let large_tool = &tools[2];
    let details = &large_tool.outcome.as_ref().unwrap().structured_content;
    assert!(details["details_blob"].is_object() && details.get("patch").is_none());
    let (head, truncated, blob) = patch(ask_patch(&mut client, large, MAX_TOOL_PATCH_BYTES).await);
    let head = head.unwrap();
    assert!(head.starts_with(
        "--- a/large.txt\n+++ b/large.txt\n@@ -1,1500 +1,1500 @@\n-original line 0000"
    ));
    // The record keeps the display facts beside the moved content.
    let display = facts(ask_patch(&mut client, large, MAX_TOOL_PATCH_BYTES).await).unwrap();
    assert_eq!(
        (display.added, display.file_lines, display.final_newline),
        (Some(1500), Some(1500), Some(true))
    );
    // The edit displayed its first 50 KiB, which may end inside a line.
    assert_eq!(head.len(), 50 * 1024);
    assert!(truncated);
    let full = blob.expect("the whole patch is saved as an artifact");
    assert!(
        large_tool
            .outcome
            .as_ref()
            .unwrap()
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Resource { source, .. } if *source == full))
    );

    // A moved patch whose blob file the daemon refuses to read is the
    // daemon's failure, not a request it cannot decode.
    let moved: BlobRef = serde_json::from_value(details["details_blob"].clone()).unwrap();
    let file = fixture.paths.state.join("blobs").join(&moved.sha256);
    let private = fs::metadata(&file).unwrap().permissions();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    let result = ask_patch(&mut client, large, MAX_TOOL_PATCH_BYTES).await;
    assert!(
        format!("{result:?}").contains("the edit's patch could not be read"),
        "{result:?}"
    );
    refused(result, ErrorCode::Internal);
    fs::set_permissions(&file, private).unwrap();
    assert!(
        patch(ask_patch(&mut client, large, MAX_TOOL_PATCH_BYTES).await)
            .0
            .is_some()
    );

    // The reply is cut at the end of a line within `max_bytes`.
    let (cut, truncated, _) = patch(ask_patch(&mut client, large, 100).await);
    assert_eq!(
        cut.as_deref(),
        Some(&head[..head[..100].rfind('\n').unwrap() + 1])
    );
    assert!(truncated);
    let (cut, truncated, blob) = patch(ask_patch(&mut client, small, 40).await);
    assert_eq!(cut.as_deref(), Some("--- a/notes.txt\n+++ b/notes.txt\n"));
    assert!(truncated && blob.is_none());

    // The creation predates the next edit and survives even removal of the
    // current file. Nothing in the projection reopens the workspace.
    fs::remove_file(fixture.cwd.join("notes.txt")).unwrap();
    assert_eq!(
        patch(ask_patch(&mut client, write, 1024).await),
        (
            Some("--- /dev/null\n+++ b/notes.txt\n@@ -0,0 +1,2 @@\n+alpha\n+beta\n".into()),
            false,
            None
        )
    );
    let display = facts(ask_patch(&mut client, write, 1024).await).unwrap();
    assert_eq!(
        (display.created, display.added, display.removed),
        (Some(true), Some(2), Some(0))
    );
    // A long overwrite keeps the goal's file version and its line counts
    // beside the moved preview. Only the receipt goes into model context.
    let overwrite = &tools[3];
    let outcome = overwrite.outcome.as_ref().unwrap();
    assert_eq!(outcome.content.len(), 1);
    assert!(outcome.structured_content["details_blob"].is_object());
    assert_eq!(
        outcome.structured_content["artifact_version"]["content_changed"],
        true
    );
    let (saved, cut, blob) =
        patch(ask_patch(&mut client, overwrite.id, MAX_TOOL_PATCH_BYTES).await);
    assert!(cut && blob.is_none());
    assert!(
        saved
            .unwrap()
            .contains("-alpha\n-gamma\n+replacement line\n")
    );
    let display = facts(ask_patch(&mut client, overwrite.id, 1024).await).unwrap();
    assert_eq!(
        (display.created, display.added, display.removed),
        (Some(false), Some(4000), Some(2))
    );
    refused(
        ask_patch(&mut client, ToolInvocationId::new(), 1024).await,
        ErrorCode::NotFound,
    );
    for max_bytes in [0, MAX_TOOL_PATCH_BYTES + 1] {
        refused(
            ask_patch(&mut client, small, max_bytes).await,
            ErrorCode::InvalidRequest,
        );
    }
    daemon.stop().await;
}

#[tokio::test]
async fn an_ephemeral_chats_patches_are_read_through_its_bound_connection() {
    let (listener, endpoint) = listener().await;
    let (seen, settled) = oneshot::channel();
    let (release, finish) = oneshot::channel::<()>();
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let mut requests = Vec::new();
        for body in [
            tool(
                "write-ephemeral",
                "write",
                json!({"path":"scratch.txt","content":"one\n"}),
            ),
            silent_tool(
                "edit-ephemeral",
                "edit",
                json!({"path":"scratch.txt","edits":[{"oldText":"one","newText":"two"}]}),
            ),
        ] {
            let (mut stream, request) = request(&listener).await;
            requests.push(request);
            reply(&mut stream, &body).await;
        }
        let (mut stream, last) = request(&listener).await;
        requests.push(last);
        seen.send(()).unwrap();
        bounded(finish).await.unwrap();
        reply(&mut stream, &stop()).await;
        requests
    })));
    let fixture = Fixture::new();
    let (daemon, mut owner) = fixture.start(&endpoint).await;
    let receipt = command(ask(&mut owner, fixture.ephemeral_create()).await);
    let CommandResult::Session(session) = receipt.result else {
        panic!("expected session")
    };
    let run = receipt_run(&command(
        ask(
            &mut owner,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    ));
    // The edit has settled once the model is asked to continue.
    bounded(settled).await.unwrap();

    let edit = invocations(&mut owner, run.id).await[1].id;
    let (text, _, _) = patch(ask_patch(&mut owner, edit, 1024).await);
    assert_eq!(
        text.as_deref(),
        Some("--- a/scratch.txt\n+++ b/scratch.txt\n@@ -1 +1 @@\n-one\n+two\n")
    );
    let mut stranger = Client::connect(&fixture.paths).await.unwrap();
    refused(
        ask_patch(&mut stranger, edit, 1024).await,
        ErrorCode::NotFound,
    );

    release.send(()).unwrap();
    assert_eq!(
        finished_run(&mut owner, run.id).await.state,
        RunState::Completed
    );
    provider.finish().await;
    daemon.stop().await;
}

#[tokio::test]
async fn a_mismatched_edit_returns_to_the_model_for_a_fresh_read_and_corrected_edit() {
    let fixture = Fixture::new();
    let target = fixture.cwd.join("current.txt");
    fs::write(&target, "keep\nfunction start\ncurrent value\n").unwrap();
    let (listener, endpoint) = listener().await;
    let path = target.clone();
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let mut requests = Vec::new();
        for (step, body) in [
            tool(
                "stale",
                "edit",
                json!({"path":"current.txt","edits":[
                {"oldText":"keep","newText":"wrong"},
                {"oldText":"function start\nold value","newText":"function start\nnew value"}]}),
            ),
            silent_tool(
                "fresh",
                "read",
                json!({"path":"current.txt", "offset":1, "limit":9}),
            ),
            silent_tool(
                "correct",
                "edit",
                json!({"path":"current.txt","edits":[
                {"oldText":"current value","newText":"new value"}]}),
            ),
            stop(),
        ]
        .into_iter()
        .enumerate()
        {
            let (mut stream, request) = request(&listener).await;
            if step == 1 {
                assert_eq!(
                    fs::read_to_string(&path).unwrap(),
                    "keep\nfunction start\ncurrent value\n"
                );
            }
            requests.push(request);
            reply(&mut stream, &body).await;
        }
        requests
    })));
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let run = receipt_run(&command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    ));
    let finished = finished_run(&mut client, run.id).await;
    assert_eq!(finished.state, RunState::Completed, "{finished:?}");
    let requests = provider.finish().await;
    let last = |index: usize| {
        requests[index]["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .clone()
    };
    assert_eq!(last(1)["role"], "tool");
    assert!(
        last(1)
            .to_string()
            .contains("edits[1].oldText does not exactly match")
    );
    let refusal = last(1).to_string();
    assert!(refusal.contains("Use read"));
    assert!(refusal.contains("file line 3, oldText line 2"));
    assert!(refusal.contains("offset=1 limit=9"));
    assert!(refusal.contains("No edits in this call were applied"));
    assert!(!last(1).to_string().contains("current value"));
    assert!(last(2).to_string().contains("current value"));
    let tools = invocations(&mut client, run.id).await;
    assert_eq!(tools.len(), 3);
    assert!(
        tools
            .iter()
            .all(|t| t.state == ToolState::Settled && t.result_node_id.is_some())
    );
    assert!(tools[0].outcome.as_ref().unwrap().is_error);
    assert!(!tools[2].outcome.as_ref().unwrap().is_error);
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "keep\nfunction start\nnew value\n"
    );
    drop(client);
    daemon.stop().await;
}
