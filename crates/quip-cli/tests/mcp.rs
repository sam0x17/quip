use quip_runtime::{Settings, SettingsStore};
use quip_types::{
    ClientAction, ClientRequest, McpServerStatus, McpTransport, ResourceSource, ServerResponse,
    ServerResult,
};
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    process::Command,
};

fn command(root: &Path, arguments: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_quip"));
    command
        .env_remove("HOME")
        .arg("--state-dir")
        .arg(root.join("state"))
        .arg("--config-dir")
        .arg(root.join("config"))
        .arg("mcp")
        .args(arguments)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

async fn output(root: &Path, arguments: &[&str]) -> Value {
    let output = command(root, arguments).output().await.unwrap();
    assert!(output.status.success(), "{:?}", output);
    serde_json::from_slice(&output.stdout).unwrap()
}

#[tokio::test]
async fn offline_commands_update_only_the_selected_server() {
    let root = tempfile::tempdir().unwrap();
    assert_eq!(output(root.path(), &["list"]).await, json!([]));
    assert!(!root.path().join("config").exists());
    let settings = Settings::from_toml(
        r#"
schema_version = 1
revision = 0
system_prompt = "Preserve this prompt"

[execution]
mode = "journal_only"

[mcp.servers.local]
transport = "stdio"
enabled = false
executable = "/bin/sh"
cwd = "/tmp"
args = ["fixture-argument"]

[mcp.servers.remote]
transport = "streamable_http"
enabled = true
url = "https://example.invalid/mcp"
auth = { kind = "environment", name = "FIXTURE_TOKEN" }
"#,
    )
    .unwrap();
    let store = SettingsStore::open(root.path().join("config")).unwrap();
    store.initialize(settings).unwrap();
    assert_eq!(
        output(root.path(), &["list"]).await,
        json!([
            {"name": "local", "transport": "stdio", "enabled": false},
            {"name": "remote", "transport": "streamable_http", "enabled": true}
        ])
    );
    let enabled = output(root.path(), &["enable", "local"]).await;
    assert_eq!(enabled["enabled"], true);
    assert_eq!(enabled["settings_revision"], 1);
    assert_eq!(output(root.path(), &["enable", "local"]).await, enabled);
    let unknown = command(root.path(), &["enable", "missing"])
        .output()
        .await
        .unwrap();
    assert!(!unknown.status.success());
    assert!(unknown.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&unknown.stderr),
        "quip: unknown MCP server\n"
    );
    assert_eq!(
        output(root.path(), &["disable", "remote"]).await["settings_revision"],
        2
    );
    let snapshot = store.load().unwrap();
    assert_eq!(snapshot.settings.system_prompt, "Preserve this prompt");
    assert!(snapshot.settings.mcp.servers["local"].enabled());
    assert!(!snapshot.settings.mcp.servers["remote"].enabled());
    assert!(!root.path().join("state").exists());
}

#[tokio::test]
async fn status_queries_the_daemon_and_selects_a_server() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let state = root.path().join("state");
    std::fs::create_dir(&state).unwrap();
    let listener = UnixListener::bind(state.join("daemon.sock")).unwrap();
    let status = McpServerStatus {
        name: "fixture".into(),
        transport: McpTransport::StreamableHttp,
        enabled: true,
        connected_sessions: 2,
        last_error: Some("MCP request timed out".into()),
        source: ResourceSource::Global,
        project_root: None,
    };
    let (_, result) = tokio::join!(
        async {
            tokio::time::timeout(Duration::from_secs(8), async {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let request: ClientRequest = serde_json::from_str(&line).unwrap();
                assert!(matches!(request.action, ClientAction::GetMcpStatus));
                let response = ServerResponse {
                    version: request.version,
                    request_id: request.request_id,
                    result: Ok(ServerResult::McpStatuses(vec![status.clone()])),
                };
                let mut bytes = serde_json::to_vec(&response).unwrap();
                bytes.push(b'\n');
                stream.write_all(&bytes).await.unwrap();
            })
            .await
            .unwrap();
        },
        output(root.path(), &["status", "fixture"]),
    );
    assert_eq!(result, serde_json::to_value(status).unwrap());
}
