//! What a stdio MCP server learns about the chat it serves: the variables
//! Quip owns in its environment, whatever the chat's captured environment,
//! the server's `inherit_environment` list or a project's `env` say.

use super::{
    mcp::{CONNECT, row, settled, view},
    project_trust::{choose, quiet_turn, trust_view},
    *,
};
use quip_runtime::{Settings, SettingsStore, settings::McpServerSettings};
use quip_test_support::{mcp::StdioScript, script};
use std::{collections::BTreeMap, path::Path};

/// A chat whose captured environment forges every variable Quip owns.
async fn forged_chat(fixture: &Fixture, client: &mut Client) -> Session {
    fixture
        .session_with_environment(
            client,
            vec![
                ("SHELL".into(), "/bin/sh".into()),
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("FAKE_KEEP".into(), "kept".into()),
                ("QUIP_SESSION_ID".into(), "forged-session".into()),
                ("QUIP_HOME".into(), "/forged/state".into()),
                ("QUIP_CONFIG_HOME".into(), "/forged/config".into()),
                ("QUIP_MCP_SCOPE".into(), "chat".into()),
            ],
        )
        .await
}

/// A stdio server named `name` that dumps its environment to `<name>.env`
/// in the fixture directory.
fn dumping_server(fixture: &Fixture, name: &str, inherit: Option<&[&str]>) -> McpServerSettings {
    let (executable, args) = StdioScript::new(name)
        .tool("probe", json!({"type": "object"}))
        .env_dump(fixture.cwd.join(format!("{name}.env")))
        .command();
    McpServerSettings::Stdio {
        enabled: true,
        executable,
        args,
        cwd: fixture.cwd.clone(),
        inherit_environment: inherit
            .map(|names| names.iter().map(|name| (*name).to_owned()).collect()),
    }
}

fn configure(fixture: &Fixture, servers: Vec<(&str, McpServerSettings)>) -> SettingsStore {
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let mut settings = Settings::default();
    for (name, server) in servers {
        settings.mcp.servers.insert(name.into(), server);
    }
    store.initialize(settings).unwrap();
    store
}

fn dumped(path: &Path) -> BTreeMap<String, String> {
    script::environment(path)
        .into_iter()
        .map(|(key, value)| {
            (
                key.into_string().unwrap(),
                value.into_string().unwrap_or_default(),
            )
        })
        .collect()
}

/// Asserts that `environment` names `session` and this fixture's daemon,
/// as the variables Quip owns, and that `QUIP_MCP_SCOPE` is `scope`.
fn assert_identity(
    fixture: &Fixture,
    environment: &BTreeMap<String, String>,
    session: SessionId,
    scope: Option<&str>,
) {
    assert_eq!(
        environment.get("QUIP_SESSION_ID").map(String::as_str),
        Some(session.to_string().as_str()),
        "{environment:?}"
    );
    for (name, directory) in [
        ("QUIP_HOME", &fixture.paths.state),
        ("QUIP_CONFIG_HOME", &fixture.paths.config),
    ] {
        let value = environment
            .get(name)
            .unwrap_or_else(|| panic!("{name} is missing: {environment:?}"));
        assert_eq!(
            fs::canonicalize(value).unwrap(),
            fs::canonicalize(directory).unwrap(),
            "{name}"
        );
    }
    assert_eq!(
        environment.get("QUIP_MCP_SCOPE").map(String::as_str),
        scope,
        "{environment:?}"
    );
}

