use super::*;
use quip_runtime::{
    EnvironmentStore, ExecutionConfig, RetryPolicy, Settings, SettingsStore,
    settings::{ExtensionSettings, McpServerSettings},
};
use quip_test_support::{
    bounded::DEFAULT,
    canary::{Canary, SecretScan},
    extension::{ExtensionScript, InvokeBehavior},
    http::WireFault,
    ledger::EffectLedger,
    mcp::{CallBehavior, StdioScript},
    process::assert_gone,
    provider::FakeProvider,
    script, sse,
};
use serde_json::json;
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};

async fn read(stream: &mut BufReader<UnixStream>) -> ServerResponse {
    let mut line = Vec::new();
    bounded(stream.read_until(b'\n', &mut line)).await.unwrap();
    serde_json::from_slice(&line).unwrap()
}

async fn closed(stream: &mut BufReader<UnixStream>) {
    match bounded(stream.fill_buf()).await {
        Ok([]) => {}
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!("expected malformed connection to close, got {other:?}"),
    }
}

#[tokio::test]
async fn malformed_client_frames_affect_only_their_connection() {
    let dirs = RuntimeDirs::new("frames");
    let paths = paths(&dirs);
    let (daemon, mut healthy) = DaemonFixture::start(&paths).await;
    for bytes in [
        b"broken\n".to_vec(),
        b"{\"version\":".to_vec(),
        vec![b'x'; MAX_FRAME_BYTES + 1],
    ] {
        let mut stream =
            BufReader::new(bounded(UnixStream::connect(paths.socket())).await.unwrap());
        let damage = async {
            bounded(stream.get_mut().write_all(&bytes)).await.unwrap();
            let _ = stream.get_mut().shutdown().await;
            closed(&mut stream).await;
        };
        let ((), sequence) = tokio::join!(damage, cursor(&mut healthy));
        assert_eq!(sequence, 0);
    }
    let mut stream = BufReader::new(bounded(UnixStream::connect(paths.socket())).await.unwrap());
    let unknown = CommandId::new();
    let mut bytes = serde_json::to_vec(&serde_json::json!({
        "version": PROTOCOL_VERSION, "request_id": unknown, "action": {"type": "unrecognized"},
    }))
    .unwrap();
    bytes.push(b'\n');
    let valid = CommandId::new();
    bytes.extend(
        serde_json::to_vec(&ClientRequest {
            version: PROTOCOL_VERSION,
            request_id: valid,
            action: ClientAction::Status,
        })
        .unwrap(),
    );
    bytes.extend_from_slice(b"\nbroken\n");
    bounded(stream.get_mut().write_all(&bytes)).await.unwrap();
    let error = read(&mut stream).await;
    assert_eq!(error.request_id, unknown);
    assert_eq!(error.result.unwrap_err().code, ErrorCode::InvalidRequest);
    let status = read(&mut stream).await;
    assert_eq!(status.request_id, valid);
    assert!(matches!(
        status.result,
        Ok(ServerResult::Status { last_event: 0, .. })
    ));
    closed(&mut stream).await;
    assert_eq!(cursor(&mut healthy).await, 0);
    drop(healthy);
    daemon.stop().await;
    consistent(&paths.database());
}

