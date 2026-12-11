use super::*;
use quip_runtime::{
    CredentialMode, ExecutionSettings, ExternalQwenSettings, Settings, SettingsStore,
};
use quip_tools::native::browser::{LIGHTPANDA_TOOL_PREFIX, LIGHTPANDA_TOOLS};
use std::{
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

const PAGE_MARKER: &str = "Quip read the loopback browser fixture";
const MARKDOWN: &str = "mcp__lightpanda__markdown";
const READ_ID: &str = "read-before-disable";
const STALE_ID: &str = "stale-after-disable";

#[tokio::test]
#[ignore = "requires QUIP_TEST_LIGHTPANDA pointing to the pinned Lightpanda executable"]
async fn daemon_journals_browser_results_and_fences_previously_advertised_tools_after_disable() {
    let binary =
        PathBuf::from(std::env::var_os("QUIP_TEST_LIGHTPANDA").expect("set QUIP_TEST_LIGHTPANDA"));
    let page_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let page_origin = format!("http://{}", page_listener.local_addr().unwrap());
    let stale_hits = Arc::new(AtomicUsize::new(0));
    let page_server = tokio::spawn(serve_pages(page_listener, Arc::clone(&stale_hits)));

    let (listener, endpoint) = listener().await;
    let (stale_request_sent, stale_request_received) = oneshot::channel();
    let (disabled, settings_changed) = oneshot::channel();
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let (mut stream, first) = request(&listener).await;
        let expected = LIGHTPANDA_TOOLS.iter().copied().collect();
        assert_eq!(browser_tool_names(&first), expected);
        let schema = first["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["function"]["name"] == MARKDOWN)
            .expect("the model receives the Markdown schema");
        assert_eq!(
            schema["function"]["parameters"]["properties"]["maxBytes"]["type"],
            "integer"
        );
        reply(
            &mut stream,
            &tool(
                READ_ID,
                MARKDOWN,
                json!({"url": format!("{page_origin}/read"), "maxBytes": 1024}),
            ),
        )
        .await;

        let (mut stream, second) = request(&listener).await;
        assert!(tool_result(&second, "/read").contains(PAGE_MARKER));
        assert_eq!(browser_tool_names(&second), expected);
        stale_request_sent.send(()).unwrap();
        bounded(settings_changed).await.unwrap();
        reply(
            &mut stream,
            &tool(
                STALE_ID,
                MARKDOWN,
                json!({"url": format!("{page_origin}/stale"), "maxBytes": 1024}),
            ),
        )
        .await;

        let (mut stream, third) = request(&listener).await;
        assert!(tool_result(&third, "/stale").contains("Lightpanda is disabled"));
        assert!(browser_tool_names(&third).is_empty());
        reply(
            &mut stream,
            &(delta(json!({"content":"Browser run complete."}), json!("stop"))
                + "data: [DONE]\n\n"),
        )
        .await;
        vec![first, second, third]
    })));

    let fixture = Fixture::new();
    let settings = SettingsStore::open(&fixture.paths.config).unwrap();
    let original = settings
        .initialize(Settings {
            lightpanda_executable: Some(binary),
            execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
                model: "fixture-qwen".into(),
                endpoint,
                context_tokens: 65_536,
                output_tokens: 4096,
                ..ExternalQwenSettings::default()
            }),
            ..Settings::default()
        })
        .unwrap();
    let config = original
        .settings
        .execution_config(std::env::current_exe().unwrap(), CredentialMode::Foreground)
        .unwrap()
        .expect("external inference is configured");
    assert!(config.lightpanda.is_some());
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let session = fixture.session(&mut client).await;
    let accepted = command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    );
    let run = receipt_run(&accepted);
    drop(client);

    bounded(stale_request_received).await.unwrap();
    let updated = settings
        .update(
            &original.stamp,
            Settings {
                lightpanda: false,
                ..original.settings
            },
        )
        .unwrap();
    assert!(!updated.settings.lightpanda);
    disabled.send(()).unwrap();

    let mut observer = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let completed = finished_run(&mut observer, run.id).await;
    assert_eq!(
        completed.state,
        RunState::Completed,
        "{:?}",
        completed.reason
    );
    provider.finish().await;
    let tools = invocations(&mut observer, run.id).await;
    assert_eq!(tools.len(), 2);
    let (read_call, read) = settled_tool(&tools, "/read");
    let (refused_call, refused) = settled_tool(&tools, "/stale");
    assert!(!read.is_error && has_text(&read.content, PAGE_MARKER));
    assert!(refused.is_error && has_text(&refused.content, "Lightpanda is disabled"));
    assert_eq!(stale_hits.load(Ordering::Relaxed), 0);

    let saved = history(&mut observer, session.active_branch).await;
    for (id, text) in [
        (read_call, PAGE_MARKER),
        (refused_call, "Lightpanda is disabled"),
    ] {
        assert!(saved.iter().any(|node| matches!(&node.payload,
            NodePayload::Message(message) if message.role == Role::Tool
                && message.tool_call_id.as_deref() == Some(id) && has_text(&message.content, text))));
    }
    drop(observer);
    daemon.stop().await;
    let (daemon, mut observer) = fixture.start_config(None).await;
    assert_eq!(invocations(&mut observer, run.id).await, tools);
    assert_eq!(history(&mut observer, session.active_branch).await, saved);
    drop(observer);
    daemon.stop().await;
    page_server.abort();
}

