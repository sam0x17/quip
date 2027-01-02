//! A real daemon must never repeat a native effect across a crash.
use super::{
    journal::{client, receipt},
    *,
};
use quip_runtime::{Client, RuntimeError};
use quip_test_support::{
    bounded::bounded,
    fault::{Action, FaultPlan, wait_reached},
    http::{Reply, WireFault, check_request_clock},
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
        from_queue: None,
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

pub(super) async fn launch<'a>(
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
    sse::reply_then_tool("call_once", "bash", json!({"command":command}))
}

pub(super) fn refused_resume(dirs: &RuntimeDirs, run_id: RunId) -> String {
    let result = run(cli(dirs).args(["run", "resume", &run_id.to_string()]), &[]);
    assert!(!result.status.success(), "{result:?}");
    let hint = String::from_utf8(result.stderr).unwrap();
    assert!(hint.contains("reconcil"), "{hint}");
    hint
}

pub(super) fn reconcile(dirs: &RuntimeDirs, call: &ToolInvocation, outcome: &str) {
    let receipt: serde_json::Value = serde_json::from_slice(&success(
        cli(dirs).args([
            "run",
            "reconcile-effect",
            &call.run_id.to_string(),
            &call.id.to_string(),
            outcome,
        ]),
        &[],
    ))
    .unwrap();
    let settled = &receipt["result"]["data"];
    assert_eq!(settled["id"], json!(call.id));
    assert_eq!(settled["state"], "settled");
    assert_eq!(settled["outcome"]["is_error"], outcome == "failed");
}

fn assert_listed(dirs: &RuntimeDirs, call: &ToolInvocation, process_state: Option<&str>) {
    let listed: serde_json::Value = serde_json::from_slice(&success(
        cli(dirs).args([
            "run",
            "uncertain-effects",
            "--session",
            &call.session_id.to_string(),
        ]),
        &[],
    ))
    .unwrap();
    let mut expected = json!(call);
    expected["process_state"] = json!(process_state);
    assert_eq!(listed, json!([expected]));
}

#[tokio::test]
async fn sigkill_during_a_running_shell_marks_outcome_unknown_and_never_reruns() {
    use quip_test_support::{bounded::eventually, process::assert_gone};
    use std::fs;

    let dirs = RuntimeDirs::new("running-shell");
    let ledger = dirs.cwd.join("effects");
    let armed = dirs.cwd.join("armed");
    let provider = FakeProvider::start(vec![
        sse::reply_then_tool(
            "write",
            "bash",
            json!({
                "command": "printf x >> effects; echo $$ > armed; sleep 3; printf y >> effects"
            }),
        ),
        sse::answer("Verified."),
    ])
    .await;
    let mut service = launch(&dirs, &provider, None).await;
    let original = start(&dirs, &mut client(&dirs).await).await;
    eventually("shell wrote its PID", DEFAULT, || {
        fs::read_to_string(&armed).is_ok_and(|pid| pid.ends_with('\n'))
    })
    .await;
    assert_eq!(fs::read(&ledger).unwrap(), b"x");
    service.sigkill();
    // Even a command that writes nothing to its closed output pipe must
    // stop. Observe beyond its scheduled second write.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(fs::read(&ledger).unwrap(), b"x");
    assert_gone(&armed, DEFAULT);

    let mut restarted = launch(&dirs, &provider, None).await;
    let mut rpc = client(&dirs).await;
    let call = blocked(&mut rpc, &original).await;
    assert_eq!(call.name, "bash");
    assert_eq!(
        call.process.as_ref().unwrap().pid.to_string(),
        fs::read_to_string(armed).unwrap().trim()
    );
    assert_listed(&dirs, &call, Some("exited"));
    refused_resume(&dirs, original.id);
    assert_eq!(provider.request_bodies().len(), 1);
    reconcile(&dirs, &call, "failed");
    success(
        cli(&dirs).args(["run", "resume", &original.id.to_string()]),
        &[],
    );
    completed(&mut rpc, original.id).await;
    let settled = tools(&mut rpc, original.id).await;
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0].id, call.id);
    assert_eq!(settled[0].state, ToolState::Settled);
    restarted.sigkill();
    let requests = provider.finish().await;
    assert_eq!(requests.len(), 2);
    let text = "The user checked this call and recorded that it failed.";
    assert_eq!(requests[1]["messages"].to_string().matches(text).count(), 1);
    assert_eq!(fs::read(ledger).unwrap(), b"x");
    consistent(&dirs.state.join("journal.sqlite3"));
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
    assert_listed(&dirs, &call, None);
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
    // Recovery builds a new request. Only its clock may differ in the tool result.
    let results = |mut body: serde_json::Value| {
        check_request_clock(&mut body);
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "tool")
            .cloned()
            .collect::<Vec<_>>()
    };
    let recorded = results(before);
    assert_eq!(recorded.len(), 1);
    assert!(
        recorded[0]["content"]
            .to_string()
            .contains("fixture result")
    );
    assert_eq!(results(after), recorded);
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
        sse::reply_then_tool("write_once", "mcp__notes__write_note", json!({})),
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
