//! A real daemon must never repeat a native effect across a crash.
use super::{
    journal::{client, receipt},
    *,
};
use quip_runtime::{Client, RuntimeError};
use quip_test_support::{
    bounded::bounded,
    fault::{Action, FaultPlan, wait_reached},
    http::{Reply, WireFault},
    ledger::EffectLedger,
    provider::FakeProvider,
    sse,
    store_oracle::consistent,
};
use quip_types::{
    ClientAction, Command, CommandRequest, CommandResult, ErrorCode, Message, NodeId, NodePayload,
    Role, Run, RunId, RunState, ServerResult, ToolInvocation, ToolState,
};
use serde_json::json;
use std::{sync::Arc, time::Duration};

pub(super) async fn start(dirs: &RuntimeDirs, rpc: &mut Client) -> Run {
    let chat = new_chat(dirs);
    let begin = CommandRequest::new(Command::BeginTurn {
        id: RunId::new(),
        session_id: chat.id,
        branch_id: chat.active_branch,
        expected_revision: 0,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, "Run the fixture tool once."),
        supersede: None,
    });
    let CommandResult::Run(run) = receipt(rpc, ClientAction::StartTurn(Box::new(begin)))
        .await
        .result
    else {
        panic!("turn did not start")
    };
    run
}

pub(super) async fn get_run(rpc: &mut Client, run_id: RunId) -> Run {
    let ServerResult::Run(run) = bounded(rpc.request(ClientAction::GetRun { run_id }))
        .await
        .unwrap()
    else {
        panic!("expected run")
    };
    run
}

pub(super) async fn tools(rpc: &mut Client, run_id: RunId) -> Vec<ToolInvocation> {
    let ServerResult::Tools(tools) = bounded(rpc.request(ClientAction::ListRunTools {
        run_id,
        after: None,
        limit: 8,
    }))
    .await
    .unwrap() else {
        panic!("expected tools")
    };
    tools
}

pub(super) fn resume(run: &Run) -> ClientAction {
    ClientAction::ResumeTurn(Box::new(CommandRequest::new(Command::ResumeRun {
        run_id: run.id,
        expected_epoch: run.epoch,
    })))
}

async fn blocked(rpc: &mut Client, previous: &Run) -> ToolInvocation {
    let run = get_run(rpc, previous.id).await;
    assert_eq!(run.state, RunState::Blocked);
    assert_eq!(run.epoch, previous.epoch + 1);
    assert_eq!(run.reason.as_deref(), Some("tool_outcome_unknown"));
    let RuntimeError::Remote(error) = bounded(rpc.request(resume(&run))).await.unwrap_err() else {
        panic!("expected refusal")
    };
    assert_eq!(error.code, ErrorCode::Conflict);
    assert!(error.message.contains("reconcil"), "{error}");
    let mut calls = tools(rpc, previous.id).await;
    assert_eq!(calls.len(), 1);
    let call = calls.pop().unwrap();
    assert_eq!(call.state, ToolState::OutcomeUnknown);
    assert_eq!(call.result_node_id, None);
    call
}

