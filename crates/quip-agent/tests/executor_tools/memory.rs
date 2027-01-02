use super::*;
use std::{
    fs,
    path::{Path, PathBuf},
};

struct WorkingFile {
    path: PathBuf,
    migration: bool,
    fail: bool,
    calls: AtomicUsize,
}

impl WorkingFile {
    fn new(migration: bool, fail: bool) -> (tempfile::TempDir, Arc<Self>) {
        let temp = tempfile::tempdir().unwrap();
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let path = temp.path().canonicalize().unwrap().join("MEMORY.md");
        fs::write(&path, "Initial").unwrap();
        (
            temp,
            Arc::new(Self {
                path,
                migration,
                fail,
                calls: AtomicUsize::new(0),
            }),
        )
    }
}

impl CoordinatedTools for WorkingFile {
    fn supports_memory(&self) -> bool {
        true
    }
    fn memory_migration(&self) -> bool {
        self.migration
    }
    fn memory_path(&self) -> Option<&Path> {
        Some(&self.path)
    }

    fn sync_memory(&self) -> Result<(), String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            Err("Notes changed elsewhere.".into())
        } else {
            Ok(())
        }
    }

    fn call<'a>(
        &'a self,
        _: RunLease,
        _: ToolInvocationId,
        _: CoordinatedCall,
        _: &'a Cancellation,
    ) -> CoordinatedFuture<'a> {
        panic!("unrelated tool reached the coordinator")
    }
}

fn schema<'a>(request: &'a Value, name: &str) -> &'a Value {
    &request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["function"]["name"] == name)
        .unwrap()["function"]["parameters"]
}

fn reviewer(endpoint: EndpointConfig, memory: Arc<WorkingFile>) -> Fixture {
    let mut fixture = Fixture::new(endpoint);
    fixture.executor.coordinated = Some(memory);
    fixture.executor.delegated = true;
    fixture.executor.research_workspace = true;
    fixture.executor.permissions = Some(AgentPermissions {
        files: AgentFileAccess::Read,
        browser: false,
        shell: false,
        spawn: false,
    });
    fixture.executor.permission_ceiling = Some(Arc::new(|| Ceiling::Ready(AgentPermissions::FULL)));
    fixture
}