async fn start(
    dirs: &RuntimeDirs,
    provider: &FakeProvider,
    retry: RetryPolicy,
    private: &Canary,
) -> (DaemonFixture, Client, Run) {
    let mut config = ExecutionConfig::qwen(
        &provider.endpoint(),
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    config.retry = retry;
    let (daemon, mut client) =
        DaemonFixture::start_with_execution(&paths(dirs), Some(config)).await;
    let environment = EnvironmentStore::open(&dirs.state)
        .unwrap()
        .save([
            ("HOME".into(), dirs.path().into()),
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("SHELL".into(), "/bin/sh".into()),
            (private.name.as_str().into(), private.value.as_str().into()),
        ])
        .unwrap();
    let session_id = SessionId::new();
    let branch_id = BranchId::new();
    let create = Command::CreateSession {
        id: session_id,
        branch_id,
        parent_id: None,
        cwd: dirs.cwd.to_str().unwrap().into(),
        name: "stream interruption".into(),
        environment: Some(environment),
        tools: None,
    };
    ask(
        &mut client,
        ClientAction::Execute(Box::new(CommandRequest::new(create))),
    )
    .await;
    let run_id = RunId::new();
    let begin = Command::BeginTurn {
        id: run_id,
        session_id,
        branch_id,
        expected_revision: 0,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, "Run the fixture."),
        from_queue: None,
        supersede: None,
    };
    ask(
        &mut client,
        ClientAction::StartTurn(Box::new(CommandRequest::new(begin))),
    )
    .await;
    let run = bounded(async {
        loop {
            let ServerResult::Run(run) = ask(&mut client, ClientAction::GetRun { run_id }).await
            else {
                panic!("expected a run");
            };
            if !matches!(run.state, RunState::Running | RunState::Waiting) {
                break run;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    (daemon, client, run)
}

async fn calls(client: &mut Client, run: &Run) -> Vec<ToolInvocation> {
    let ServerResult::Tools(calls) = ask(
        client,
        ClientAction::ListRunTools {
            run_id: run.id,
            after: None,
            limit: 8,
        },
    )
    .await
    else {
        panic!("expected tool records")
    };
    calls
}

async fn nodes(client: &mut Client, run: &Run) -> Vec<ConversationNode> {
    let ServerResult::Nodes(nodes) = ask(
        client,
        ClientAction::ReadBranch {
            branch_id: run.branch_id,
            before: None,
            limit: 16,
            compact: false,
        },
    )
    .await
    else {
        panic!("expected history")
    };
    nodes
}

#[tokio::test]
async fn provider_reset_after_a_partial_tool_call_never_prepares_a_tool() {
    for retry in [
        RetryPolicy::DISABLED,
        RetryPolicy {
            base_delay_ms: 10,
            max_delay_ms: 40,
            ..RetryPolicy::BASELINE
        },
    ] {
        let dirs = RuntimeDirs::new("reset");
        let count = 1 + retry.ceiling() as usize;
        // Send both complete events, then reset before the final HTTP chunk.
        let reply = sse::partial_tool_then(WireFault::ResetAfter(usize::MAX));
        let provider = FakeProvider::start(vec![reply; count]).await;
        let (daemon, mut client, run) = start(&dirs, &provider, retry, &Canary::new("reset")).await;
        assert_eq!(run.state, RunState::Blocked);
        assert!(calls(&mut client, &run).await.is_empty());
        let history = nodes(&mut client, &run).await;
        let mut failures = 0;
        for node in history {
            if let NodePayload::InterruptedAssistant {
                run_id, content, ..
            } = node.payload
            {
                assert_eq!(run_id, run.id);
                assert!(content.iter().any(
                    |part| matches!(part, ContentBlock::Text {text, ..} if text == "Working")
                ));
                assert!(
                    !content
                        .iter()
                        .any(|part| matches!(part, ContentBlock::ToolCall { .. }))
                );
                failures += 1;
            }
        }
        assert_eq!(failures, count);
        drop(client);
        daemon.stop().await;
        let mut requests = provider.finish().await;
        for body in &mut requests {
            quip_test_support::http::check_request_clock(body);
        }
        assert_eq!(requests.len(), count);
        for req in &requests[1..] {
            assert_eq!(req["messages"], requests[0]["messages"]);
        }
        consistent(&paths(&dirs).database());
    }
}

#[tokio::test]
async fn split_unicode_and_repeated_end_markers_produce_one_answer() {
    let text = "café, 雪 and 🪶";
    for (reply, expected) in [
        (sse::utf8_split_across_chunks(text), text),
        (sse::duplicate_done(), "Completed."),
    ] {
        let dirs = RuntimeDirs::new("chunks");
        let provider = FakeProvider::start(vec![reply]).await;
        let (daemon, mut client, run) = start(
            &dirs,
            &provider,
            RetryPolicy::DISABLED,
            &Canary::new("chunks"),
        )
        .await;
        assert_eq!(run.state, RunState::Completed);
        assert!(calls(&mut client, &run).await.is_empty());
        let mut answers = Vec::new();
        for node in nodes(&mut client, &run).await {
            match node.payload {
                NodePayload::Message(message) if message.role == Role::Assistant => {
                    answers.push(message.content)
                }
                NodePayload::InterruptedAssistant { .. } => panic!("valid answer was interrupted"),
                _ => {}
            }
        }
        assert_eq!(answers, [vec![ContentBlock::text(expected)]]);
        drop(client);
        daemon.stop().await;
        assert_eq!(provider.finish().await.len(), 1);
        consistent(&paths(&dirs).database());
    }
}

const MCP_TOOL: &str = "mcp__notes__save";
const EXT_TOOL: &str = "ext__notes__save";

async fn unknown_call(dirs: &RuntimeDirs, settings: Settings, tool: &str) {
    SettingsStore::open(&dirs.config)
        .unwrap()
        .initialize(settings)
        .unwrap();
    let private = Canary::new("secret");
    let provider = FakeProvider::start(vec![sse::reply_then_tool("once", tool, json!({}))]).await;
    let (daemon, mut client, run) = start(dirs, &provider, RetryPolicy::DISABLED, &private).await;
    assert_eq!(run.state, RunState::Blocked);
    let records = calls(&mut client, &run).await;
    let [call] = records.as_slice() else {
        panic!("expected exactly one invocation")
    };
    assert_eq!(call.state, ToolState::OutcomeUnknown);
    assert!(call.outcome.is_none() && call.result_node_id.is_none());
    // The journal can already show Blocked while the executor is finishing.
    // Retry only that refusal, using the same command ID as an actual client.
    let resume = ClientAction::ResumeTurn(Box::new(CommandRequest::new(Command::ResumeRun {
        run_id: run.id,
        expected_epoch: run.epoch,
    })));
    let error = bounded(async {
        loop {
            match client.request(resume.clone()).await {
                Err(RuntimeError::Remote(error))
                    if error.code == ErrorCode::Busy && error.message == EXECUTOR_FINISHING =>
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(RuntimeError::Remote(error)) => break error,
                other => panic!("unexpected resume response for an unknown effect: {other:?}"),
            }
        }
    })
    .await;
    assert_eq!(error.code, ErrorCode::Conflict);
    assert!(error.message.contains("reconcil"));
    assert_eq!(calls(&mut client, &run).await, records);
    let pid = dirs.cwd.join("pid");
    let pids = script::pids(&pid);
    assert_eq!(pids.len(), 1);
    let ended = pid.clone();
    tokio::task::spawn_blocking(move || assert_gone(&ended, DEFAULT))
        .await
        .unwrap();
    let last_error = if tool == MCP_TOOL {
        let ServerResult::McpStatuses(rows) = ask(&mut client, ClientAction::GetMcpStatus).await
        else {
            panic!("expected MCP status")
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].connected_sessions, 0);
        rows[0].last_error.clone()
    } else {
        let ServerResult::ExtensionStatuses(rows) =
            ask(&mut client, ClientAction::GetExtensionStatus).await
        else {
            panic!("expected extension status")
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].running_sessions, 0);
        rows[0].last_error.clone()
    };
    SecretScan::new()
        .bytes("last error", last_error.unwrap().into_bytes())
        .assert_absent(&[private]);
    if tool == MCP_TOOL {
        // Reconnect the same chat. Discovery must not repeat the uncertain effect.
        let reconnect = ClientAction::Mcp(Box::new(McpSessionRequest {
            session_id: run.session_id,
            action: McpSessionAction::Reconnect {
                server: McpServerRef::Configured("notes".into()),
                expected_attempt: None,
            },
        }));
        ask(&mut client, reconnect).await;
        bounded(async {
            loop {
                let ServerResult::McpStatuses(rows) =
                    ask(&mut client, ClientAction::GetMcpStatus).await
                else {
                    panic!("expected MCP status")
                };
                if rows[0].connected_sessions == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        let restarted = script::pids(&pid);
        assert_eq!(restarted.len(), 2);
        assert_ne!(restarted[1], pids[0]);
    }
    drop(client);
    daemon.stop().await;
    assert_eq!(provider.finish().await.len(), 1);
    assert_eq!(EffectLedger::new(dirs.cwd.join("effects")).count("save"), 1);
    consistent(&paths(dirs).database());
}

#[tokio::test]
async fn malformed_mcp_output_during_a_call_is_never_replayed() {
    for fault in [
        CallBehavior::TruncatedLine,
        // The transport ignores an invalid line and keeps reading. Close
        // after the bad reply to exercise a lost connection after dispatch.
        CallBehavior::CloseAfter(Box::new(CallBehavior::NonJson)),
        CallBehavior::CloseAfter(Box::new(CallBehavior::Oversized(4 * 1024 * 1024))),
        CallBehavior::Exit(4),
    ] {
        let dirs = RuntimeDirs::new("stdio");
        let (executable, args) = StdioScript::new("notes")
            .tool("save", json!({"type": "object"}))
            .on_call("save", fault)
            .pid_file(dirs.cwd.join("pid"))
            .ledger(dirs.cwd.join("effects"))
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
        unknown_call(&dirs, settings, MCP_TOOL).await;
    }
}

fn extension_settings(dirs: &RuntimeDirs, script: ExtensionScript) -> Settings {
    let (executable, args) = script
        .pid_file(dirs.cwd.join("pid"))
        .ledger(dirs.cwd.join("effects"))
        .command();
    let mut extension = ExtensionSettings::new(executable);
    extension.enabled = true;
    extension.timeout_seconds = 3;
    extension.args = args;
    let mut settings = Settings::default();
    settings.extensions.insert("notes", extension);
    settings
}

fn notes() -> ExtensionScript {
    ExtensionScript::new("notes").tool("save", json!({"type":"object"}))
}

#[tokio::test]
async fn a_failed_extension_handshake_is_a_known_refusal_before_dispatch() {
    let dirs = RuntimeDirs::new("hello");
    let settings = extension_settings(&dirs, notes().protocol(7));
    SettingsStore::open(&dirs.config)
        .unwrap()
        .initialize(settings)
        .unwrap();
    let provider = FakeProvider::start(vec![
        sse::reply_then_tool("guessed", EXT_TOOL, json!({})),
        sse::answer("Done."),
    ])
    .await;
    let (daemon, mut client, run) = start(
        &dirs,
        &provider,
        RetryPolicy::DISABLED,
        &Canary::new("hello"),
    )
    .await;
    assert_eq!(run.state, RunState::Completed);
    let records = calls(&mut client, &run).await;
    let [record] = records.as_slice() else {
        panic!("expected one refusal")
    };
    assert_eq!(record.state, ToolState::Settled);
    assert!(record.outcome.as_ref().unwrap().is_error);
    drop(client);
    daemon.stop().await;
    let requests = provider.finish().await;
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|tool| tool["function"]["name"] != EXT_TOOL)
    );
    assert!(!script::pids(&dirs.cwd.join("pid")).is_empty());
    assert_eq!(EffectLedger::new(dirs.cwd.join("effects")).count("save"), 0);
    consistent(&paths(&dirs).database());
}

#[tokio::test]
async fn malformed_extension_frames_after_start_are_unknown_and_never_replayed() {
    for fault in [
        InvokeBehavior::Oversized(quip_tools::extension::MAX_FRAME_BYTES),
        InvokeBehavior::WrongId,
        InvokeBehavior::Exit(4),
    ] {
        let dirs = RuntimeDirs::new("ext");
        let settings = extension_settings(&dirs, notes().on_invoke("save", fault));
        unknown_call(&dirs, settings, EXT_TOOL).await;
    }
}
