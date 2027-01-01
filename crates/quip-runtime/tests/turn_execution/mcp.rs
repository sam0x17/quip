use super::*;
use quip_runtime::{
    AuthReference, CredentialMode, ExecutionSettings, ExternalQwenSettings, Settings,
    SettingsStore, settings::McpServerSettings,
};
use quip_test_support::{
    ledger::EffectLedger,
    mcp::{CallBehavior, StdioScript},
    script,
};

const NOTE_TOOL: &str = "mcp__notes__write_note";
const STORED: &str = "saved by configured MCP";
const DISABLED: &str = "MCP server is disabled in global settings.";

/// Configured servers and project scripts offer the same notes tool.
pub(super) fn notes_server() -> StdioScript {
    StdioScript::new("notes").tool("write_note", json!({"type": "object"}))
}

/// The notes server's calls, as `write_note <chat label>`.
pub(super) fn notes_calls(fixture: &Fixture) -> Vec<String> {
    EffectLedger::new(fixture.cwd.join("notes-calls")).entries()
}

pub(super) fn initialize(fixture: &Fixture) -> (SettingsStore, quip_runtime::SettingsSnapshot) {
    initialize_with(
        fixture,
        CallBehavior::Result(json!({
            "content": [{"type": "text", "text": STORED}],
            "structuredContent": {"source": "configured fixture"},
        })),
    )
}

/// Configure the notes server to record each call with its chat's label and
/// refuse to start if a variable outside the inherited allowlist reaches it.
pub(super) fn initialize_with(
    fixture: &Fixture,
    behavior: CallBehavior,
) -> (SettingsStore, quip_runtime::SettingsSnapshot) {
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let mut settings = Settings::default();
    let (executable, args) = notes_server()
        .on_call("write_note", behavior)
        .forbid_env("PRIVATE_TEST_VALUE")
        .pid_file(fixture.cwd.join("process-ids"))
        .ledger(fixture.cwd.join("notes-calls"))
        .ledger_tag("QUIP_MCP_LABEL")
        .command();
    settings.mcp.servers.insert(
        "notes".into(),
        McpServerSettings::Stdio {
            enabled: true,
            executable,
            args,
            cwd: fixture.cwd.clone(),
            inherit_environment: Some(vec!["QUIP_MCP_LABEL".into()]),
            connection_scope: Default::default(),
        },
    );
    let snapshot = store.initialize(settings).unwrap();
    (store, snapshot)
}

