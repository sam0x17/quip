#![cfg(all(feature = "client", feature = "server"))]

//! Extension commands through the session RPC's `prompt` against a daemon
//! in this process that launches `examples/hello-extension`. The binary is
//! built once per test process into its own directory under the workspace
//! target directory, unless `QUIP_TEST_HELLO_EXTENSION` names a prebuilt
//! copy. Building it needs the workspace, so the runtime package leaves out
//! this target and keeps the other session RPC tests in `rpc`.

use quip_runtime::{
    Client, Settings, SettingsStore,
    chat_setup::PreparedSetup,
    rpc::{RpcExit, RpcSelection, RpcTuning},
    settings::ExtensionSettings,
};
use quip_types::*;
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Mutex, OnceLock},
    time::Duration,
};
use tokio::time::sleep;

// The extension tests use part of the shared harness.
#[allow(dead_code)]
#[path = "rpc/support.rs"]
mod support;
use support::*;

fn hello_extension() -> PathBuf {
    static BINARY: OnceLock<PathBuf> = OnceLock::new();
    static BUILD: Mutex<()> = Mutex::new(());
    let _build = BUILD.lock().unwrap_or_else(|error| error.into_inner());
    BINARY
        .get_or_init(|| {
            if let Some(path) = std::env::var_os("QUIP_TEST_HELLO_EXTENSION") {
                return path.into();
            }
            let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            // A relative target directory is made absolute against the
            // workspace, where the build runs.
            let target = std::env::var_os("CARGO_TARGET_DIR")
                .map(|dir| workspace.join(dir))
                .unwrap_or_else(|| workspace.join("target"))
                .join("hello-extension-fixture");
            let status = std::process::Command::new(option_env!("CARGO").unwrap_or("cargo"))
                .current_dir(&workspace)
                .args([
                    "build",
                    "--quiet",
                    "--locked",
                    "--offline",
                    "-p",
                    "quip-hello-extension",
                    "--target-dir",
                ])
                .arg(&target)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .status()
                .expect("cargo must be available to build the example extension");
            assert!(status.success(), "building quip-hello-extension failed");
            fs::canonicalize(target.join("debug/quip-hello-extension")).unwrap()
        })
        .clone()
}

/// Enables the hello extension with `args` before the daemon starts.
fn configure(fixture: &Fixture, args: &[&str]) {
    let mut extension = ExtensionSettings::new(hello_extension());
    extension.enabled = true;
    extension.args = args.iter().map(|arg| (*arg).to_owned()).collect();
    extension.timeout_seconds = 60;
    let mut settings = Settings::default();
    settings.extensions.insert("hello", extension);
    SettingsStore::open(&fixture.paths.config)
        .unwrap()
        .initialize(settings)
        .unwrap();
}

