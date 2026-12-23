use super::*;
use quip_runtime::{EnvironmentStore, ExecutionConfig};
use quip_test_support::{pid::ScriptedInspector, process::PidHolder, provider::FakeProvider};
use quip_tools::process::{ProcessInspector, SystemInspector};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{fs, os::unix::fs::PermissionsExt, sync::Arc};

async fn execute(client: &mut Client, command: Command) -> CommandResult {
    let action = ClientAction::Execute(Box::new(CommandRequest::new(command)));
    let ServerResult::Command(outcome) = ask(client, action).await else {
        panic!("expected command receipt");
    };
    outcome.result
}

#[tokio::test]
async fn restart_reports_a_reused_pid_for_a_bound_workspace_and_never_signals_it() {
    let dirs = RuntimeDirs::new("bound-pid");
    let paths = paths(&dirs);
    let mut holder = PidHolder::spawn(dirs.path().join("holder.pid"));
    let system = SystemInspector::default();
    let current = system.identity(holder.pid()).unwrap().unwrap();
    let recorded = ProcessIdentity {
        start_identity: "earlier start".into(),
        process_group: Some(holder.pid()),
        ..current.clone()
    };
    let (daemon, mut client) = DaemonFixture::start(&paths).await;
    let environment = EnvironmentStore::open(&dirs.state)
        .unwrap()
        .save([("HOME".into(), dirs.path().into())])
        .unwrap();
    let session_id = SessionId::new();
    let branch_id = BranchId::new();
    execute(
        &mut client,
        Command::CreateSession {
            id: session_id,
            branch_id,
            parent_id: None,
            cwd: dirs.cwd.to_str().unwrap().into(),
            name: "interrupted workspace".into(),
            environment: Some(environment),
            tools: None,
        },
    )
    .await;
    let run_id = RunId::new();
    let CommandResult::Run(run) = execute(
        &mut client,
        Command::BeginRun {
            id: run_id,
            session_id,
            branch_id,
        },
    )
    .await
    else {
        panic!("expected run");
    };
    let lease = run.lease();
    let id = ToolInvocationId::new();
    let args = AgentSpawnArgs {
        inherit_memory: false,
        context: None,
        effort: None,
        reason: None,
        name: None,
        objective: "create a branch".into(),
        model: None,
        workspace: Some(AgentWorkspaceChoice::Worktree),
        permissions: None,
    };
    execute(
        &mut client,
        Command::PrepareTool {
            lease,
            id,
            call_id: id.to_string(),
            name: "agent_spawn".into(),
            arguments: json!(args),
            effect: EffectKind::Mutating,
        },
    )
    .await;
    execute(&mut client, Command::StartTool { lease, id }).await;

    // Capture the point after the Git process was bound but before the
    // operation was confirmed. No Git command actually runs in this test.
    let child = SessionId(id.0);
    let intent = (session_id, Some((lease, id)), ("spawn", child, &args));
    let fingerprint = Sha256::digest(serde_json::to_vec(&intent).unwrap())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let workspace = dirs.state.join("agent-workspaces");
    let receipts = workspace.join("receipts");
    fs::create_dir_all(&receipts).unwrap();
    for directory in [&workspace, &receipts] {
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let receipt = receipts.join(format!("{id}.json"));
    let bytes = serde_json::to_vec(&json!({
        "fingerprint": fingerprint,
        "plan": {"kind": "create", "data": {
            "directory": workspace.join("worktrees").join(child.to_string()),
            "branch": format!("quip/{child}"), "base_commit": "a".repeat(40)
        }},
        "phase": {"kind": "bound", "data": recorded}
    }))
    .unwrap();
    fs::write(&receipt, &bytes).unwrap();
    fs::set_permissions(&receipt, fs::Permissions::from_mode(0o600)).unwrap();
    execute(
        &mut client,
        Command::BindToolProcess {
            lease,
            id,
            process: recorded.clone(),
        },
    )
    .await;
    drop(client);
    daemon.stop().await;

    let provider = FakeProvider::start(vec![]).await;
    let inspector = Arc::new(ScriptedInspector::new(current.clone()));
    let mut config = ExecutionConfig::qwen(
        &provider.endpoint(),
        "fixture",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    config.process_inspector = inspector.clone();
    let (daemon, mut client) = DaemonFixture::start_with_execution(&paths, Some(config)).await;
    let ServerResult::Run(run) = ask(&mut client, ClientAction::GetRun { run_id }).await else {
        panic!("expected recovered run");
    };
    assert_eq!(run.state, RunState::Blocked);
    assert_eq!(run.reason.as_deref(), Some("tool_outcome_unknown"));
    let before = cursor(&mut client).await;
    let resume = |expected_epoch| {
        ClientAction::ResumeTurn(Box::new(CommandRequest::new(Command::ResumeRun {
            run_id,
            expected_epoch,
        })))
    };

    // A stale lease and a receipt that disagrees with the journal both
    // reject the resume without inspecting somebody else's process.
    let Err(RuntimeError::Remote(stale)) = bounded(client.request(resume(lease.epoch))).await
    else {
        panic!("expected stale lease refusal");
    };
    assert_eq!(stale.code, ErrorCode::Conflict);
    let mut mismatch: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    mismatch["phase"]["data"]["start_identity"] = json!("different process");
    fs::write(&receipt, serde_json::to_vec(&mismatch).unwrap()).unwrap();
    let Err(RuntimeError::Remote(unverified)) = bounded(client.request(resume(run.epoch))).await
    else {
        panic!("expected unverified process refusal");
    };
    assert_eq!(unverified.code, ErrorCode::Conflict);
    assert!(!unverified.message.contains("Recorded process"));
    assert!(inspector.inspected().is_empty());
    fs::write(&receipt, &bytes).unwrap();

    let Err(RuntimeError::Remote(error)) = bounded(client.request(resume(run.epoch))).await else {
        panic!("resume should require reconciliation");
    };
    assert_eq!(error.code, ErrorCode::Conflict);
    assert!(
        error.message.contains("PID reused by another process"),
        "{error:?}"
    );
    assert!(
        error
            .message
            .contains(&format!("Recorded process {} (", holder.pid()))
    );
    assert_eq!(inspector.inspected(), [holder.pid()]);
    assert_eq!(cursor(&mut client).await, before);
    let unknown = bounded(client.unknown_tools(session_id)).await.unwrap();
    assert_eq!(unknown.len(), 1);
    assert_eq!(unknown[0].id, id);
    assert_eq!(unknown[0].process.as_ref(), Some(&recorded));
    assert_eq!(unknown[0].state, ToolState::OutcomeUnknown);
    assert!(unknown[0].outcome.is_none());
    drop(client);
    daemon.stop().await;
    assert!(provider.finish().await.is_empty());
    assert!(holder.alive());
    assert_eq!(system.identity(holder.pid()).unwrap(), Some(current));
    assert_eq!(fs::read(receipt).unwrap(), bytes);
    assert!(!workspace.join("worktrees").exists());
    consistent(&paths.database());
}
