use super::*;
use quip_runtime::{
    CredentialMode, ExecutionSettings, ExternalQwenSettings, Settings, SettingsStore,
    settings::McpServerSettings,
};

const NOTE_TOOL: &str = "mcp__notes__write_note";
const STORED: &str = "saved by configured MCP";
const DISABLED: &str = "MCP server is disabled in global settings.";

// This deterministic server captures its own calls so a refusal cannot pass by
// returning a plausible-looking tool result after dispatch.
const SERVER: &str = r#"
test -z "${PRIVATE_TEST_VALUE+sent}" || exit 9
printf '%s\n' "$$" >> process-ids
while IFS= read -r line; do
    field=${line#*\"id\":}
    id=${field%%[!0-9]*}
    case "$line" in
      *'"method":"initialize"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"notes","version":"1"}}}\n' "$id";;
      *'"method":"tools/list"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"write_note","inputSchema":{"type":"object"}}]}}\n' "$id";;
      *'"method":"tools/call"'*)
        printf '%s\n' "$QUIP_MCP_LABEL" >> notes-calls
        test "$QUIP_MCP_LABEL" != disconnect || exit 4
        printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"saved by configured MCP"}],"structuredContent":{"source":"configured fixture"}}}\n' "$id";;
    esac
done
"#;

fn initialize(fixture: &Fixture) -> (SettingsStore, quip_runtime::SettingsSnapshot) {
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let mut settings = Settings::default();
    settings.mcp.servers.insert(
        "notes".into(),
        McpServerSettings::Stdio {
            enabled: true,
            executable: "/bin/sh".into(),
            args: vec!["-c".into(), SERVER.into()],
            cwd: fixture.cwd.clone(),
            inherit_environment: Some(vec!["QUIP_MCP_LABEL".into()]),
        },
    );
    let snapshot = store.initialize(settings).unwrap();
    (store, snapshot)
}

async fn chat(fixture: &Fixture, client: &mut Client, label: &str) -> Session {
    fixture
        .session_with_environment(
            client,
            vec![
                ("SHELL".into(), "/bin/sh".into()),
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("QUIP_MCP_LABEL".into(), label.into()),
                ("PRIVATE_TEST_VALUE".into(), "PRIVATE_DO_NOT_INHERIT".into()),
            ],
        )
        .await
}

async fn start_turn(client: &mut Client, session: &Session) -> Run {
    let accepted = command(
        ask(
            client,
            ClientAction::StartTurn(Box::new(prompt(session, 0))),
        )
        .await,
    );
    receipt_run(&accepted)
}

fn has_tool(request: &Value) -> bool {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["function"]["name"] == NOTE_TOOL)
}

fn model_saw(request: &Value, text: &str) -> bool {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|message| {
            message["role"] == "tool"
                && message["content"]
                    .as_str()
                    .is_some_and(|content| content.contains(text))
        })
}

fn outcome_contains(tool: &ToolInvocation, text: &str) -> bool {
    tool.outcome.as_ref().is_some_and(|result| {
        result
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Text { text: body } if body.contains(text)))
    })
}

async fn statuses(client: &mut Client) -> Vec<McpServerStatus> {
    let ServerResult::McpStatuses(statuses) = ask(client, ClientAction::GetMcpStatus).await else {
        panic!("expected configured MCP server status");
    };
    statuses
}

