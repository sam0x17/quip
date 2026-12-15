use quip_store::{BlobStore, PatchSource, Store, StoreError, ToolPatchText};
use quip_types::*;
use serde_json::{Value, json};

fn execute(store: &mut Store, command: Command) -> CommandResult {
    store
        .execute(&CommandRequest::new(command), 1000)
        .unwrap()
        .result
}

fn chat(store: &mut Store) -> Run {
    let session = match execute(
        store,
        Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: "/project".into(),
            name: "patch test".into(),
            environment: None,
            tools: None,
        },
    ) {
        CommandResult::Session(session) => session,
        other => panic!("unexpected {other:?}"),
    };
    match execute(
        store,
        Command::BeginRun {
            id: RunId::new(),
            session_id: session.id,
            branch_id: session.active_branch,
        },
    ) {
        CommandResult::Run(run) => run,
        other => panic!("unexpected {other:?}"),
    }
}

fn prepare(store: &mut Store, run: &Run, call_id: &str, name: &str) -> ToolInvocation {
    match execute(
        store,
        Command::PrepareTool {
            lease: run.lease(),
            id: ToolInvocationId::new(),
            call_id: call_id.into(),
            name: name.into(),
            arguments: if name == "write" {
                json!({"path":"src/lib.rs", "content":"recorded\n+literally plus\n"})
            } else {
                json!({"path": "src/lib.rs", "edits": [{"oldText": "secret", "newText": "x"}]})
            },
            effect: EffectKind::Mutating,
        },
    ) {
        CommandResult::Tool(tool) => tool,
        other => panic!("unexpected {other:?}"),
    }
}

/// Prepare, start and settle a call with this outcome.
fn settled(
    store: &mut Store,
    run: &Run,
    name: &str,
    is_error: bool,
    content: Vec<ContentBlock>,
    structured_content: Value,
) -> ToolInvocation {
    let tool = prepare(
        store,
        run,
        &format!("call-{}", ToolInvocationId::new()),
        name,
    );
    execute(
        store,
        Command::StartTool {
            lease: run.lease(),
            id: tool.id,
        },
    );
    execute(
        store,
        Command::SettleTool {
            lease: run.lease(),
            id: tool.id,
            outcome: ToolOutcome {
                content,
                is_error,
                structured_content,
            },
        },
    );
    tool
}

fn read(
    store: &Store,
    blobs: &BlobStore,
    tool: &ToolInvocation,
    max_bytes: usize,
) -> ToolPatchText {
    store
        .tool_patch(tool.id)
        .unwrap()
        .read(blobs, max_bytes)
        .unwrap()
}

const PATCH: &str = "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n";

#[test]
fn an_inline_patch_is_returned_without_the_calls_arguments() {
    let mut store = Store::in_memory().unwrap();
    let blobs = BlobStore::in_memory();
    let run = chat(&mut store);
    let edit = settled(
        &mut store,
        &run,
        "edit",
        false,
        vec![ContentBlock::text("Replaced 1 block(s) in src/lib.rs.")],
        json!({
            "patch": PATCH,
            "display_truncated": false,
            "changes": [{"line": 1}],
            "display": {"added": 1, "removed": 1, "hunks": 1, "file_lines": 1, "final_newline": true},
        }),
    );
    assert_eq!(
        read(&store, &blobs, &edit, 1024),
        ToolPatchText {
            patch: Some(PATCH.into()),
            truncated: false,
            blob: None,
            display: Some(ToolDisplay {
                added: Some(1),
                removed: Some(1),
                hunks: Some(1),
                file_lines: Some(1),
                final_newline: Some(true),
                ..ToolDisplay::default()
            }),
        }
    );
}

