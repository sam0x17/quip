use quip_runtime::{Settings, SettingsStore};
use quip_types::{
    ClientAction, ClientRequest, ExtensionStatus, ResourceSource, ServerResponse, ServerResult,
};
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    process::Command,
};

const DOCUMENT: &str = r#"schema_version = 1
revision = 0
system_prompt = "Preserve this prompt"

[execution]
mode = "journal_only"

# The example from examples/hello-extension.
[extensions.hello]
enabled = false # keep this comment
command = "/opt/quip/quip-hello-extension"

[extensions.other]
enabled = true
command = "/opt/quip/other"
args = ["--quiet"]
timeout_seconds = 5
"#;

fn command(root: &Path, arguments: &[&str]) -> Command {
    command_named(root, "extension", arguments)
}

fn command_named(root: &Path, name: &str, arguments: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_quip"));
    command
        .env_remove("HOME")
        .arg("--state-dir")
        .arg(root.join("state"))
        .arg("--config-dir")
        .arg(root.join("config"))
        .arg(name)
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
async fn offline_commands_edit_only_the_selected_extension() {
    let root = tempfile::tempdir().unwrap();
    assert_eq!(output(root.path(), &["list"]).await, json!([]));
    assert!(!root.path().join("config").exists());
    let store = SettingsStore::open(root.path().join("config")).unwrap();
    let created = store.initialize(Settings::default()).unwrap();
    store.update_document(&created.stamp, DOCUMENT).unwrap();
    assert_eq!(
        output(root.path(), &["list"]).await,
        json!([
            {
                "name": "hello",
                "enabled": false,
                "command": "/opt/quip/quip-hello-extension",
                "args": [],
                "timeout_seconds": 60
            },
            {
                "name": "other",
                "enabled": true,
                "command": "/opt/quip/other",
                "args": ["--quiet"],
                "timeout_seconds": 5
            }
        ])
    );
    let revision = store.load().unwrap().settings.revision;
    let enabled = output(root.path(), &["enable", "hello"]).await;
    assert_eq!(
        enabled,
        json!({"name": "hello", "enabled": true, "settings_revision": revision + 1})
    );
    // Repeating a request is a no-op that reports the same revision.
    assert_eq!(output(root.path(), &["enable", "hello"]).await, enabled);
    let unknown = command(root.path(), &["enable", "missing"])
        .output()
        .await
        .unwrap();
    assert!(!unknown.status.success());
    // `extensions` is an alias.
    let disabled = command_named(root.path(), "extensions", &["disable", "other"])
        .output()
        .await
        .unwrap();
    assert!(disabled.status.success(), "{disabled:?}");
    let disabled: Value = serde_json::from_slice(&disabled.stdout).unwrap();
    assert_eq!(disabled["settings_revision"], revision + 2);
    let snapshot = store.load().unwrap();
    assert_eq!(snapshot.settings.system_prompt, "Preserve this prompt");
    assert!(snapshot.settings.extensions.get("hello").unwrap().enabled);
    assert!(!snapshot.settings.extensions.get("other").unwrap().enabled);
    assert!(
        snapshot
            .toml
            .contains("# The example from examples/hello-extension.")
    );
    assert!(snapshot.toml.contains("enabled = true # keep this comment"));
    assert!(!root.path().join("state").exists());
}

#[tokio::test]
async fn status_queries_the_daemon_and_selects_every_extension_of_a_name() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let state = root.path().join("state");
    std::fs::create_dir(&state).unwrap();
    let listener = UnixListener::bind(state.join("daemon.sock")).unwrap();
    let hello = |project_root: Option<&str>| ExtensionStatus {
        name: "hello".into(),
        enabled: true,
        running_sessions: 2,
        identity: Some("quip-hello-extension 0.1.0".into()),
        tools: vec!["ext__hello__greet".into()],
        commands: vec!["hello".into()],
        panels: vec!["status".into()],
        last_error: None,
        source: if project_root.is_some() {
            ResourceSource::Project
        } else {
            ResourceSource::Global
        },
        project_root: project_root.map(str::to_owned),
    };
    // A project extension shares its name with the global one.
    let statuses = vec![
        hello(None),
        ExtensionStatus {
            name: "other".into(),
            enabled: false,
            running_sessions: 0,
            identity: None,
            tools: Vec::new(),
            commands: Vec::new(),
            panels: Vec::new(),
            last_error: Some("extension request timed out".into()),
            source: ResourceSource::Global,
            project_root: None,
        },
        hello(Some("/work/project")),
    ];
    let daemon = async {
        // One connection for each command below.
        for _ in 0..2 {
            tokio::time::timeout(Duration::from_secs(8), async {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let request: ClientRequest = serde_json::from_str(&line).unwrap();
                assert!(matches!(request.action, ClientAction::GetExtensionStatus));
                let response = ServerResponse {
                    version: request.version,
                    request_id: request.request_id,
                    result: Ok(ServerResult::ExtensionStatuses(statuses.clone())),
                };
                let mut bytes = serde_json::to_vec(&response).unwrap();
                bytes.push(b'\n');
                stream.write_all(&bytes).await.unwrap();
            })
            .await
            .unwrap();
        }
    };
    let commands = async {
        let found = output(root.path(), &["status", "hello"]).await;
        let unknown = command(root.path(), &["status", "missing"])
            .output()
            .await
            .unwrap();
        (found, unknown)
    };
    let (_, (found, unknown)) = tokio::join!(daemon, commands);
    assert_eq!(
        found,
        serde_json::to_value([&statuses[0], &statuses[2]]).unwrap()
    );
    assert!(!unknown.status.success());
    assert!(unknown.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&unknown.stderr),
        "quip: unknown extension\n"
    );
}