pub(super) async fn chat(fixture: &Fixture, client: &mut Client, label: &str) -> Session {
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

pub(super) async fn start_turn(client: &mut Client, session: &Session) -> Run {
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
        result.content.iter().any(
            |block| matches!(block, ContentBlock::Text { text: body, .. } if body.contains(text)),
        )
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
    assert_eq!(notes_calls(&fixture), ["write_note chat-one"]);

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
        notes_calls(&fixture),
        ["write_note chat-one", "write_note chat-two"]
    );
    let ids = script::pids(&fixture.cwd.join("process-ids"));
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
    // The server exits after receiving the call, so its result is lost.
    initialize_with(&fixture, CallBehavior::Exit(4));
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
    assert_eq!(notes_calls(&fixture), ["write_note disconnect"]);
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
        assert!(model_saw(
            &second,
            "MCP tools need full agent permissions in Quip settings. The user can allow everything \
             with /permissions or in /settings, under Agent permissions and coordination."
        ));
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
async fn mcp_views_reach_an_ephemeral_chat_only_from_its_bound_connection() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let fixture = Fixture::new();
    let (store, _) = initialize(&fixture);
    add(
        &store,
        "broken",
        McpServerSettings::Stdio {
            enabled: true,
            executable: fixture.cwd.join("missing-server"),
            args: Vec::new(),
            cwd: fixture.cwd.clone(),
            inherit_environment: Some(Vec::new()),
            connection_scope: Default::default(),
        },
    );
    // Only the bound chat's label should reach this server. Count starts
    // separately so even a rejected launch followed by a retry is visible.
    let (executable, args) = StdioScript::new("labels")
        .pid_file("label-pids")
        .require_env("QUIP_MCP_LABEL", "ephemeral")
        .forbid_env("PRIVATE_TEST_VALUE")
        .command();
    add(
        &store,
        "labels",
        McpServerSettings::Stdio {
            enabled: true,
            executable,
            args,
            cwd: fixture.cwd.clone(),
            inherit_environment: Some(vec!["QUIP_MCP_LABEL".into()]),
            connection_scope: Default::default(),
        },
    );
    let (_provider, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let durable = chat(&fixture, &mut client, "durable").await;
    let shown = view(&mut client, durable.id, LOOK).await;
    assert_eq!(shown.session_id, durable.id);
    assert_eq!(shown.restriction, None);
    assert_eq!(row(&shown, "notes").state, McpConnectionState::Starting);

    let mut owner = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let mut create = fixture.ephemeral_create();
    let ClientAction::OpenEphemeral { environment, .. } = &mut create else {
        unreachable!();
    };
    environment.0 =
        STANDARD.encode("QUIP_MCP_LABEL=ephemeral\0PRIVATE_TEST_VALUE=PRIVATE_DO_NOT_INHERIT\0");
    let CommandResult::Session(ephemeral) = command(ask(&mut owner, create).await).result else {
        panic!("expected the ephemeral chat");
    };
    let refused = bounded(client.request(mcp(ephemeral.id, CONNECT))).await;
    assert!(
        matches!(
            &refused,
            Err(RuntimeError::Remote(ProtocolError { code: ErrorCode::InvalidRequest, message, .. }))
                if message == "bind the ephemeral session before sending commands"
        ),
        "{refused:?}"
    );
    let shown = view(&mut owner, ephemeral.id, LOOK).await;
    assert_eq!(shown.session_id, ephemeral.id);
    assert_eq!(row(&shown, "notes").state, McpConnectionState::Starting);
    // Neither the refused connect nor the view started a server.
    assert!(!fixture.cwd.join("process-ids").exists());
    assert!(!fixture.cwd.join("label-pids").exists());

    // The bound connection connects the chat's servers with the chat's
    // environment, as its turns would.
    assert_eq!(
        view(&mut owner, ephemeral.id, CONNECT).await.session_id,
        ephemeral.id
    );
    let shown = settled(&mut owner, ephemeral.id).await;
    assert_eq!(shown.session_id, ephemeral.id);
    assert_eq!(row(&shown, "notes").state, McpConnectionState::Connected);
    assert_eq!(row(&shown, "labels").state, McpConnectionState::Connected);
    assert_eq!(script::pids(&fixture.cwd.join("label-pids")).len(), 1);

    // Its failures keep no text, in its view and in the status that every
    // client reads.
    const REDACTED: &str = "ephemeral tool request failed";
    assert_eq!(
        row(&shown, "broken").state,
        McpConnectionState::Failed {
            error: REDACTED.into()
        }
    );
    let statuses = statuses(&mut client).await;
    let status = |name: &str| statuses.iter().find(|status| status.name == name).unwrap();
    assert_eq!(status("broken").last_error.as_deref(), Some(REDACTED));
    assert_eq!(status("notes").connected_sessions, 1);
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
                Err(RuntimeError::Remote(ProtocolError { code: ErrorCode::NotFound, message, .. }))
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

pub(super) const LOOK: McpSessionAction = McpSessionAction::View {
    connect: false,
    keepalive: false,
};
pub(super) const CONNECT: McpSessionAction = McpSessionAction::View {
    connect: true,
    keepalive: true,
};
const KEEPALIVE: McpSessionAction = McpSessionAction::View {
    connect: false,
    keepalive: true,
};

/// A server that never answers `initialize`. It writes `hung` when it starts.
const HUNG: &str = ": > hung\nwhile IFS= read -r line; do :; done";

/// A server whose tool list grows once `change` exists, which it announces.
const CHANGING: &str = r#"
( while ! test -f change; do /bin/sleep 0.02; done
  : > changed
  printf '{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}\n' ) &
while IFS= read -r line; do
    field=${line#*\"id\":}
    id=${field%%[!0-9]*}
    case "$line" in
      *'"method":"initialize"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{"listChanged":true}},"serverInfo":{"name":"changing","version":"1"}}}\n' "$id";;
      *'"method":"tools/list"'*)
        tools='{"name":"draft","inputSchema":{"type":"object"}}'
        if test -f changed; then
            tools="$tools"',{"name":"publish","description":"Publishes a draft.","inputSchema":{"type":"object"}}'
        fi
        printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[%s]}}\n' "$id" "$tools";;
    esac
done
"#;

fn mcp(session_id: SessionId, action: McpSessionAction) -> ClientAction {
    ClientAction::Mcp(Box::new(McpSessionRequest { session_id, action }))
}

pub(super) async fn view(
    client: &mut Client,
    session_id: SessionId,
    action: McpSessionAction,
) -> McpSessionView {
    let ServerResult::McpSession(view) = ask(client, mcp(session_id, action)).await else {
        panic!("expected an MCP view");
    };
    *view
}