pub(super) async fn completed(rpc: &mut Client, id: RunId) {
    bounded(async {
        loop {
            let run = get_run(rpc, id).await;
            if !matches!(run.state, RunState::Running | RunState::Waiting) {
                assert_eq!(run.state, RunState::Completed, "{:?}", run.reason);
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

async fn launch<'a>(
    dirs: &'a RuntimeDirs,
    provider: &FakeProvider,
    fault: Option<&FaultPlan>,
) -> ProcessDaemon<'a> {
    let mut service = ProcessDaemon::spawn(
        Path::new(QUIP),
        dirs,
        &[],
        &["--endpoint", &provider.endpoint()],
        fault,
    );
    service.ready().await;
    service
}

fn append(ledger: &EffectLedger) -> Reply {
    let command = format!(
        "{} && printf 'fixture result'",
        ledger.shell_append("effect")
    );
    sse::tool("call_once", "bash", json!({"command":command}))
}

#[tokio::test]
async fn sigkill_after_the_start_commit_never_spawns() {
    let dirs = RuntimeDirs::new("before-dispatch");
    let ledger = EffectLedger::new(dirs.cwd.join("effects"));
    let provider = FakeProvider::start(vec![append(&ledger)]).await;
    let point = "tool.dispatch.after_start";
    let plan = FaultPlan::new()
        .daemon(point, Action::Pause)
        .markers(dirs.path());
    let mut service = launch(&dirs, &provider, Some(&plan)).await;
    let run = start(&dirs, &mut client(&dirs).await).await;
    assert_eq!(
        wait_reached(dirs.path(), point, DEFAULT).await,
        service.id()
    );
    service.sigkill();
    let mut restarted = launch(&dirs, &provider, None).await;
    let call = blocked(&mut client(&dirs).await, &run).await;
    assert_eq!(call.process, None);
    assert_eq!(call.name, "bash");
    restarted.sigkill();
    assert!(ledger.entries().is_empty());
    assert_eq!(provider.finish().await.len(), 1);
    consistent(&dirs.state.join("journal.sqlite3"));
}

#[tokio::test]
async fn sigkill_after_settlement_replays_the_result_without_rerunning_the_tool() {
    let dirs = RuntimeDirs::new("after-tool");
    let ledger = EffectLedger::new(dirs.cwd.join("effects"));
    let hold = Reply::sse(vec![]).with_fault(WireFault::HoldBeforeReply(Arc::default()));
    let provider = FakeProvider::start(vec![append(&ledger), hold, sse::answer("finished")]).await;
    let mut service = launch(&dirs, &provider, None).await;
    let mut rpc = client(&dirs).await;
    let run = start(&dirs, &mut rpc).await;
    let before = provider.wait_for_request(2).await;
    let original = tools(&mut rpc, run.id).await;
    assert_eq!(original.len(), 1);
    assert_eq!(original[0].state, ToolState::Settled);
    assert!(original[0].result_node_id.is_some());
    assert_eq!(ledger.entries(), ["effect"]);
    service.sigkill();
    drop(rpc);
    let mut restarted = launch(&dirs, &provider, None).await;
    let mut rpc = client(&dirs).await;
    let interrupted = get_run(&mut rpc, run.id).await;
    assert_eq!(interrupted.state, RunState::Interrupted);
    assert_eq!(interrupted.epoch, run.epoch + 1);
    receipt(&mut rpc, resume(&interrupted)).await;
    let after = provider.wait_for_request(3).await;
    completed(&mut rpc, run.id).await;
    let results = |body: &serde_json::Value| {
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "tool")
            .cloned()
            .collect::<Vec<_>>()
    };
    let recorded = results(&before);
    assert_eq!(recorded.len(), 1);
    assert!(
        recorded[0]["content"]
            .to_string()
            .contains("fixture result")
    );
    assert_eq!(results(&after), recorded);
    assert_eq!(tools(&mut rpc, run.id).await, original);
    let nodes = history(&mut rpc, run.branch_id).await;
    let assistants: Vec<_> = nodes
        .iter()
        .filter(|n| matches!(&n.payload, NodePayload::Message(m) if m.role == Role::Assistant))
        .collect();
    assert_eq!(
        assistants.len(),
        2,
        "one assistant node per completed generation"
    );
    let result_id = original[0].result_node_id.unwrap();
    let pos = |id| nodes.iter().position(|n| n.id == id).unwrap();
    assert!(pos(assistants[0].id) < pos(result_id));
    assert!(pos(result_id) < pos(assistants[1].id));
    restarted.sigkill();
    assert_eq!(ledger.entries(), ["effect"]);
    assert_eq!(provider.finish().await.len(), 3);
    consistent(&dirs.state.join("journal.sqlite3"));
}

#[tokio::test]
async fn sigkill_during_an_mcp_call_is_unknown_and_the_old_server_exits() {
    use quip_runtime::{Settings, SettingsStore, settings::McpServerSettings};
    use quip_test_support::{
        bounded::eventually,
        mcp::{CallBehavior, StdioScript},
        process::assert_gone,
        script,
    };
    use quip_types::{ContentBlock, ToolOutcome};
    let dirs = RuntimeDirs::new("mcp-dispatch");
    let ledger = EffectLedger::new(dirs.cwd.join("effects"));
    let pids = dirs.cwd.join("servers");
    // A distinct second operation makes an accidental replay observable,
    // including a replay sent to the replacement server.
    let (executable, args) = StdioScript::new("notes")
        .tool("write_note", json!({"type":"object"}))
        .tool("read_note", json!({"type":"object"}))
        .on_call("write_note", CallBehavior::Hang)
        .on_call(
            "read_note",
            CallBehavior::Text("read after recovery".into()),
        )
        .ledger(&ledger.path)
        .pid_file(&pids)
        .command();
    let mut settings = Settings::default();
    settings.mcp.servers.insert(
        "notes".into(),
        McpServerSettings::Stdio {
            enabled: true,
            executable,
            args,
            cwd: dirs.cwd.clone(),
            inherit_environment: None,
            connection_scope: Default::default(),
        },
    );
    SettingsStore::open(&dirs.config)
        .unwrap()
        .initialize(settings)
        .unwrap();
    let provider = FakeProvider::start(vec![
        sse::tool("write_once", "mcp__notes__write_note", json!({})),
        sse::tool("check_note", "mcp__notes__read_note", json!({})),
        sse::answer("done"),
    ])
    .await;
    let mut service = launch(&dirs, &provider, None).await;
    let run = start(&dirs, &mut client(&dirs).await).await;
    eventually("the server received the write", DEFAULT, || {
        ledger.entries() == ["write_note"]
    })
    .await;
    let original = script::pids(&pids);
    assert_eq!(original.len(), 1);
    service.sigkill();
    assert_gone(&pids, Duration::from_secs(2));
    let mut restarted = launch(&dirs, &provider, None).await;
    let mut rpc = client(&dirs).await;
    let call = blocked(&mut rpc, &run).await;
    assert_eq!(call.name, "mcp__notes__write_note");
    assert_eq!(ledger.entries(), ["write_note"]);
    let recovered = Command::ReconcileTool {
        id: call.id,
        outcome: ToolOutcome {
            content: vec![ContentBlock::text("verified note already exists")],
            is_error: false,
            structured_content: serde_json::Value::Null,
        },
    };
    receipt(
        &mut rpc,
        ClientAction::Execute(Box::new(CommandRequest::new(recovered))),
    )
    .await;
    let ready = get_run(&mut rpc, run.id).await;
    receipt(&mut rpc, resume(&ready)).await;
    completed(&mut rpc, run.id).await;
    let calls = tools(&mut rpc, run.id).await;
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|t| t.state == ToolState::Settled));
    assert_eq!(ledger.entries(), ["write_note", "read_note"]);
    let servers = script::pids(&pids);
    assert_eq!(servers.len(), 2);
    assert_ne!(servers[0], servers[1]);
    restarted.sigkill();
    let last = dirs.cwd.join("replacement");
    std::fs::write(&last, servers[1].to_string()).unwrap();
    assert_gone(&last, Duration::from_secs(2));
    let requests = provider.finish().await;
    assert_eq!(requests.len(), 3);
    assert!(
        requests[1]["messages"]
            .to_string()
            .contains("verified note already exists")
    );
    assert!(
        requests[2]["messages"]
            .to_string()
            .contains("read after recovery")
    );
    consistent(&dirs.state.join("journal.sqlite3"));
}