#[tokio::test]
async fn configured_mcp_journals_results_and_fences_advertised_tools_after_disable() {
    let fixture = Fixture::new();
    let (store, original) = initialize(&fixture);
    let (provider, endpoint) = listener().await;
    let (advertised, advertised_ready) = oneshot::channel();
    let (disabled, disabled_ready) = oneshot::channel();
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let (mut stream, first) = request(&provider).await;
        assert!(has_tool(&first));
        reply(&mut stream, &tool("saved", NOTE_TOOL, json!({}))).await;

        let (mut stream, second) = request(&provider).await;
        assert!(has_tool(&second));
        assert!(model_saw(&second, STORED));
        assert!(model_saw(&second, "configured fixture"));
        advertised.send(()).unwrap();
        bounded(disabled_ready).await.unwrap();
        reply(&mut stream, &tool("stale", NOTE_TOOL, json!({}))).await;

        let (mut stream, third) = request(&provider).await;
        assert!(!has_tool(&third));
        assert!(model_saw(&third, DISABLED));
        reply(
            &mut stream,
            &(delta(json!({"content":"Done."}), json!("stop")) + "data: [DONE]\n\n"),
        )
        .await;

        let (mut stream, fourth) = request(&provider).await;
        assert!(has_tool(&fourth));
        reply(&mut stream, &tool("second-chat", NOTE_TOOL, json!({}))).await;
        let (mut stream, fifth) = request(&provider).await;
        assert!(model_saw(&fifth, STORED));
        reply(
            &mut stream,
            &(delta(json!({"content":"Done."}), json!("stop")) + "data: [DONE]\n\n"),
        )
        .await;
        vec![first, second, third, fourth, fifth]
    })));

    let (daemon, mut client) = fixture.start(&endpoint).await;
    assert_eq!(statuses(&mut client).await[0].connected_sessions, 0);
    assert!(!fixture.cwd.join("process-ids").exists());
    let first_chat = chat(&fixture, &mut client, "chat-one").await;
    let run = start_turn(&mut client, &first_chat).await;
    bounded(advertised_ready).await.unwrap();
    assert_eq!(statuses(&mut client).await[0].connected_sessions, 1);
    let mut settings = original.settings;
    settings
        .mcp
        .servers
        .get_mut("notes")
        .unwrap()
        .set_enabled(false);
    let snapshot = store.update(&original.stamp, settings).unwrap();
    assert!(!statuses(&mut client).await[0].enabled);
    disabled.send(()).unwrap();

    let completed = finished_run(&mut client, run.id).await;
    assert_eq!(
        completed.state,
        RunState::Completed,
        "{:?}",
        completed.reason
    );
    let tools = invocations(&mut client, run.id).await;
    assert_eq!(tools.len(), 2);
    assert!(
        tools
            .iter()
            .any(|tool| tool.state == ToolState::Settled && outcome_contains(tool, STORED))
    );
    assert!(
        tools
            .iter()
            .any(|tool| tool.state == ToolState::Settled && outcome_contains(tool, DISABLED))
    );
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("notes-calls")).unwrap(),
        "chat-one\n"
    );

    let mut settings = snapshot.settings;
    settings
        .mcp
        .servers
        .get_mut("notes")
        .unwrap()
        .set_enabled(true);
    store.update(&snapshot.stamp, settings).unwrap();
    let second_chat = chat(&fixture, &mut client, "chat-two").await;
    let run = start_turn(&mut client, &second_chat).await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    provider.finish().await;
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("notes-calls")).unwrap(),
        "chat-one\nchat-two\n"
    );
    let ids = fs::read_to_string(fixture.cwd.join("process-ids")).unwrap();
    let ids: Vec<_> = ids.lines().collect();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
    daemon.stop().await;
    let (daemon, mut client) = fixture.start_config(None).await;
    assert_eq!(invocations(&mut client, tools[0].run_id).await, tools);
    daemon.stop().await;
}

#[tokio::test]
async fn lost_mcp_result_requires_reconciliation_without_repeating_the_call() {
    let fixture = Fixture::new();
    initialize(&fixture);
    let (provider, endpoint) = listener().await;
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let (mut stream, first) = request(&provider).await;
        reply(&mut stream, &tool("lost", NOTE_TOOL, json!({}))).await;
        vec![first]
    })));
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = chat(&fixture, &mut client, "disconnect").await;
    let run = start_turn(&mut client, &session).await;
    let outcome = finished_run(&mut client, run.id).await;
    assert_eq!(outcome.state, RunState::Blocked);
    assert!(
        outcome
            .reason
            .unwrap_or_default()
            .contains("reconciliation")
    );
    let tools = invocations(&mut client, run.id).await;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].state, ToolState::OutcomeUnknown);
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("notes-calls")).unwrap(),
        "disconnect\n"
    );
    provider.finish().await;
    daemon.stop().await;
}

#[tokio::test]
async fn tightening_agent_permissions_refuses_an_advertised_external_tool() {
    let fixture = Fixture::new();
    let (store, original) = initialize(&fixture);
    let (provider, endpoint) = listener().await;
    let mut settings = original.settings;
    settings.execution = ExecutionSettings::ExternalQwen(ExternalQwenSettings {
        endpoint,
        model: "fixture-qwen".into(),
        ..ExternalQwenSettings::default()
    });
    let snapshot = store.update(&original.stamp, settings).unwrap();
    let config = snapshot
        .settings
        .execution_config(std::env::current_exe().unwrap(), CredentialMode::Foreground)
        .unwrap();
    let (daemon, mut client) = fixture.start_config(config).await;
    let session = chat(&fixture, &mut client, "restricted").await;
    let run = start_turn(&mut client, &session).await;
    let (mut call, first) = request(&provider).await;
    assert!(has_tool(&first));
    let mut restricted = snapshot.settings;
    restricted.agents.permissions.shell = false;
    store.update(&snapshot.stamp, restricted).unwrap();
    reply(&mut call, &tool("stale-mcp", NOTE_TOOL, json!({}))).await;
    let (mut call, next) = request(&provider).await;
    assert!(!has_tool(&next));
    assert!(!fixture.cwd.join("notes-calls").exists());
    let tools = invocations(&mut client, run.id).await;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].state, ToolState::Settled);
    assert!(tools[0].outcome.as_ref().unwrap().is_error);
    reply(
        &mut call,
        &(delta(json!({"content":"Done."}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    daemon.stop().await;
}

#[tokio::test]
async fn restricted_chat_never_starts_an_enabled_external_server() {
    let fixture = Fixture::new();
    initialize(&fixture);
    let (provider, endpoint) = listener().await;
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let (mut stream, first) = request(&provider).await;
        assert!(!has_tool(&first));
        reply(&mut stream, &tool("refused", NOTE_TOOL, json!({}))).await;
        let (mut stream, second) = request(&provider).await;
        assert!(model_saw(&second, "exceeds this agent's permissions"));
        reply(
            &mut stream,
            &(delta(json!({"content":"Done."}), json!("stop")) + "data: [DONE]\n\n"),
        )
        .await;
        vec![first, second]
    })));
    let mut config = ExecutionConfig::qwen(
        &endpoint,
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    config.agents.permissions.shell = false;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let session = chat(&fixture, &mut client, "restricted").await;
    let run = start_turn(&mut client, &session).await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    provider.finish().await;
    assert!(!fixture.cwd.join("process-ids").exists());
    assert_eq!(statuses(&mut client).await[0].connected_sessions, 0);
    daemon.stop().await;
}