/// Polls the chat's view until no row is connecting.
pub(super) async fn settled(client: &mut Client, session_id: SessionId) -> McpSessionView {
    bounded(async {
        loop {
            let view = view(client, session_id, LOOK).await;
            if !view
                .servers
                .iter()
                .any(|row| row.state == McpConnectionState::Connecting)
            {
                break view;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
}

pub(super) fn row<'a>(view: &'a McpSessionView, name: &str) -> &'a McpServerView {
    view.servers
        .iter()
        .find(|row| row.name == name)
        .unwrap_or_else(|| panic!("no row for {name} in {view:?}"))
}

fn reconnect(expected_attempt: Option<u64>) -> McpSessionAction {
    McpSessionAction::Reconnect {
        server: McpServerRef::Configured("notes".into()),
        expected_attempt,
    }
}

/// Adds a stdio server that runs `script` in the fixture directory.
fn add_server(fixture: &Fixture, store: &SettingsStore, name: &str, script: &str) {
    add(
        store,
        name,
        McpServerSettings::Stdio {
            enabled: true,
            executable: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            cwd: fixture.cwd.clone(),
            inherit_environment: Some(Vec::new()),
            connection_scope: Default::default(),
        },
    );
}

fn add(store: &SettingsStore, name: &str, server: McpServerSettings) {
    let snapshot = store.load().unwrap();
    let mut settings = snapshot.settings;
    settings.mcp.servers.insert(name.into(), server);
    store.update(&snapshot.stamp, settings).unwrap();
}

/// The process IDs the notes server wrote, oldest first.
pub(super) fn pids(fixture: &Fixture) -> Vec<String> {
    fs::read_to_string(fixture.cwd.join("process-ids"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

pub(super) fn alive(pid: &str) -> bool {
    std::process::Command::new("/bin/sh")
        .args(["-c", &format!("kill -0 {pid} 2>/dev/null")])
        .status()
        .unwrap()
        .success()
}

pub(super) async fn exited(pid: &str) {
    bounded(async {
        while alive(pid) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

#[tokio::test]
async fn a_view_connects_a_chats_servers_and_reports_one_that_cannot_start() {
    let fixture = Fixture::new();
    let (store, _) = initialize(&fixture);
    add(
        &store,
        "broken",
        McpServerSettings::Stdio {
            enabled: true,
            executable: fixture.cwd.join("missing-server"),
            args: Vec::new(),
            cwd: fixture.cwd.clone(),
            inherit_environment: Some(Vec::new()),
            connection_scope: Default::default(),
        },
    );
    let (_provider, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = chat(&fixture, &mut client, "view").await;

    // Two clients connecting at once start one attempt per server.
    let mut other = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let (first, second) = tokio::join!(
        view(&mut client, session.id, CONNECT),
        view(&mut other, session.id, CONNECT)
    );
    for name in ["broken", "notes"] {
        assert!(row(&first, name).attempt > 0);
        assert_eq!(row(&first, name).attempt, row(&second, name).attempt);
    }
    let shown = settled(&mut client, session.id).await;
    let notes = row(&shown, "notes");
    assert_eq!(notes.state, McpConnectionState::Connected);
    assert_eq!(notes.server, McpServerRef::Configured("notes".into()));
    assert_eq!(notes.scope, McpServerScope::Global);
    assert_eq!(notes.transport, Some(McpTransport::Stdio));
    assert!(notes.source.ends_with("settings.toml"));
    assert_eq!(notes.tools.len(), 1);
    assert_eq!(notes.tools[0].name, "write_note");
    let broken = row(&shown, "broken");
    assert!(
        matches!(&broken.state, McpConnectionState::Failed { error } if error.contains("could not start")),
        "{broken:?}"
    );
    assert_eq!(pids(&fixture).len(), 1);

    // Connecting again retries neither the failed nor the connected server.
    let again = view(&mut client, session.id, CONNECT).await;
    for name in ["broken", "notes"] {
        assert_eq!(row(&again, name).attempt, row(&shown, name).attempt);
    }
    assert_eq!(row(&again, "broken").state, broken.state);
    let statuses = statuses(&mut client).await;
    let status = |name: &str| statuses.iter().find(|status| status.name == name).unwrap();
    assert_eq!(status("notes").connected_sessions, 1);
    assert!(status("broken").last_error.is_some());
    assert_eq!(pids(&fixture).len(), 1);
    drop(other);
    daemon.stop().await;
}

#[tokio::test]
async fn a_turn_does_not_wait_for_a_server_the_manager_is_still_connecting() {
    let fixture = Fixture::new();
    let (store, _) = initialize(&fixture);
    add_server(&fixture, &store, "hung", HUNG);
    let (provider, endpoint) = listener().await;
    let (arrived, arrival) = oneshot::channel();
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let (mut stream, first) = request(&provider).await;
        arrived.send(()).unwrap();
        assert!(has_tool(&first));
        assert!(!first["tools"].as_array().unwrap().iter().any(|tool| {
            tool["function"]["name"]
                .as_str()
                .is_some_and(|name| name.starts_with("mcp__hung__"))
        }));
        reply(&mut stream, &tool("while-hung", NOTE_TOOL, json!({}))).await;
        let (mut stream, second) = request(&provider).await;
        assert!(model_saw(&second, STORED));
        reply(
            &mut stream,
            &(delta(json!({"content":"Done."}), json!("stop")) + "data: [DONE]\n\n"),
        )
        .await;
        vec![first, second]
    })));
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = chat(&fixture, &mut client, "busy").await;
    view(&mut client, session.id, CONNECT).await;
    bounded(async {
        loop {
            let shown = view(&mut client, session.id, LOOK).await;
            if row(&shown, "notes").state == McpConnectionState::Connected
                && fixture.cwd.join("hung").exists()
            {
                assert_eq!(row(&shown, "hung").state, McpConnectionState::Connecting);
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;

    // The turn waits at most the discovery timeout for the manager's connect
    // and then goes on without the server. The connect itself may take the
    // manager's 30-second limit, so the first request arriving while it still
    // runs shows that the turn did not wait for it to finish or fail. The
    // order is checked rather than the time, which a loaded host stretches.
    let run = start_turn(&mut client, &session).await;
    bounded(arrival).await.unwrap();
    let shown = view(&mut client, session.id, LOOK).await;
    assert_eq!(row(&shown, "hung").state, McpConnectionState::Connecting);
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    provider.finish().await;
    assert_eq!(notes_calls(&fixture), ["write_note busy"]);
    let shown = view(&mut client, session.id, LOOK).await;
    assert_eq!(row(&shown, "hung").state, McpConnectionState::Connecting);
    daemon.stop().await;
}

#[tokio::test]
async fn reconnect_starts_the_server_again_once_per_attempt() {
    let fixture = Fixture::new();
    initialize(&fixture);
    let (_provider, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = chat(&fixture, &mut client, "reconnect").await;
    view(&mut client, session.id, CONNECT).await;
    let first = row(&settled(&mut client, session.id).await, "notes").attempt;
    let old = pids(&fixture);
    assert_eq!(old.len(), 1);

    let second = row(
        &view(&mut client, session.id, reconnect(Some(first))).await,
        "notes",
    )
    .attempt;
    assert!(second > first);
    let shown = settled(&mut client, session.id).await;
    assert_eq!(row(&shown, "notes").state, McpConnectionState::Connected);
    let ids = pids(&fixture);
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
    exited(&ids[0]).await;

    // A retried request names an attempt that is no longer current.
    let shown = view(&mut client, session.id, reconnect(Some(first))).await;
    assert_eq!(row(&shown, "notes").attempt, second);
    assert_eq!(row(&shown, "notes").state, McpConnectionState::Connected);
    sleep(Duration::from_millis(100)).await;
    assert_eq!(pids(&fixture), ids);
    daemon.stop().await;
}

#[tokio::test]
async fn applying_a_disable_stops_the_server_and_refuses_its_advertised_tool() {
    let fixture = Fixture::new();
    let (store, original) = initialize(&fixture);
    let (provider, endpoint) = listener().await;
    let (advertised, advertised_ready) = oneshot::channel();
    let (disabled, disabled_ready) = oneshot::channel();
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let (mut stream, first) = request(&provider).await;
        assert!(has_tool(&first));
        advertised.send(()).unwrap();
        bounded(disabled_ready).await.unwrap();
        reply(&mut stream, &tool("after-sync", NOTE_TOOL, json!({}))).await;
        let (mut stream, second) = request(&provider).await;
        assert!(!has_tool(&second));
        assert!(model_saw(&second, DISABLED));
        reply(
            &mut stream,
            &(delta(json!({"content":"Done."}), json!("stop")) + "data: [DONE]\n\n"),
        )
        .await;
        vec![first, second]
    })));
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = chat(&fixture, &mut client, "sync").await;
    view(&mut client, session.id, CONNECT).await;
    settled(&mut client, session.id).await;
    let [pid] = &pids(&fixture)[..] else {
        panic!("one server started");
    };
    let run = start_turn(&mut client, &session).await;
    bounded(advertised_ready).await.unwrap();
    // The turn used the session the view opened.
    assert_eq!(pids(&fixture).len(), 1);

    let mut settings = original.settings;
    settings
        .mcp
        .servers
        .get_mut("notes")
        .unwrap()
        .set_enabled(false);
    store.update(&original.stamp, settings).unwrap();
    let sync = McpSessionAction::Sync {
        server: McpServerRef::Configured("notes".into()),
    };
    let shown = view(&mut client, session.id, sync).await;
    let notes = row(&shown, "notes");
    assert!(!notes.enabled);
    assert_eq!(notes.state, McpConnectionState::Disabled);
    exited(pid).await;
    disabled.send(()).unwrap();

    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    provider.finish().await;
    let tools = invocations(&mut client, run.id).await;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].state, ToolState::Settled);
    assert!(outcome_contains(&tools[0], DISABLED));
    assert!(!fixture.cwd.join("notes-calls").exists());
    daemon.stop().await;
}

#[tokio::test]
async fn child_and_restricted_chats_list_unavailable_servers_until_permissions_widen() {
    let fixture = Fixture::new();
    let (store, original) = initialize(&fixture);
    let (_provider, endpoint) = listener().await;
    let mut settings = original.settings;
    settings.execution = ExecutionSettings::ExternalQwen(ExternalQwenSettings {
        endpoint,
        model: "fixture-qwen".into(),
        ..ExternalQwenSettings::default()
    });
    settings.agents.permissions.shell = false;
    let snapshot = store.update(&original.stamp, settings).unwrap();
    let config = snapshot
        .settings
        .execution_config(std::env::current_exe().unwrap(), CredentialMode::Foreground)
        .unwrap();
    let (daemon, mut client) = fixture.start_config(config).await;
    let root = chat(&fixture, &mut client, "root").await;
    let response = ask(
        &mut client,
        ClientAction::Execute(Box::new(CommandRequest::new(Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: Some(root.id),
            cwd: fixture.cwd.to_str().unwrap().into(),
            name: "child".into(),
            environment: root.environment,
            tools: None,
        }))),
    )
    .await;
    let CommandResult::Session(child) = command(response).result else {
        panic!("expected the child chat");
    };
    let only_roots = "MCP servers are available only to unrestricted root chats.";
    let full_only = "MCP servers need full agent permissions in Quip settings.";
    for (session, reason) in [(&child, only_roots), (&root, full_only)] {
        let shown = view(&mut client, session.id, CONNECT).await;
        assert_eq!(shown.restriction.as_deref(), Some(reason));
        assert_eq!(
            row(&shown, "notes").state,
            McpConnectionState::Unavailable {
                reason: reason.into()
            }
        );
    }
    assert!(!fixture.cwd.join("process-ids").exists());

    // Widened permissions apply at the next view.
    let mut widened = snapshot.settings;
    widened.agents.permissions = AgentPermissions::FULL;
    store.update(&snapshot.stamp, widened).unwrap();
    let shown = view(&mut client, root.id, CONNECT).await;
    assert_eq!(shown.restriction, None);
    assert_eq!(
        row(&settled(&mut client, root.id).await, "notes").state,
        McpConnectionState::Connected
    );
    let shown = view(&mut client, child.id, CONNECT).await;
    assert_eq!(shown.restriction.as_deref(), Some(only_roots));
    assert_eq!(pids(&fixture).len(), 1);
    daemon.stop().await;
}

#[tokio::test]
async fn a_keepalive_shows_tools_the_server_added() {
    let fixture = Fixture::new();
    let (store, _) = initialize(&fixture);
    add_server(&fixture, &store, "changing", CHANGING);
    let (_provider, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = chat(&fixture, &mut client, "changing").await;
    view(&mut client, session.id, CONNECT).await;
    let shown = settled(&mut client, session.id).await;
    assert_eq!(row(&shown, "changing").tools.len(), 1);

    fs::write(fixture.cwd.join("change"), "").unwrap();
    let shown = bounded(async {
        loop {
            let shown = view(&mut client, session.id, KEEPALIVE).await;
            if row(&shown, "changing").tools.len() == 2 {
                break shown;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let changing = row(&shown, "changing");
    assert_eq!(changing.state, McpConnectionState::Connected);
    assert_eq!(changing.tools[1].name, "publish");
    assert_eq!(changing.tools[1].description, "Publishes a draft.");
    daemon.stop().await;
}

#[tokio::test]
async fn stopping_the_daemon_does_not_wait_for_a_server_that_never_answers() {
    let fixture = Fixture::new();
    let (store, _) = initialize(&fixture);
    add_server(&fixture, &store, "hung", HUNG);
    let (_provider, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = chat(&fixture, &mut client, "stop").await;
    view(&mut client, session.id, CONNECT).await;
    bounded(async {
        while !fixture.cwd.join("hung").exists() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let shown = view(&mut client, session.id, LOOK).await;
    assert_eq!(row(&shown, "hung").state, McpConnectionState::Connecting);
    drop(client);
    let stopping = std::time::Instant::now();
    daemon.stop().await;
    assert!(stopping.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn a_stopping_daemon_answers_only_views_that_connect_nothing() {
    let fixture = Fixture::new();
    initialize(&fixture);
    let (_provider, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = chat(&fixture, &mut client, "drain").await;
    let status = quip_runtime::lifecycle_status(&mut client).await.unwrap();
    let ticket = ShutdownTicket::new(&status, false);
    bounded(quip_runtime::prepare_shutdown(&mut client, &ticket))
        .await
        .unwrap();
    bounded(async {
        loop {
            let status = quip_runtime::lifecycle_status(&mut client).await.unwrap();
            if status.operation.unwrap().phase == ShutdownPhase::Prepared {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let shown = view(&mut client, session.id, KEEPALIVE).await;
    assert_eq!(row(&shown, "notes").state, McpConnectionState::Starting);
    for action in [
        CONNECT,
        reconnect(None),
        McpSessionAction::Sync {
            server: McpServerRef::Configured("notes".into()),
        },
    ] {
        let refused = bounded(client.request(mcp(session.id, action))).await;
        assert!(
            matches!(
                &refused,
                Err(RuntimeError::Remote(ProtocolError {
                    code: ErrorCode::Busy,
                    ..
                }))
            ),
            "{refused:?}"
        );
    }
    assert!(!fixture.cwd.join("process-ids").exists());
    bounded(quip_runtime::abort_shutdown(&mut client, &ticket))
        .await
        .unwrap();
    view(&mut client, session.id, CONNECT).await;
    assert_eq!(
        row(&settled(&mut client, session.id).await, "notes").state,
        McpConnectionState::Connected
    );
    daemon.stop().await;
}

#[tokio::test]
async fn an_http_credential_missing_from_the_snapshot_names_the_variable_and_env_refresh() {
    let fixture = Fixture::new();
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let mut settings = Settings::default();
    // Never contacted: the server is not connected without its credential.
    settings.mcp.servers.insert(
        "catalog".into(),
        McpServerSettings::StreamableHttp {
            enabled: true,
            url: "http://127.0.0.1:9/mcp".into(),
            auth: Some(AuthReference::Environment {
                name: "QUIP_CATALOG_TOKEN".into(),
            }),
            connection_scope: Default::default(),
        },
    );
    store.initialize(settings).unwrap();
    let (provider, endpoint) = listener().await;
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let (mut stream, first) = request(&provider).await;
        assert!(first["tools"].as_array().unwrap().iter().all(|tool| {
            !tool["function"]["name"]
                .as_str()
                .unwrap()
                .starts_with("mcp__")
        }));
        reply(
            &mut stream,
            &(delta(json!({"content":"Done."}), json!("stop")) + "data: [DONE]\n\n"),
        )
        .await;
        vec![first]
    })));
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture
        .session_with_environment(
            &mut client,
            vec![
                ("SHELL".into(), "/bin/sh".into()),
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("QUIP_OTHER_TOKEN".into(), "catalog-private-value".into()),
            ],
        )
        .await;
    let run = start_turn(&mut client, &session).await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    let requests = provider.finish().await;
    assert!(!requests[0].to_string().contains("catalog-private-value"));
    let [status] = statuses(&mut client).await.try_into().unwrap();
    assert_eq!(status.name, "catalog");
    assert_eq!(status.connected_sessions, 0);
    assert_eq!(
        status.last_error.as_deref(),
        Some(
            "MCP server catalog: QUIP_CATALOG_TOKEN is not set in this chat's environment \
             snapshot. Run /env refresh from a terminal that sets it."
        )
    );
    daemon.stop().await;
}

/// A real stdio child cannot finish until the test releases it. Neither
/// generation nor reconnects may delay an answer until the regular boundary.
#[tokio::test]
async fn dialogue_reaches_the_parent_while_a_single_mcp_call_stays_open() {
    Box::pin(dialogue_while_open(Dialogue::Parent)).await;
}

#[tokio::test]
async fn observer_question_between_ordinary_replies_while_a_single_mcp_call_stays_open() {
    Box::pin(dialogue_while_open(Dialogue::Observer)).await;
}

#[tokio::test]
async fn steering_interrupts_a_progress_review_after_answered_tool_dialogue() {
    Box::pin(dialogue_while_open(Dialogue::Review)).await;
}

#[tokio::test]
async fn steering_during_compaction_after_tool_dialogue_reaches_the_retry() {
    Box::pin(dialogue_while_open(Dialogue::Compact)).await;
}

#[tokio::test]
async fn steering_after_a_tool_dialogue_checkpoint_reaches_the_resumed_request() {
    Box::pin(dialogue_while_open(Dialogue::Resume)).await;
}

#[tokio::test]
async fn steering_after_tool_dialogue_reaches_the_resumed_request_before_compaction() {
    Box::pin(dialogue_while_open(Dialogue::ResumeBefore)).await;
}

#[tokio::test]
async fn steering_reaches_a_resumed_checkpoint_that_kept_tool_dialogue() {
    Box::pin(dialogue_while_open(Dialogue::Retained)).await;
}

#[derive(Clone, Copy)]
enum Dialogue {
    Parent,
    Observer,
    Review,
    Compact,
    Resume,
    ResumeBefore,
    Retained,
}

async fn dialogue_while_open(case: Dialogue) {
    let observer = matches!(case, Dialogue::Observer);
    let review = matches!(case, Dialogue::Review);
    let fixture = Fixture::new();
    let (store, _) = initialize(&fixture);
    let script = notes_server()
        .ledger(fixture.cwd.join("notes-calls"))
        .on_call("write_note", CallBehavior::Text(STORED.into()))
        .script()
        .replace(
            "case $tool in",
            "while [ ! -f release ]; do /bin/sleep 0.05; done\ncase $tool in",
        );
    add_server(&fixture, &store, "notes", &script);
    let (provider, endpoint) = listener().await;
    let (mut daemon, mut client) = fixture.start(&endpoint).await;
    let session = chat(&fixture, &mut client, "parent").await;
    let preference = |enabled| ClientAction::SetObserverSettings {
        session_id: session.id,
        settings: ObserverSettings {
            enabled,
            ..Default::default()
        },
    };
    if observer || review {
        assert!(matches!(ask(&mut client, preference(true)).await,
            ServerResult::ObserverSettings(settings) if settings.enabled));
    }
    let run = start_turn(&mut client, &session).await;
    if review {
        // The slow call will settle the third group and trigger a review.
        for id in ["one", "two"] {
            let (mut stream, _) = request(&provider).await;
            reply(&mut stream, &tool(id, "ls", json!({}))).await;
        }
    }
    let (mut first, _) = request(&provider).await;
    let mut conversation: Vec<&str> = Vec::new();
    let queue = ClientAction::GetQueuedInputs {
        session_id: session.id,
        branch_id: run.branch_id,
    };
    let submit = |question: &str| {
        ClientAction::Execute(Box::new(CommandRequest::new(Command::QueueInput {
            session_id: session.id,
            branch_id: run.branch_id,
            lease: run.lease(),
            input: QueuedInput {
                id: NodeId::new(),
                kind: QueuedInputKind::Steering,
                text: question.into(),
                expanded: None,
                attachments: vec![],
            },
        })))
    };
    let pairs = [
        ("Which file did you choose?", "I chose notes.md."),
        if observer {
            ("/observer Is there a result?", "Observer: No result yet.")
        } else {
            ("And is the action finished?", "It is still running.")
        },
        ("Can I still ask questions?", "Yes, you can."),
    ];
    let mut action = submit(pairs[0].0);
    let mut receipt = command(ask(&mut client, action.clone()).await);
    let call = tool("saved", NOTE_TOOL, json!({}));
    if matches!(case, Dialogue::Retained) {
        // Trigger an ordinary checkpoint which keeps the recent dialogue.
        let long = delta(json!({"content":settings::long_answer()}), Value::Null);
        reply(&mut first, &(long + &call)).await;
    } else {
        reply(&mut first, &call).await;
    }
    bounded(async {
        while notes_calls(&fixture).is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    for (i, (question, response)) in pairs.into_iter().enumerate() {
        let addressed = observer && i == 1;
        let (mut stream, pending) = if addressed {
            memory::wire(&provider).await
        } else {
            request(&provider).await
        };
        let shown = pending["messages"].to_string();
        assert_eq!(shown.contains("Reply directly to the user now"), !addressed);
        if addressed {
            assert!(settings::system(&pending).contains("Quip observer"));
            assert!(permissions_live::advertised(
                &pending,
                "mcp__observer__read_parent_context"
            ));
            assert!(!has_tool(&pending));
            assert!(!shown.contains("In progress. No result yet."));
        } else {
            assert!(
                pending
                    .get("tools")
                    .is_none_or(|t| t.as_array().unwrap().is_empty())
            );
            if observer && i == 2 {
                assert!(shown.contains("Quip observer feedback."));
            }
        }
        assert!(
            shown.contains(question) && !shown.contains(STORED),
            "{shown}"
        );
        for sent in &conversation {
            assert!(shown.contains(*sent), "{shown}");
        }
        // Send the next message while the provider still owes the first
        // answer. The original reply must commit and the new input go next.
        let mut next = None;
        if i == 0 {
            let new = submit(pairs[1].0);
            let sent = command(ask(&mut client, new.clone()).await);
            next = Some((new, sent));
        }
        agents::say(
            &mut stream,
            if addressed {
                "REPLY No result yet."
            } else {
                response
            },
        )
        .await;
        bounded(async {
            loop {
                let ServerResult::QueuedInputs(rows) = ask(&mut client, queue.clone()).await else {
                    panic!("expected queue");
                };
                if rows.get(i).and_then(|row| row.reply_during_tool.as_deref()) == Some(response) {
                    assert_eq!(rows[i].observer_reply, addressed);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        conversation.extend([question, response]);
        drop(client);
        client = bounded(Client::connect(&fixture.paths)).await.unwrap();
        assert_eq!(command(ask(&mut client, action.clone()).await), receipt);
        assert_eq!(notes_calls(&fixture).len(), 1);
        if addressed {
            // Turning the observer off after its receipt cannot change the
            // speaker on replay or cause another observer generation.
            assert!(matches!(ask(&mut client, preference(false)).await,
                ServerResult::ObserverSettings(settings) if !settings.enabled));
        }
        if let Some(sent) = next {
            (action, receipt) = sent;
        } else if let Some((question, _)) = pairs.get(i + 1) {
            action = submit(question);
            receipt = command(ask(&mut client, action.clone()).await);
        }
    }
    fs::write(fixture.cwd.join("release"), b"go").unwrap();
    let (mut stream, mut body) = memory::wire(&provider).await;
    if review {
        // All prior questions have replies. Keep the reviewer waiting and
        // send new steering while the latest message is a continuation notice.
        let _held = stream;
        observer::check_observer(&body);
        let question = "Did the note get saved?";
        command(ask(&mut client, submit(question)).await);
        (stream, body) = memory::wire(&provider).await;
        assert_eq!(body["messages"].to_string().matches(question).count(), 1);
    }
    if !matches!(case, Dialogue::Retained) {
        assert_eq!(
            body["messages"]
                .to_string()
                .matches("The user spoke while you were working")
                .count(),
            usize::from(review)
        );
        quip_test_support::http::check_request_clock(&mut body);
        assert!(has_tool(&body));
        assert!(model_saw(&body, STORED));
        let shown = body["messages"].to_string();
        for sent in conversation {
            assert_eq!(shown.matches(sent).count(), 1, "{shown}");
        }
    }
    if !review && !matches!(case, Dialogue::Parent | Dialogue::Observer) {
        // All three questions already have answers. A new question belongs
        // in the first parent request after compaction or restart.
        let question = "Did the note get saved?";
        if matches!(case, Dialogue::Compact | Dialogue::Resume) {
            reject_capacity(&mut stream).await;
            (stream, body) = request(&provider).await;
        }
        if !matches!(case, Dialogue::ResumeBefore) {
            assert!(settings::summarizes(&body));
            if matches!(case, Dialogue::Compact) {
                command(ask(&mut client, submit(question)).await);
            }
            agents::say(&mut stream, "The note was saved.").await;
            (stream, body) = memory::wire(&provider).await;
        }
        if matches!(case, Dialogue::Retained) {
            let nodes = history(&mut client, run.branch_id).await;
            assert!(matches!(
                nodes.last().unwrap().payload,
                NodePayload::Compaction {
                    first_kept: Some(_),
                    ..
                }
            ));
            assert!(body["messages"].to_string().contains(pairs[2].1));
        }
        if !matches!(case, Dialogue::Compact) {
            assert!(!body["messages"].to_string().contains(question));
            command(ask(&mut client, submit(question)).await);
            drop(client);
            crash(&fixture, daemon).await;
            drop(stream);
            (daemon, client) = fixture.start(&endpoint).await;
            retry::resume_interrupted(&mut client, &run).await;
            (stream, body) = memory::wire(&provider).await;
        }
        let wire = body["messages"].to_string();
        if matches!(case, Dialogue::ResumeBefore) {
            assert!(model_saw(&body, STORED));
        } else {
            assert!(wire.contains("The note was saved."));
        }
        assert_eq!(wire.matches(question).count(), 1);
        assert_eq!(
            wire.matches("The user spoke while you were working")
                .count(),
            1
        );
    }
    agents::say(&mut stream, "The command finished.").await;
    if review {
        let (mut stream, body) = memory::wire(&provider).await;
        observer::check_observer(&body);
        agents::say(&mut stream, "QUIET").await;
    }
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    assert!(
        matches!(ask(&mut client, queue).await, ServerResult::QueuedInputs(rows) if rows.is_empty())
    );
    assert_eq!(notes_calls(&fixture).len(), 1);
    let nodes = history(&mut client, run.branch_id).await;
    let results = nodes.iter().filter(
        |node| matches!(&node.payload, NodePayload::Message(message) if message.role == Role::Tool),
    );
    assert_eq!(results.count(), if review { 3 } else { 1 });
    assert_eq!(
        nodes
            .iter()
            .filter(|node| matches!(&node.payload,
                NodePayload::CustomMessage {kind, display:true, content}
                if kind == OBSERVER_KIND && matches!(content.as_slice(),
                    [ContentBlock::Text { text, .. }] if text == "Observer: No result yet.")
            ))
            .count(),
        usize::from(observer)
    );
    daemon.stop().await;
}