#[tokio::test]
async fn file_memory_keeps_native_tool_outcomes_and_reports_sync_failure_without_replay() {
    let (_temp, notes) = WorkingFile::new(false, true);
    let server = FakeServer::start(vec![
        tool_reply(
            "updated",
            "write",
            json!({"path":notes.path,"content":"Edited locally."}),
        ),
        // Invalid input exercises the failed shell path without a process.
        tool_reply("invalid", "bash", json!({})),
        tool_reply("inspect", "read", json!({"path":notes.path})),
        answer("The changes could not be saved."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    fixture.executor.coordinated = Some(notes.clone());
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    let requests = server.finish().await;
    assert_eq!(
        schema(&requests[0], "agent_spawn")["properties"]["inherit_memory"]["default"],
        false
    );
    assert!(
        requests[1]["messages"]
            .to_string()
            .contains("The tool itself succeeded.")
    );
    assert!(
        requests[2]["messages"]
            .to_string()
            .matches("Notes changed elsewhere.")
            .count()
            >= 2
    );
    assert_eq!(notes.calls.load(Ordering::SeqCst), 3);
    assert_eq!(fs::read_to_string(&notes.path).unwrap(), "Edited locally.");
    let tools = fixture.tools();
    assert_eq!(tools.len(), 3);
    for tool in &tools {
        assert_eq!(tool.state, ToolState::Settled);
        assert_eq!(tool.outcome.as_ref().unwrap().is_error, tool.name != "read");
    }
    let write = tools.iter().find(|tool| tool.name == "write").unwrap();
    let details = &write.outcome.as_ref().unwrap().structured_content;
    assert_eq!(details["memory_sync_failed"], true);
    assert_eq!(details["bytes_written"], "Edited locally.".len());
}

#[tokio::test]
async fn a_prefixed_memory_edit_reports_failed_persistence() {
    let (_temp, notes) = WorkingFile::new(false, true);
    let server = FakeServer::start(vec![
        tool_reply(
            "edit",
            "edit",
            json!({
                "path":format!("@{}", notes.path.display()),
                "edits":[{"oldText":"Initial","newText":"Unsaved"}]
            }),
        ),
        answer("The change was only made locally."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    fixture.executor.coordinated = Some(notes.clone());
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    let requests = server.finish().await;
    assert!(
        requests[1]["messages"]
            .to_string()
            .contains("Notes changed elsewhere.")
    );
    assert_eq!(fs::read_to_string(&notes.path).unwrap(), "Unsaved");
    assert_eq!(notes.calls.load(Ordering::SeqCst), 1);
    let tools = fixture.tools();
    assert_eq!(tools.len(), 1);
    let outcome = tools[0].outcome.as_ref().unwrap();
    assert!(outcome.is_error);
    assert_eq!(outcome.structured_content["memory_sync_failed"], true);
}

#[tokio::test]
async fn private_and_file_restricted_chats_cannot_copy_notes_on_spawn() {
    for private in [true, false] {
        let (_temp, notes) = WorkingFile::new(false, false);
        let server = FakeServer::start(vec![
            tool_reply(
                "spawn",
                "agent_spawn",
                json!({"objective":"Review", "inherit_memory":true}),
            ),
            answer("Stopped."),
        ])
        .await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        fixture.executor.private = private;
        fixture.executor.permissions = Some(if private {
            AgentPermissions::FULL
        } else {
            AgentPermissions {
                files: AgentFileAccess::None,
                shell: false,
                ..AgentPermissions::FULL
            }
        });
        fixture.executor.coordinated = Some(notes.clone());
        assert_eq!(run(&fixture).await, TurnOutcome::Completed);
        for request in server.finish().await {
            assert!(
                schema(&request, "agent_spawn")["properties"]
                    .get("inherit_memory")
                    .is_none()
            );
        }
        assert_eq!(fixture.journal.starts.load(Ordering::SeqCst), 0);
        assert_eq!(notes.calls.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn a_migration_child_can_only_review_its_pinned_file_and_report() {
    let (_temp, notes) = WorkingFile::new(true, false);
    let path = &notes.path;
    let other = path.with_file_name("other");
    fs::write(&other, "untouched").unwrap();
    let server = FakeServer::start(vec![
        silent_tool_reply("outside", "write", json!({"path":other,"content":"bad"})),
        silent_tool_reply(
            "directory",
            "grep",
            json!({"pattern":"secret","path":path.parent().unwrap()}),
        ),
        silent_tool_reply(
            "traversal",
            "read",
            json!({"path":path.with_file_name("./MEMORY.md")}),
        ),
        silent_tool_reply("blob", "read", json!({"path":path,"blob":{}})),
        silent_tool_reply("spawn", "agent_spawn", json!({"objective":"Explore."})),
        silent_tool_reply(
            "question",
            "agent_send",
            json!({"kind":"question","body":"Explore?"}),
        ),
        silent_tool_reply("external", GOTO, json!({})),
        silent_tool_reply(
            "update",
            "write",
            json!({"path":path,"content":"# Decisions"}),
        ),
        silent_tool_reply(
            "replace",
            "edit",
            json!({"path":path,"edits":[{"oldText":"Decisions","newText":"Preferences"}]}),
        ),
        silent_tool_reply("inspect", "read", json!({"path":path})),
        silent_tool_reply("search", "grep", json!({"path":path,"pattern":"Pref"})),
        answer("Done."),
    ])
    .await;
    let mut fixture = reviewer(server.endpoint.clone(), notes.clone());
    let (browser, mcp, extensions) = with_externals(&mut fixture);
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    for request in server.finish().await {
        assert_eq!(
            tool_names(&request),
            names(&[
                "read",
                "write",
                "edit",
                "grep",
                "agent_send",
                "read_history"
            ])
        );
        assert_eq!(
            schema(&request, "agent_send")["properties"]["kind"]["enum"],
            json!(["result"])
        );
        assert!(schema(&request, "read")["properties"].get("blob").is_none());
        assert_eq!(schema(&request, "read")["required"], json!(["path"]));
        assert!(
            !request["tools"]
                .to_string()
                .contains(path.to_str().unwrap())
        );
    }
    assert_eq!(
        (browser.calls(), mcp.calls(), extensions.calls()),
        (0, 0, 0)
    );
    assert_eq!(fixture.journal.starts.load(Ordering::SeqCst), 4);
    assert_eq!(notes.calls.load(Ordering::SeqCst), 4);
    assert_eq!(fs::read_to_string(&other).unwrap(), "untouched");
    assert_eq!(fs::read_to_string(path).unwrap(), "# Preferences");
}

#[tokio::test]
async fn migration_rechecks_the_live_ceiling_even_when_the_research_cap_would_hide_the_change() {
    let (_temp, notes) = WorkingFile::new(true, false);
    let server = FakeServer::start(vec![
        silent_tool_reply(
            "write",
            "write",
            json!({"path":notes.path,"content":"Changed."}),
        ),
        answer("Stopped."),
    ])
    .await;
    let mut fixture = reviewer(server.endpoint.clone(), notes.clone());
    let changed = Arc::new(AtomicBool::new(false));
    let ceiling = changed.clone();
    fixture.executor.permission_ceiling = Some(Arc::new(move || {
        Ceiling::Ready(if ceiling.load(Ordering::SeqCst) {
            NO_SHELL
        } else {
            AgentPermissions::FULL
        })
    }));
    fixture.journal.after_command.lock().unwrap().push_back((
        is_start,
        Box::new(move |_| changed.store(true, Ordering::SeqCst)),
    ));
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    let requests = server.finish().await;
    assert!(tool_names(&requests[0]).contains("write"));
    assert_eq!(tool_names(&requests[1]), names(&["agent_send"]));
    assert_eq!(notes.calls.load(Ordering::SeqCst), 0);
    assert_eq!(fs::read_to_string(&notes.path).unwrap(), "Initial");
    assert_eq!(
        fixture.tools()[0]
            .outcome
            .as_ref()
            .unwrap()
            .structured_content["permission_denied"]["capability"],
        "full_access"
    );
}

#[tokio::test]
async fn migration_uses_the_ordinary_live_tool_filter() {
    let (_temp, notes) = WorkingFile::new(true, false);
    let server = FakeServer::start(vec![
        silent_tool_reply(
            "write",
            "write",
            json!({"path":notes.path,"content":"Changed."}),
        ),
        answer("Stopped."),
    ])
    .await;
    let fixture = reviewer(server.endpoint.clone(), notes.clone());
    save_after(&fixture, is_prepare, cli(&["-xt", "write,edit"]));
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    let requests = server.finish().await;
    assert!(tool_names(&requests[0]).contains("write"));
    assert!(!tool_names(&requests[1]).contains("write"));
    assert!(tool_names(&requests[1]).contains("read"));
    assert_eq!(fixture.journal.starts.load(Ordering::SeqCst), 0);
    assert_eq!(fs::read_to_string(&notes.path).unwrap(), "Initial");
}

#[tokio::test]
async fn an_expired_working_path_cannot_be_recreated_by_a_resumed_write() {
    let (_temp, notes) = WorkingFile::new(false, false);
    let old = tempfile::Builder::new()
        .prefix("quip-memory-")
        .tempdir()
        .unwrap();
    let dir = old.path().canonicalize().unwrap();
    let stale = dir.join("MEMORY.md");
    drop(old);
    let server = FakeServer::start(vec![
        tool_reply("expired", "write", json!({"path":stale,"content":"lost"})),
        tool_reply(
            "prefixed",
            "write",
            json!({"path":format!("@{}", stale.display()),"content":"lost"}),
        ),
        tool_reply(
            "current",
            "write",
            json!({"path":notes.path,"content":"current"}),
        ),
        answer("Done."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    fixture.executor.coordinated = Some(notes.clone());
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    let requests = server.finish().await;
    assert!(
        requests[1]["messages"]
            .to_string()
            .contains("belongs to another turn")
    );
    assert!(
        requests[2]["messages"]
            .to_string()
            .matches("belongs to another turn")
            .count()
            >= 2
    );
    assert!(!dir.exists());
    assert_eq!(fs::read_to_string(&notes.path).unwrap(), "current");
    assert_eq!(notes.calls.load(Ordering::SeqCst), 1);
}