#[tokio::test]
async fn mcp_controls_reach_the_executor_only_from_a_bound_connection() {
    let fixture = Fixture::new();
    initialize(&fixture);
    let (_provider, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let durable = chat(&fixture, &mut client, "durable").await;
    let view = |session_id| {
        ClientAction::Mcp(Box::new(McpSessionRequest {
            session_id,
            action: McpSessionAction::View {
                connect: true,
                keepalive: true,
            },
        }))
    };
    fn refused(result: Result<ServerResult, RuntimeError>, expected: &str) {
        assert!(
            matches!(
                &result,
                Err(RuntimeError::Remote(ProtocolError { code: ErrorCode::InvalidRequest, message }))
                    if message == expected
            ),
            "{result:?}"
        );
    }
    const NOT_YET: &str = "MCP controls are not available yet";
    refused(bounded(client.request(view(durable.id))).await, NOT_YET);

    let mut owner = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let CommandResult::Session(ephemeral) =
        command(ask(&mut owner, fixture.ephemeral_create()).await).result
    else {
        panic!("expected the ephemeral chat");
    };
    refused(
        bounded(client.request(view(ephemeral.id))).await,
        "bind the ephemeral session before sending commands",
    );
    refused(bounded(owner.request(view(ephemeral.id))).await, NOT_YET);
    // The request reached the executor without starting the enabled server.
    assert!(!fixture.cwd.join("process-ids").exists());
    assert_eq!(statuses(&mut client).await[0].connected_sessions, 0);
    drop(owner);
    daemon.stop().await;
}

/// Both daemon kinds refuse an unknown chat, and a deleted one with the text
/// binding it shows, so no MCP request reaches a chat that cannot run.
#[tokio::test]
async fn either_daemon_refuses_mcp_requests_for_unknown_or_deleted_chats() {
    let fixture = Fixture::new();
    initialize(&fixture);
    let (_provider, endpoint) = listener().await;
    let view = |session_id| {
        ClientAction::Mcp(Box::new(McpSessionRequest {
            session_id,
            action: McpSessionAction::View {
                connect: true,
                keepalive: true,
            },
        }))
    };
    fn not_found(result: Result<ServerResult, RuntimeError>, expected: Option<&str>) {
        assert!(
            matches!(
                &result,
                Err(RuntimeError::Remote(ProtocolError { code: ErrorCode::NotFound, message }))
                    if expected.is_none_or(|expected| message == expected)
            ),
            "{result:?}"
        );
    }
    for executor in [true, false] {
        let (daemon, mut client) = if executor {
            fixture.start(&endpoint).await
        } else {
            fixture.start_config(None).await
        };
        not_found(bounded(client.request(view(SessionId::new()))).await, None);

        let durable = chat(&fixture, &mut client, "durable").await;
        archive(&mut client, &durable).await.unwrap();
        not_found(
            bounded(client.request(view(durable.id))).await,
            Some(&format!(
                "This chat was deleted. Restore it with quip session unarchive {}.",
                durable.id
            )),
        );

        // An ephemeral chat cannot be restored, so its refusal names no command.
        let mut owner = bounded(Client::connect(&fixture.paths)).await.unwrap();
        let CommandResult::Session(ephemeral) =
            command(ask(&mut owner, fixture.ephemeral_create()).await).result
        else {
            panic!("expected the ephemeral chat");
        };
        archive(&mut owner, &ephemeral).await.unwrap();
        not_found(
            bounded(owner.request(view(ephemeral.id))).await,
            Some("This chat was deleted."),
        );
        assert!(!fixture.cwd.join("process-ids").exists());
        drop(owner);
        daemon.stop().await;
    }
}