#[tokio::test]
async fn sigkill_after_the_final_answer_does_not_repeat_generation() {
    let dirs = RuntimeDirs::new("after-answer");
    let provider = FakeProvider::start(vec![sse::answer("Already answered.")]).await;
    let point = "journal.commit.before";
    let plan = FaultPlan::new()
        .daemon(&format!("{point}/input.advance"), Action::Pause)
        .markers(dirs.path());
    let mut service = launch(&dirs, &provider, Some(&plan)).await;
    let run = start(&dirs, &mut client(&dirs).await).await;
    assert_eq!(
        wait_reached(dirs.path(), point, DEFAULT).await,
        service.id()
    );
    assert_eq!(provider.request_bodies().len(), 1);
    service.sigkill();

    let mut restarted = launch(&dirs, &provider, None).await;
    let mut rpc = client(&dirs).await;
    let interrupted = get_run(&mut rpc, run.id).await;
    assert_eq!(interrupted.state, RunState::Interrupted);
    assert_eq!(interrupted.epoch, run.epoch + 1);
    assert_eq!(interrupted.reason.as_deref(), Some("daemon_interrupted"));
    let before = history(&mut rpc, run.branch_id).await;
    let answers: Vec<_> = before
        .iter()
        .filter_map(|node| match &node.payload {
            NodePayload::Message(message) if message.role == Role::Assistant => {
                Some((node.id, message))
            }
            _ => None,
        })
        .collect();
    assert_eq!(answers.len(), 1);
    assert_eq!(interrupted.final_response, Some(answers[0].0));
    assert_eq!(
        answers[0].1.content,
        Message::text(Role::Assistant, "Already answered.").content
    );
    receipt(&mut rpc, resume(&interrupted)).await;
    completed(&mut rpc, run.id).await;
    assert_eq!(history(&mut rpc, run.branch_id).await, before);
    restarted.sigkill();
    assert_eq!(provider.finish().await.len(), 1);
    consistent(&dirs.state.join("journal.sqlite3"));
}