fn browser_tool_names(request: &Value) -> BTreeSet<&str> {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| {
            tool["function"]["name"]
                .as_str()?
                .strip_prefix(LIGHTPANDA_TOOL_PREFIX)
        })
        .collect()
}

fn tool_result<'a>(request: &'a Value, path: &str) -> &'a str {
    let messages = request["messages"].as_array().unwrap();
    let call_id = messages
        .iter()
        .filter_map(|message| message["tool_calls"].as_array())
        .flatten()
        .find_map(|call| {
            let function = &call["function"];
            if function["name"] != MARKDOWN {
                return None;
            }
            let args: Value = serde_json::from_str(function["arguments"].as_str()?).ok()?;
            if is_for_path(&args, path) {
                call["id"].as_str()
            } else {
                None
            }
        })
        .expect("the model receives the original browser call");
    messages
        .iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == call_id)
        .and_then(|message| message["content"].as_str())
        .expect("the model receives the correlated tool result")
}

fn is_for_path(arguments: &Value, path: &str) -> bool {
    arguments["url"]
        .as_str()
        .is_some_and(|url| url.ends_with(path))
}

fn settled_tool<'a>(tools: &'a [ToolInvocation], path: &str) -> (&'a str, &'a ToolOutcome) {
    let invocation = tools
        .iter()
        .find(|tool| tool.name == MARKDOWN && is_for_path(&tool.arguments, path))
        .expect("browser call is journaled");
    assert_eq!(invocation.state, ToolState::Settled);
    assert!(invocation.result_node_id.is_some());
    (&invocation.call_id, invocation.outcome.as_ref().unwrap())
}

fn has_text(content: &[ContentBlock], needle: &str) -> bool {
    content
        .iter()
        .any(|block| matches!(block, ContentBlock::Text { text, .. } if text.contains(needle)))
}

async fn serve_pages(listener: TcpListener, stale_hits: Arc<AtomicUsize>) {
    'connections: while let Ok((stream, _)) = listener.accept().await {
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        if !matches!(bounded(stream.read_line(&mut line)).await, Ok(1..)) {
            continue;
        }
        let path = line.split_whitespace().nth(1).unwrap_or_default();
        if path == "/stale" {
            stale_hits.fetch_add(1, Ordering::Relaxed);
        }
        loop {
            line.clear();
            match bounded(stream.read_line(&mut line)).await {
                Ok(0) | Err(_) => continue 'connections,
                Ok(_) if line == "\r\n" => break,
                Ok(_) => {}
            }
        }
        let body = format!("<!doctype html><h1>{PAGE_MARKER}</h1>");
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len(),
        );
        let _: std::io::Result<()> = bounded(stream.write_all(response.as_bytes())).await;
        let _: std::io::Result<()> = bounded(stream.shutdown()).await;
    }
}

const CONNECT: McpSessionAction = McpSessionAction::View {
    connect: true,
    keepalive: true,
};