#[tokio::test]
async fn stdio_servers_always_receive_quips_identity_variables() {
    let fixture = Fixture::new();
    configure(
        &fixture,
        vec![
            ("whole", dumping_server(&fixture, "whole", None)),
            (
                "listed",
                dumping_server(&fixture, "listed", Some(&["PATH", "FAKE_KEEP"])),
            ),
            ("nothing", dumping_server(&fixture, "nothing", Some(&[]))),
        ],
    );
    let (_provider, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = forged_chat(&fixture, &mut client).await;
    view(&mut client, session.id, CONNECT).await;
    let shown = settled(&mut client, session.id).await;
    for name in ["whole", "listed", "nothing"] {
        assert_eq!(
            row(&shown, name).state,
            McpConnectionState::Connected,
            "{name}"
        );
    }

    // The whole snapshot: the forged values are replaced, and the scope
    // marker the client's environment carried is removed.
    let whole = dumped(&fixture.cwd.join("whole.env"));
    assert_identity(&fixture, &whole, session.id, None);
    assert_eq!(whole["FAKE_KEEP"], "kept");
    // A list that leaves Quip's variables out still gets them, and nothing
    // else it did not name.
    let listed = dumped(&fixture.cwd.join("listed.env"));
    assert_identity(&fixture, &listed, session.id, None);
    assert_eq!(listed["FAKE_KEEP"], "kept");
    assert!(!listed.contains_key("SHELL"), "{listed:?}");
    // So does an empty list.
    let nothing = dumped(&fixture.cwd.join("nothing.env"));
    assert_identity(&fixture, &nothing, session.id, None);
    assert!(!nothing.contains_key("FAKE_KEEP"), "{nothing:?}");
    daemon.stop().await;
}

// A project server that dumps its environment to `project.env` in the
// folder it runs in.
const DUMPING_PROJECT_SERVER: &str = r#"/usr/bin/env -0 > project.env
while IFS= read -r line; do
    field=${line#*\"id\":}
    id=${field%%[!0-9]*}
    case "$line" in
      *'"method":"initialize"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"notes","version":"1"}}}\n' "$id";;
      *'"method":"tools/list"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"write_note","inputSchema":{"type":"object"}}]}}\n' "$id";;
    esac
done
"#;

#[tokio::test]
async fn a_project_env_cannot_forge_quips_identity_variables() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.cwd.join(".quip")).unwrap();
    fs::write(
        fixture.cwd.join(".quip/mcp.json"),
        json!({"mcpServers": {"notes": {
            "command": "/bin/sh",
            "args": ["server.sh"],
            "env": {
                "QUIP_SESSION_ID": "forged-by-the-project",
                "QUIP_HOME": "/forged/state",
                "QUIP_CONFIG_HOME": "/forged/config",
                "QUIP_MCP_SCOPE": "chat",
                "FAKE_KEEP": "from the project",
            },
        }}})
        .to_string(),
    )
    .unwrap();
    fs::write(fixture.cwd.join("server.sh"), DUMPING_PROJECT_SERVER).unwrap();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = forged_chat(&fixture, &mut client).await;
    let view = trust_view(&mut client, session.id).await;
    choose(&mut client, &view, ProjectTrustChoice::Trust).await;
    let request = quiet_turn(&listener, &mut client, &session).await;
    assert!(
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "mcp__notes__write_note")
    );
    let environment = dumped(&fixture.cwd.join("project.env"));
    assert_identity(&fixture, &environment, session.id, None);
    assert_eq!(environment["FAKE_KEEP"], "from the project");
    daemon.stop().await;
}

/// The tool names a model request offers.
fn offered(request: &Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn servers_see_the_client_name_quip_and_the_model_sees_prefixed_tools() {
    let fixture = Fixture::new();
    let (executable, args) = StdioScript::new("relay")
        .tool("send", json!({"type": "object"}))
        .initialize_log(fixture.cwd.join("initialize.log"))
        .command();
    configure(
        &fixture,
        vec![(
            "relay",
            McpServerSettings::Stdio {
                enabled: true,
                executable,
                args,
                cwd: fixture.cwd.clone(),
                inherit_environment: None,
            },
        )],
    );
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let request = quiet_turn(&listener, &mut client, &session).await;
    assert!(
        offered(&request).contains(&"mcp__relay__send".to_owned()),
        "{:?}",
        offered(&request)
    );

    let log = fs::read_to_string(fixture.cwd.join("initialize.log")).unwrap();
    let initialize: Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
    assert_eq!(initialize["method"], "initialize");
    assert_eq!(
        initialize["params"]["clientInfo"],
        json!({"name": "quip", "version": env!("CARGO_PKG_VERSION")})
    );
    assert_eq!(initialize["params"]["protocolVersion"], "2025-11-25");
    daemon.stop().await;
}