/// A daemon with the hello extension and the RPC bound to a chat of it.
async fn start(fixture: &Fixture, args: &[&str]) -> (Daemon, Client, Host) {
    configure(fixture, args);
    let (_listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let session = fixture.session(&mut client, "extensions").await;
    let options = fixture.options(
        RpcSelection::Existing(session.id),
        PreparedSetup::default(),
        RpcTuning::default(),
    );
    let (host, _) = fixture.rpc(options, 1024 * 1024).await;
    (daemon, client, host)
}

async fn statuses(client: &mut Client) -> Vec<ExtensionStatus> {
    let ServerResult::ExtensionStatuses(statuses) =
        ask(client, ClientAction::GetExtensionStatus).await
    else {
        panic!("expected extension status");
    };
    statuses
}

#[tokio::test]
async fn a_prompt_naming_an_extension_command_runs_it_and_shows_its_outcome() {
    let fixture = Fixture::new();
    let (daemon, _client, mut host) = start(&fixture, &[]).await;

    let (handled, records) = host
        .call_among_events(json!({"id": "hello", "type": "prompt", "message": "/hello Grace"}))
        .await;
    assert_eq!(data(&handled), &json!({"disposition": "handled"}));
    let [notify, widget] = &records[..] else {
        panic!("expected a notice and a widget: {records:#?}");
    };
    assert_eq!(notify["type"], "extension_ui_request");
    assert_eq!(notify["method"], "notify");
    assert_eq!(
        notify["message"],
        "Hello, Grace!\nThis process has greeted 1 time(s)."
    );
    assert_eq!(notify["notifyType"], "info");
    assert!(notify["id"].is_string());
    assert_eq!(widget["type"], "extension_ui_request");
    assert_eq!(widget["method"], "setWidget");
    assert_eq!(widget["widgetKey"], "hello:status");
    assert_eq!(widget["widgetTitle"], "Hello extension");
    assert_eq!(
        widget["widgetLines"],
        json!([
            "Greetings: 1",
            "Last name: Grace",
            format!("Working directory: {}", fixture.cwd.display()),
        ])
    );

    // Arguments are checked before the command runs.
    let long = format!(
        "/hello {}",
        "x".repeat(MAX_EXTENSION_COMMAND_ARGUMENT_BYTES + 1)
    );
    let refused = host
        .call(json!({"id": "long", "type": "prompt", "message": long}))
        .await;
    assert_eq!(
        failure(&refused, "invalid_request"),
        "Extension command arguments exceed 16 KiB."
    );
    // An extension command never waits in the queue.
    for kind in ["steer", "follow_up"] {
        let queued = host
            .call(json!({"id": kind, "type": kind, "message": "/hello Ada"}))
            .await;
        assert_eq!(
            failure(&queued, "invalid_request"),
            "Extension command \"/hello\" cannot be queued. Use prompt() or execute the command when not streaming."
        );
    }
    // A name ends at the first space, so a newline or a tab after it makes
    // another name, which is queued like any message.
    for message in ["/hello\nAda", "/hello\tAda"] {
        let queued = host
            .call(json!({"id": "steer", "type": "steer", "message": message}))
            .await;
        assert_eq!(
            failure(&queued, "unsupported"),
            "This build does not queue messages with steer yet"
        );
    }
    // Other prompts start turns, which this build does not serve yet.
    for message in ["/goodbye", "hello", "/hello\nAda", "/hello\tAda"] {
        let other = host
            .call(json!({"id": "other", "type": "prompt", "message": message}))
            .await;
        failure(&other, "unsupported");
    }
    // The process kept its count: the refused commands never reached it.
    let (_, records) = host
        .call_among_events(json!({"id": "again", "type": "prompt", "message": "/hello"}))
        .await;
    assert_eq!(
        records[0]["message"],
        "Hello, world!\nThis process has greeted 2 time(s)."
    );
    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
}

#[tokio::test]
async fn a_failed_extension_command_writes_an_extension_error_and_is_still_handled() {
    let fixture = Fixture::new();
    let (daemon, _client, mut host) = start(&fixture, &["--fault=undeclared-panel"]).await;
    let (handled, records) = host
        .call_among_events(json!({"id": "hello", "type": "prompt", "message": "/hello Ada"}))
        .await;
    assert_eq!(data(&handled), &json!({"disposition": "handled"}));
    let [error] = &records[..] else {
        panic!("expected one extension error: {records:#?}");
    };
    assert_eq!(error["type"], "extension_error");
    assert_eq!(error["extensionPath"], "command:hello");
    assert_eq!(error["event"], "command");
    assert_eq!(error["extension"], "hello");
    assert!(
        error["error"]
            .as_str()
            .unwrap()
            .contains("undeclared panel secret"),
        "{error}"
    );
    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
}

#[tokio::test]
async fn cancelling_an_extension_command_closes_its_connection_and_the_daemon_cancels_it() {
    let fixture = Fixture::new();
    let (daemon, mut client, mut host) = start(&fixture, &["--fault=hang-on-command"]).await;
    host.send_all(&[json!({"id": "hang", "type": "prompt", "message": "/hello Ada"})])
        .await;
    bounded(async {
        while statuses(&mut client).await[0].running_sessions == 0 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    // The command runs beside the commands read after it.
    let state = host.call(json!({"id": "state", "type": "get_state"})).await;
    data(&state);
    host.send_all(&[json!({"id": "stop", "type": "cancel", "targetId": "hang"})])
        .await;
    let answers = host.responses(2).await;
    assert_eq!(data(&answers["stop"][0]), &json!({"state": "cancelled"}));
    assert_eq!(
        failure(&answers["hang"][0], "cancelled"),
        "Request cancelled"
    );
    // This extension ignores the cancel, so its process is stopped after
    // the grace period.
    let error = bounded(async {
        loop {
            let [status] = &statuses(&mut client).await[..] else {
                panic!("expected one extension");
            };
            if status.running_sessions == 0
                && let Some(error) = &status.last_error
            {
                break error.clone();
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(error.contains("after cancellation"), "{error}");
    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
}