/// A Lightpanda stand-in that answers discovery at once and ignores calls.
fn fake_lightpanda(directory: &std::path::Path) -> PathBuf {
    let tools: Vec<_> = LIGHTPANDA_TOOLS
        .iter()
        .map(|name| json!({"name": name, "description": "fixture", "inputSchema": {"type": "object"}}))
        .collect();
    let list = json!({"jsonrpc": "2.0", "id": 2, "result": {"tools": tools}});
    let path = directory.join("lightpanda");
    fs::write(
        &path,
        format!(
            "#!/bin/sh\nread -r initialize\nprintf '%s\\n' '{}'\nread -r initialized\nread -r list\nprintf '%s\\n' '{list}'\nwhile IFS= read -r request; do :; done\n",
            json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2024-11-05", "serverInfo": {"name": "lightpanda"}, "capabilities": {"tools": {}}}})
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

async fn lightpanda_row(
    client: &mut Client,
    session: &Session,
    action: McpSessionAction,
) -> McpServerView {
    let ServerResult::McpSession(view) = ask(
        client,
        ClientAction::Mcp(Box::new(McpSessionRequest {
            session_id: session.id,
            action,
        })),
    )
    .await
    else {
        panic!("expected an MCP view");
    };
    let mut rows = view
        .servers
        .into_iter()
        .filter(|row| row.server == McpServerRef::Lightpanda);
    let row = rows.next().expect("a Lightpanda row");
    assert!(rows.next().is_none());
    row
}

async fn checked(client: &mut Client, session: &Session) -> McpServerView {
    bounded(async {
        loop {
            let row = lightpanda_row(
                client,
                session,
                McpSessionAction::View {
                    connect: false,
                    keepalive: false,
                },
            )
            .await;
            if row.state != McpConnectionState::Connecting {
                break row;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
}

#[tokio::test]
async fn a_chats_mcp_view_lists_lightpanda_once_its_catalog_is_checked() {
    let fixture = Fixture::new();
    let executable = fake_lightpanda(fixture.paths.config.parent().unwrap());
    let (_listener, endpoint) = listener().await;
    let settings = SettingsStore::open(&fixture.paths.config).unwrap();
    let original = settings
        .initialize(Settings {
            lightpanda_executable: Some(executable),
            execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
                model: "fixture-qwen".into(),
                endpoint,
                ..ExternalQwenSettings::default()
            }),
            ..Settings::default()
        })
        .unwrap();
    let config = original
        .settings
        .execution_config(std::env::current_exe().unwrap(), CredentialMode::Foreground)
        .unwrap();
    let (daemon, mut client) = fixture.start_config(config).await;
    let session = fixture.session(&mut client).await;

    let row = lightpanda_row(&mut client, &session, CONNECT).await;
    assert!(row.enabled);
    assert!(row.target.ends_with("lightpanda mcp"), "{}", row.target);
    assert_eq!(row.attempt, 1);
    let row = checked(&mut client, &session).await;
    assert_eq!(row.state, McpConnectionState::Connected);
    assert_eq!(row.tools.len(), LIGHTPANDA_TOOLS.len());
    assert!(row.tools.iter().any(|tool| tool.name == "markdown"));

    // Reconnecting checks the catalog again.
    let reconnect = McpSessionAction::Reconnect {
        server: McpServerRef::Lightpanda,
        expected_attempt: Some(row.attempt),
    };
    assert_eq!(
        lightpanda_row(&mut client, &session, reconnect)
            .await
            .attempt,
        2
    );
    let row = checked(&mut client, &session).await;
    assert_eq!((row.state, row.attempt), (McpConnectionState::Connected, 2));

    // The executable applies at the next daemon start, so the row stays
    // once the file names none and follows the saved flag.
    let current = settings.load().unwrap();
    settings
        .update(
            &current.stamp,
            Settings {
                lightpanda: false,
                lightpanda_executable: None,
                ..current.settings
            },
        )
        .unwrap();
    let row = lightpanda_row(&mut client, &session, CONNECT).await;
    assert!(row.target.ends_with("lightpanda mcp"), "{}", row.target);
    assert_eq!(
        (row.enabled, row.state),
        (false, McpConnectionState::Disabled)
    );
    daemon.stop().await;
}

#[tokio::test]
async fn a_daemon_started_without_lightpanda_asks_for_a_restart_once_settings_name_it() {
    let fixture = Fixture::new();
    let (_listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let view = |session: &Session| {
        ClientAction::Mcp(Box::new(McpSessionRequest {
            session_id: session.id,
            action: CONNECT,
        }))
    };
    let ServerResult::McpSession(shown) = ask(&mut client, view(&session)).await else {
        panic!("expected an MCP view");
    };
    assert!(shown.servers.is_empty());

    let settings = SettingsStore::open(&fixture.paths.config).unwrap();
    let saved = settings
        .initialize(Settings {
            lightpanda_executable: Some("/opt/lightpanda/lightpanda".into()),
            ..Settings::default()
        })
        .unwrap();
    let row = lightpanda_row(&mut client, &session, CONNECT).await;
    assert_eq!(row.target, "/opt/lightpanda/lightpanda mcp");
    assert_eq!(
        row.state,
        McpConnectionState::Unavailable {
            reason: "Restart the Quip daemon to start Lightpanda.".into()
        }
    );
    settings
        .update(
            &saved.stamp,
            Settings {
                lightpanda: false,
                ..saved.settings
            },
        )
        .unwrap();
    let row = lightpanda_row(&mut client, &session, CONNECT).await;
    assert_eq!(
        (row.enabled, row.state),
        (false, McpConnectionState::Disabled)
    );
    daemon.stop().await;
}