#[test]
fn a_moved_patch_is_read_from_the_blob_of_its_structured_content() {
    let mut store = Store::in_memory().unwrap();
    let blobs = BlobStore::in_memory();
    let run = chat(&mut store);
    let full = blobs
        .put(PATCH.as_bytes(), "application/octet-stream", 1 << 20)
        .unwrap();
    let details = json!({
        "patch": PATCH,
        "display_truncated": true,
        "changes": [{"line": 1}],
        "padding": "p".repeat(40_000),
    });
    let moved = blobs
        .put(
            serde_json::to_vec(&details).unwrap().as_slice(),
            "application/json",
            1 << 20,
        )
        .unwrap();
    let edit = settled(
        &mut store,
        &run,
        "edit",
        false,
        vec![
            ContentBlock::text("Replaced 1 block(s) in src/lib.rs."),
            ContentBlock::Resource {
                source: full.clone(),
                description: "Full captured raw output".into(),
            },
        ],
        json!({
            "details_blob": moved,
            "display": {"added": 1, "removed": 1, "hunks": 1},
        }),
    );
    assert_eq!(
        store.tool_patch(edit.id).unwrap().source,
        PatchSource::Moved(moved)
    );
    assert_eq!(
        read(&store, &blobs, &edit, 1024),
        ToolPatchText {
            patch: Some(PATCH.into()),
            truncated: true,
            blob: Some(full),
            display: Some(ToolDisplay {
                added: Some(1),
                removed: Some(1),
                hunks: Some(1),
                ..ToolDisplay::default()
            }),
        }
    );
}

#[test]
fn a_patch_over_max_bytes_ends_at_its_last_whole_line() {
    let mut store = Store::in_memory().unwrap();
    let blobs = BlobStore::in_memory();
    let run = chat(&mut store);
    let edit = settled(
        &mut store,
        &run,
        "edit",
        false,
        vec![ContentBlock::text("Replaced 1 block(s) in src/lib.rs.")],
        json!({"patch": PATCH, "display_truncated": false}),
    );
    let max_bytes = PATCH.len() - 2;
    assert_eq!(
        read(&store, &blobs, &edit, max_bytes),
        ToolPatchText {
            patch: Some(PATCH[..PATCH.len() - "+new\n".len()].into()),
            truncated: true,
            blob: None,
            // An edit recorded before display facts.
            display: None,
        }
    );
}

#[test]
fn a_write_uses_only_saved_evidence_and_reconstructs_only_a_known_creation() {
    let mut store = Store::in_memory().unwrap();
    let blobs = BlobStore::in_memory();
    let run = chat(&mut store);
    for (details, expected) in [
        (
            json!({"patch": PATCH, "display": {"created": false}}),
            Some(PATCH),
        ),
        (
            json!({"display": {"lines": 2, "created": true}}),
            Some("@@ -0,0 +1,2 @@\n+recorded\n++literally plus\n"),
        ),
        (json!({"display": {"created": false}}), None),
        (
            json!({"outcome_unknown": true, "display": {"created": true}}),
            None,
        ),
        (json!({"display": {"created": true}, "patch": null}), None),
        (json!({}), None),
    ] {
        let write = settled(
            &mut store,
            &run,
            "write",
            false,
            vec![ContentBlock::text("Wrote.")],
            details,
        );
        let (summaries, _) = store
            .tool_summaries(run.session_id, std::slice::from_ref(&write.call_id))
            .unwrap();
        assert_eq!(summaries[0].has_patch, expected.is_some());
        let saved = read(&store, &blobs, &write, 1024);
        assert_eq!(saved.patch.as_deref(), expected);
        assert!(!saved.truncated);
    }
}

#[test]
fn other_tools_failed_edits_and_unsettled_edits_have_no_patch() {
    let mut store = Store::in_memory().unwrap();
    let blobs = BlobStore::in_memory();
    let run = chat(&mut store);
    let none = ToolPatchText {
        patch: None,
        truncated: false,
        blob: None,
        display: None,
    };
    let other = settled(
        &mut store,
        &run,
        "read",
        false,
        vec![ContentBlock::text("Read.")],
        json!({"patch": PATCH}),
    );
    let write = settled(
        &mut store,
        &run,
        "write",
        true,
        vec![ContentBlock::text("Denied.")],
        json!({"display": {"created": true}}),
    );
    let failed = settled(
        &mut store,
        &run,
        "edit",
        true,
        vec![ContentBlock::text("No match.")],
        json!({"patch": PATCH, "display": {"file_lines": 1}}),
    );
    let pending = prepare(&mut store, &run, "call-pending", "edit");
    for tool in [&other, &write, &failed, &pending] {
        assert_eq!(read(&store, &blobs, tool, 1024), none);
    }
    assert!(matches!(
        store.tool_patch(ToolInvocationId::new()),
        Err(StoreError::NotFound { .. })
    ));
}
