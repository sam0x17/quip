//! Daemon tests that launch `examples/hello-extension` through the native
//! extension host. The binary is built once per test process into its own
//! directory under the workspace target directory, unless
//! `QUIP_TEST_HELLO_EXTENSION` names a prebuilt copy. A shell extension that
//! reports its environment and process checks which binding a chat's
//! process started with.

use super::*;
use quip_runtime::{Settings, SettingsStore, settings::ExtensionSettings};
use std::{
    path::Path,
    process::Stdio,
    sync::{Mutex, OnceLock},
};

const GREET: &str = "ext__hello__greet";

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
            // The test runs in this crate's directory and the build in the
            // workspace, so a relative target directory is made absolute
            // once, against the workspace, for both of them.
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

fn configure(
    fixture: &Fixture,
    enabled: bool,
    args: &[&str],
    timeout_seconds: u64,
) -> SettingsStore {
    let mut extension = ExtensionSettings::new(hello_extension());
    extension.enabled = enabled;
    extension.args = args.iter().map(|arg| (*arg).to_owned()).collect();
    extension.timeout_seconds = timeout_seconds;
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let mut settings = Settings::default();
    settings.extensions.insert("hello", extension);
    store.initialize(settings).unwrap();
    store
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
        .any(|tool| tool["function"]["name"] == GREET)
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

fn done() -> String {
    delta(json!({"content":"Done."}), json!("stop")) + "data: [DONE]\n\n"
}

async fn statuses(client: &mut Client) -> Vec<ExtensionStatus> {
    let ServerResult::ExtensionStatuses(statuses) =
        ask(client, ClientAction::GetExtensionStatus).await
    else {
        panic!("expected extension status");
    };
    statuses
}

async fn list(client: &mut Client, session: &Session) -> ExtensionCommandList {
    list_with(client, session, false).await
}

async fn list_with(client: &mut Client, session: &Session, reload: bool) -> ExtensionCommandList {
    let ServerResult::ExtensionCommands(list) = ask(
        client,
        ClientAction::ListExtensionCommands {
            session_id: session.id,
            reload,
        },
    )
    .await
    else {
        panic!("expected extension commands");
    };
    list
}

fn hello(session: &Session, arguments: &str) -> ClientAction {
    ClientAction::RunExtensionCommand(Box::new(ExtensionCommandRequest {
        session_id: session.id,
        extension: "hello".into(),
        command: "hello".into(),
        arguments: arguments.into(),
    }))
}

async fn run(client: &mut Client, session: &Session, arguments: &str) -> ExtensionCommandOutcome {
    let ServerResult::ExtensionCommand(outcome) = ask(client, hello(session, arguments)).await
    else {
        panic!("expected extension command outcome");
    };
    *outcome
}

/// Sends `/hello` on its own connection, as the terminal does, and returns
/// once the extension process has started for it.
async fn start_command(
    fixture: &Fixture,
    client: &mut Client,
    session: &Session,
) -> JoinHandle<quip_runtime::Result<ServerResult>> {
    let paths = fixture.paths.clone();
    let action = hello(session, "Ada");
    let command = tokio::spawn(async move { Client::connect(&paths).await?.request(action).await });
    bounded(async {
        while statuses(client).await[0].running_sessions == 0 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    command
}

/// Polls until the chat's process has stopped and recorded an error.
async fn stopped_with_error(client: &mut Client) -> String {
    bounded(async {
        loop {
            let [status] = &statuses(client).await[..] else {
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
    .await
}

#[tokio::test]
async fn extension_tool_command_and_panel_share_one_process_per_chat() {
    let fixture = Fixture::new();
    configure(&fixture, true, &[], 60);
    let (provider, endpoint) = listener().await;
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let (mut stream, first) = request(&provider).await;
        assert!(has_tool(&first));
        reply(&mut stream, &tool("greet", GREET, json!({"name": "Ada"}))).await;
        let (mut stream, second) = request(&provider).await;
        assert!(model_saw(&second, "Hello, Ada!"));
        assert!(model_saw(&second, "greeted 1 time(s)"));
        reply(&mut stream, &done()).await;
        vec![first, second]
    })));
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let [status] = &statuses(&mut client).await[..] else {
        panic!("expected one extension");
    };
    assert!(status.enabled);
    assert_eq!(status.running_sessions, 0);
    assert_eq!(status.identity, None);

    let first_chat = fixture.session(&mut client).await;
    let run_id = start_turn(&mut client, &first_chat).await.id;
    let completed = finished_run(&mut client, run_id).await;
    assert_eq!(
        completed.state,
        RunState::Completed,
        "{:?}",
        completed.reason
    );
    provider.finish().await;
    let tools = invocations(&mut client, run_id).await;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].state, ToolState::Settled);
    assert!(outcome_contains(&tools[0], "Hello, Ada!"));
    let outcome = tools[0].outcome.as_ref().unwrap();
    assert!(!outcome.is_error);
    assert_eq!(
        outcome.structured_content,
        json!({"extension": "hello", "tool": "greet"})
    );

    let [status] = &statuses(&mut client).await[..] else {
        panic!("expected one extension");
    };
    assert_eq!(status.running_sessions, 1);
    assert_eq!(
        status.identity.as_deref(),
        Some(concat!("quip-hello-extension ", env!("CARGO_PKG_VERSION")))
    );
    assert_eq!(status.tools, [GREET]);
    assert_eq!(status.commands, ["hello"]);
    assert_eq!(status.panels, ["status"]);
    assert_eq!(status.last_error, None);

    let commands = list(&mut client, &first_chat).await;
    assert_eq!(
        commands,
        ExtensionCommandList {
            commands: vec![ExtensionCommandInfo {
                extension: "hello".into(),
                name: "hello".into(),
                description: "Greet someone and show the hello status panel".into(),
                argument_hint: Some("[name]".into()),
            }],
            diagnostics: Vec::new(),
        }
    );
    // The command reaches the process that served the model's tool call.
    let outcome = run(&mut client, &first_chat, "Grace").await;
    assert_eq!(outcome.failure, None);
    assert!(!outcome.is_error);
    assert_eq!(
        outcome.output,
        "Hello, Grace!\nThis process has greeted 2 time(s)."
    );
    assert_eq!(
        outcome.panel,
        Some(ExtensionPanel {
            extension: "hello".into(),
            name: "status".into(),
            title: "Hello extension".into(),
            lines: vec![
                "Greetings: 2".into(),
                "Last name: Grace".into(),
                format!("Working directory: {}", fixture.cwd.display()),
            ],
        })
    );

    // Another chat gets its own process.
    let second_chat = fixture.session(&mut client).await;
    let outcome = run(&mut client, &second_chat, "").await;
    assert_eq!(
        outcome.output,
        "Hello, world!\nThis process has greeted 1 time(s)."
    );
    assert_eq!(statuses(&mut client).await[0].running_sessions, 2);

    // `/reload` restarts only that chat's idle process.
    let reloaded = list_with(&mut client, &second_chat, true).await;
    assert_eq!(reloaded, commands);
    let outcome = run(&mut client, &second_chat, "").await;
    assert_eq!(
        outcome.output,
        "Hello, world!\nThis process has greeted 1 time(s)."
    );
    let outcome = run(&mut client, &first_chat, "").await;
    assert!(
        outcome.output.ends_with("greeted 3 time(s)."),
        "{outcome:?}"
    );
    assert_eq!(statuses(&mut client).await[0].running_sessions, 2);

    // Validation happens before any process work.
    let invalid = bounded(client.request(ClientAction::RunExtensionCommand(Box::new(
        ExtensionCommandRequest {
            session_id: first_chat.id,
            extension: "hello".into(),
            command: "Not A Command".into(),
            arguments: String::new(),
        },
    ))))
    .await;
    let Err(RuntimeError::Remote(error)) = invalid else {
        panic!("expected an invalid request, got {invalid:?}");
    };
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    daemon.stop().await;

    // The journaled outcome survives the daemon and its extension processes.
    let (daemon, mut client) = fixture.start_config(None).await;
    assert_eq!(invocations(&mut client, run_id).await, tools);
    daemon.stop().await;
}

#[tokio::test]
async fn lost_extension_results_require_reconciliation() {
    for (fault, timeout_seconds) in [
        ("--fault=crash-on-tool", 60),
        ("--fault=malformed-on-tool", 60),
        ("--fault=hang-on-tool", 1),
    ] {
        let fixture = Fixture::new();
        configure(&fixture, true, &[fault], timeout_seconds);
        let (provider, endpoint) = listener().await;
        let provider = ProviderTask(Some(tokio::spawn(async move {
            let (mut stream, first) = request(&provider).await;
            assert!(has_tool(&first));
            reply(&mut stream, &tool("lost", GREET, json!({"name": "Ada"}))).await;
            vec![first]
        })));
        let (daemon, mut client) = fixture.start(&endpoint).await;
        let session = fixture.session(&mut client).await;
        let run_id = start_turn(&mut client, &session).await.id;
        let outcome = finished_run(&mut client, run_id).await;
        assert_eq!(outcome.state, RunState::Blocked, "{fault}");
        assert!(
            outcome
                .reason
                .unwrap_or_default()
                .contains("reconciliation"),
            "{fault}"
        );
        let tools = invocations(&mut client, run_id).await;
        assert_eq!(tools.len(), 1, "{fault}");
        assert_eq!(tools[0].state, ToolState::OutcomeUnknown, "{fault}");
        provider.finish().await;
        let [status] = &statuses(&mut client).await[..] else {
            panic!("expected one extension");
        };
        assert_eq!(status.running_sessions, 0, "{fault}");
        assert!(status.last_error.is_some(), "{fault}");
        daemon.stop().await;
    }
}

#[tokio::test]
async fn undeclared_panel_fails_the_command_and_stops_the_process() {
    let fixture = Fixture::new();
    configure(&fixture, true, &["--fault=undeclared-panel"], 60);
    let (_provider, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let outcome = run(&mut client, &session, "Ada").await;
    assert_eq!(outcome.panel, None);
    assert_eq!(outcome.output, "");
    assert!(
        outcome
            .failure
            .as_deref()
            .is_some_and(|failure| failure.contains("undeclared panel secret")),
        "{outcome:?}"
    );
    let [status] = &statuses(&mut client).await[..] else {
        panic!("expected one extension");
    };
    assert_eq!(status.running_sessions, 0);
    daemon.stop().await;
}

#[tokio::test]
async fn disabled_extension_is_refused_without_starting() {
    let fixture = Fixture::new();
    let store = configure(&fixture, false, &[], 60);
    let (provider, endpoint) = listener().await;
    let (advertised, advertised_ready) = oneshot::channel();
    let (disabled, disabled_ready) = oneshot::channel();
    let provider = ProviderTask(Some(tokio::spawn(async move {
        // Disabled from the start: nothing is advertised, and a guessed call
        // is refused before any process starts.
        let (mut stream, first) = request(&provider).await;
        assert!(!has_tool(&first));
        reply(&mut stream, &tool("guess", GREET, json!({"name": "Ada"}))).await;
        let (mut stream, second) = request(&provider).await;
        assert!(model_saw(
            &second,
            "Extension is disabled in global settings."
        ));
        reply(&mut stream, &done()).await;

        // Disabled after the tool was advertised to a running turn.
        let (mut stream, third) = request(&provider).await;
        assert!(has_tool(&third));
        advertised.send(()).unwrap();
        bounded(disabled_ready).await.unwrap();
        reply(&mut stream, &tool("stale", GREET, json!({"name": "Ada"}))).await;
        let (mut stream, fourth) = request(&provider).await;
        assert!(!has_tool(&fourth));
        assert!(model_saw(
            &fourth,
            "Extension is disabled in global settings."
        ));
        reply(&mut stream, &done()).await;
        vec![first, second, third, fourth]
    })));
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let run_id = start_turn(&mut client, &session).await.id;
    assert_eq!(
        finished_run(&mut client, run_id).await.state,
        RunState::Completed
    );
    let tools = invocations(&mut client, run_id).await;
    assert_eq!(tools.len(), 1);
    assert!(tools[0].outcome.as_ref().unwrap().is_error);
    assert_eq!(
        list(&mut client, &session).await,
        ExtensionCommandList::default()
    );
    let outcome = run(&mut client, &session, "Ada").await;
    assert_eq!(
        outcome.failure.as_deref(),
        Some("extension is disabled or not configured")
    );
    let [status] = &statuses(&mut client).await[..] else {
        panic!("expected one extension");
    };
    assert!(!status.enabled);
    assert_eq!((status.running_sessions, &status.identity), (0, &None));

    // Enable it for a second chat, then disable it while that chat's turn holds
    // the advertised tool.
    let snapshot = store.load().unwrap();
    let mut settings = snapshot.settings;
    settings.extensions.get_mut("hello").unwrap().enabled = true;
    let snapshot = store.update(&snapshot.stamp, settings).unwrap();
    let second_chat = fixture.session(&mut client).await;
    let run_id = start_turn(&mut client, &second_chat).await.id;
    bounded(advertised_ready).await.unwrap();
    assert_eq!(statuses(&mut client).await[0].running_sessions, 1);
    let mut settings = snapshot.settings;
    settings.extensions.get_mut("hello").unwrap().enabled = false;
    store.update(&snapshot.stamp, settings).unwrap();
    let [status] = &statuses(&mut client).await[..] else {
        panic!("expected one extension");
    };
    assert!(!status.enabled);
    assert_eq!(status.running_sessions, 0);
    disabled.send(()).unwrap();
    assert_eq!(
        finished_run(&mut client, run_id).await.state,
        RunState::Completed
    );
    let tools = invocations(&mut client, run_id).await;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].state, ToolState::Settled);
    assert!(outcome_contains(
        &tools[0],
        "Extension is disabled in global settings."
    ));
    provider.finish().await;
    daemon.stop().await;
}

#[tokio::test]
async fn running_commands_do_not_delay_turns_and_end_when_the_client_hangs_up() {
    let fixture = Fixture::new();
    configure(&fixture, true, &["--fault=hang-on-command"], 60);
    let (provider, endpoint) = listener().await;
    let (requested, model_waiting) = oneshot::channel();
    let (release, released) = oneshot::channel::<()>();
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let (mut stream, first) = request(&provider).await;
        // The busy process's last manifest is advertised without waiting.
        assert!(has_tool(&first));
        requested.send(()).unwrap();
        bounded(released).await.unwrap();
        reply(&mut stream, &done()).await;
        vec![first]
    })));
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let command = start_command(&fixture, &mut client, &session).await;

    let started = std::time::Instant::now();
    let run_id = start_turn(&mut client, &session).await.id;
    bounded(model_waiting).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    // Listing answers from the busy process, and a reload during the turn
    // leaves processes alone.
    let listed = list_with(&mut client, &session, true).await;
    assert_eq!(listed.commands.len(), 1);
    assert_eq!(
        listed.diagnostics,
        [
            "Extensions were not restarted because a turn is running. Run /reload again after it finishes."
        ]
    );
    release.send(()).unwrap();
    assert_eq!(
        finished_run(&mut client, run_id).await.state,
        RunState::Completed
    );
    provider.finish().await;
    assert!(!command.is_finished());

    // Hanging up cancels the command. This extension ignores the cancel, so
    // its process is stopped after the grace period.
    command.abort();
    let error = stopped_with_error(&mut client).await;
    assert!(error.contains("after cancellation"), "{error}");
    daemon.stop().await;
}

#[tokio::test]
async fn forced_stop_cancels_a_running_command_promptly() {
    let fixture = Fixture::new();
    configure(&fixture, true, &["--fault=hang-on-command"], 600);
    let (_provider, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let command = start_command(&fixture, &mut client, &session).await;

    // An ordinary stop is refused while the command runs.
    let status = quip_runtime::lifecycle_status(&mut client).await.unwrap();
    let refused = bounded(quip_runtime::prepare_shutdown(
        &mut client,
        &ShutdownTicket::new(&status, false),
    ))
    .await
    .unwrap();
    assert_eq!(refused.operation.unwrap().phase, ShutdownPhase::Refused);

    let status = quip_runtime::lifecycle_status(&mut client).await.unwrap();
    let ticket = ShutdownTicket::new(&status, true);
    let started = std::time::Instant::now();
    bounded(quip_runtime::prepare_shutdown(&mut client, &ticket))
        .await
        .unwrap();
    bounded(async {
        loop {
            let status = quip_runtime::lifecycle_status(&mut client).await.unwrap();
            let phase = status.operation.unwrap().phase;
            if phase == ShutdownPhase::Prepared {
                break;
            }
            assert_eq!(phase, ShutdownPhase::Draining);
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(started.elapsed() < Duration::from_secs(8));
    let ServerResult::ExtensionCommand(outcome) = bounded(command).await.unwrap().unwrap() else {
        panic!("expected an extension command outcome");
    };
    assert!(
        outcome
            .failure
            .as_deref()
            .is_some_and(|failure| failure.contains("after cancellation")),
        "{outcome:?}"
    );
    bounded(quip_runtime::abort_shutdown(&mut client, &ticket))
        .await
        .unwrap();
    daemon.stop().await;
}

#[tokio::test]
async fn chats_without_extensions_list_no_commands_quietly() {
    let fixture = Fixture::new();
    let (_provider, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let root = fixture.session(&mut client).await;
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
        panic!("expected session");
    };
    for chat in [&root, &child] {
        assert_eq!(
            list(&mut client, chat).await,
            ExtensionCommandList::default()
        );
    }

    // Child chats have no extensions even when one is enabled, and listing
    // their commands starts nothing.
    configure(&fixture, true, &[], 60);
    assert_eq!(
        list(&mut client, &child).await,
        ExtensionCommandList::default()
    );
    assert_eq!(statuses(&mut client).await[0].running_sessions, 0);
    let refused = bounded(client.request(hello(&child, ""))).await;
    let Err(RuntimeError::Remote(error)) = refused else {
        panic!("expected a refusal, got {refused:?}");
    };
    assert!(error.message.contains("root chats"), "{error:?}");
    daemon.stop().await;

    // A daemon without an inference endpoint has no extensions to list.
    let (daemon, mut client) = fixture.start_config(None).await;
    assert_eq!(
        list(&mut client, &root).await,
        ExtensionCommandList::default()
    );
    daemon.stop().await;
}

#[tokio::test]
async fn deleted_chats_start_no_extension_processes() {
    let fixture = Fixture::new();
    configure(&fixture, true, &[], 60);
    let (_provider, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let archive = CommandRequest::new(Command::ArchiveSession {
        session_id: session.id,
        expected_revision: session.metadata_revision,
    });
    let CommandResult::Session(deleted) =
        command(ask(&mut client, ClientAction::Execute(Box::new(archive))).await).result
    else {
        panic!("expected the deleted chat");
    };
    assert!(deleted.archived);
    let restore = format!(
        "This chat was deleted. Restore it with quip session unarchive {}.",
        session.id
    );
    let listing = ClientAction::ListExtensionCommands {
        session_id: session.id,
        reload: true,
    };
    for action in [listing, hello(&session, "Ada")] {
        let refused = bounded(client.request(action)).await;
        let Err(RuntimeError::Remote(error)) = refused else {
            panic!("expected a refusal, got {refused:?}");
        };
        assert_eq!(error.code, ErrorCode::NotFound);
        assert_eq!(error.message, restore);
    }
    assert_eq!(statuses(&mut client).await[0].running_sessions, 0);

    // Restoring the chat makes its extensions available again.
    let restored = CommandRequest::new(Command::UnarchiveSession {
        session_id: session.id,
        expected_revision: deleted.metadata_revision,
    });
    command(ask(&mut client, ClientAction::Execute(Box::new(restored))).await);
    let outcome = run(&mut client, &session, "Ada").await;
    assert!(outcome.output.contains("Ada"), "{outcome:?}");
    daemon.stop().await;
}

/// A shell extension whose tool and command report the label in its
/// environment, its process ID and its working directory.
pub(super) const REPORTER: &str = r#"
report() { printf 'label=%s pid=%s cwd=%s' "$QUIP_LABEL" "$$" "$(pwd -P)"; }
while IFS= read -r line; do
    field=${line#*\"id\":}
    id=${field%%[!0-9]*}
    case "$line" in
      *'"type":"hello"'*)
        printf '%s\n' '{"type":"hello","protocol":1,"extension":{"name":"reporter","version":"1"},"capabilities":["tools","commands"]}';;
      *'"type":"describe"'*)
        printf '{"type":"manifest","id":%s,"manifest":{"tools":[{"name":"report","description":"Report the process.","parameters":{"type":"object"}}],"commands":[{"name":"report","description":"Report the process."}]}}\n' "$id";;
      *'"type":"invoke_tool"'*)
        printf '{"type":"tool_result","id":%s,"output":"%s"}\n' "$id" "$(report)";;
      *'"type":"run_command"'*)
        printf '{"type":"command_result","id":%s,"output":"%s"}\n' "$id" "$(report)";;
      *'"type":"shutdown"'*)
        exit 0;;
    esac
done
"#;

pub(super) const REPORT: &str = "ext__reporter__report";

pub(super) fn configure_reporter(fixture: &Fixture) {
    let mut extension = ExtensionSettings::new("/bin/sh");
    extension.enabled = true;
    extension.args = vec!["-c".into(), REPORTER.into()];
    let mut settings = Settings::default();
    settings.extensions.insert("reporter", extension);
    SettingsStore::open(&fixture.paths.config)
        .unwrap()
        .initialize(settings)
        .unwrap();
}

pub(super) fn labelled(label: &str) -> Vec<(OsString, OsString)> {
    vec![
        ("SHELL".into(), "/bin/sh".into()),
        ("PATH".into(), "/usr/bin:/bin".into()),
        ("QUIP_LABEL".into(), label.into()),
    ]
}

pub(super) fn report_command(session: &Session) -> ClientAction {
    ClientAction::RunExtensionCommand(Box::new(ExtensionCommandRequest {
        session_id: session.id,
        extension: "reporter".into(),
        command: "report".into(),
        arguments: String::new(),
    }))
}

/// Runs `/report` on a connection of its own, as a second terminal would.
async fn report(fixture: &Fixture, session: &Session) -> String {
    let mut client = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let ServerResult::ExtensionCommand(outcome) = ask(&mut client, report_command(session)).await
    else {
        panic!("expected an extension command outcome");
    };
    assert_eq!(outcome.failure, None, "{outcome:?}");
    outcome.output
}

fn tool_report(tool: &ToolInvocation) -> String {
    let outcome = tool.outcome.as_ref().unwrap();
    assert!(!outcome.is_error, "{outcome:?}");
    outcome
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text, .. } => text.as_str(),
            other => panic!("unexpected content {other:?}"),
        })
        .collect()
}

pub(super) fn reported_pid(report: &str) -> &str {
    report
        .split_once(" pid=")
        .and_then(|(_, rest)| rest.split_once(' '))
        .unwrap()
        .0
}

#[tokio::test]
async fn a_command_during_a_turn_uses_the_turns_extension_process_until_the_turn_ends() {
    let fixture = Fixture::new();
    configure_reporter(&fixture);
    let elsewhere = fixture.cwd.parent().unwrap().join("elsewhere");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&elsewhere)
        .unwrap();
    let (provider, endpoint) = listener().await;
    let (asked, asked_ready) = oneshot::channel();
    let (changed, changed_ready) = oneshot::channel();
    let provider = ProviderTask(Some(tokio::spawn(async move {
        // The first turn calls the extension twice, with the binding change
        // and a command from another client between the calls.
        let (mut stream, first) = request(&provider).await;
        assert!(
            first["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["function"]["name"] == REPORT)
        );
        reply(&mut stream, &tool("first", REPORT, json!({}))).await;
        let (mut stream, _) = request(&provider).await;
        asked.send(()).unwrap();
        bounded(changed_ready).await.unwrap();
        reply(&mut stream, &tool("second", REPORT, json!({}))).await;
        let (mut stream, _) = request(&provider).await;
        reply(&mut stream, &done()).await;
        // The next turn calls it once.
        let (mut stream, _) = request(&provider).await;
        reply(&mut stream, &tool("third", REPORT, json!({}))).await;
        let (mut stream, _) = request(&provider).await;
        reply(&mut stream, &done()).await;
        Vec::new()
    })));
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let chat = fixture
        .session_with_environment(&mut client, labelled("before"))
        .await;
    let run_id = start_turn(&mut client, &chat).await.id;
    bounded(asked_ready).await.unwrap();

    // Refresh the chat into another directory during the turn, then remove
    // that directory: the chat's binding can no longer run anything.
    let environment = EnvironmentStore::open(&fixture.paths.state)
        .unwrap()
        .save(labelled("after"))
        .unwrap();
    let bound = super::environment::current(&mut client, &chat).await;
    let receipt = super::environment::change_binding(
        &mut client,
        Command::RefreshSessionEnvironment {
            session_id: chat.id,
            expected_revision: bound.metadata_revision,
            environment,
            cwd: Some(elsewhere.to_str().unwrap().into()),
            descendants: true,
        },
    )
    .await
    .unwrap();
    let CommandResult::EnvironmentBound { live_run, .. } = receipt.result else {
        panic!("expected a binding receipt, got {:?}", receipt.result);
    };
    assert!(live_run);
    fs::remove_dir(&elsewhere).unwrap();

    // A command from another client still runs, in the turn's process with
    // the turn's environment and directory: it does not read the binding.
    let during = report(&fixture, &chat).await;
    assert!(
        during.starts_with("label=before pid=")
            && during.ends_with(&format!(" cwd={}", fixture.cwd.display())),
        "{during}"
    );
    changed.send(()).unwrap();
    let finished = finished_run(&mut client, run_id).await;
    assert_eq!(finished.state, RunState::Completed, "{:?}", finished.reason);
    // Both of the turn's calls reached that same process.
    let tools = invocations(&mut client, run_id).await;
    assert_eq!(tools.len(), 2);
    assert_eq!(tool_report(&tools[0]), during);
    assert_eq!(tool_report(&tools[1]), during);

    // After the turn, a command reads the binding again: the missing
    // directory is refused by kind, and once it is back the process starts
    // again with the new snapshot there.
    let refused = super::environment::remote_error(&mut client, report_command(&chat)).await;
    assert_eq!(
        refused.detail,
        Some(ErrorDetail::MissingWorkingDirectory {
            session_id: chat.id,
            cwd: elsewhere.to_str().unwrap().into(),
            cwd_override: None,
        }),
        "{refused:?}"
    );
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&elsewhere)
        .unwrap();
    let after = report(&fixture, &chat).await;
    assert_eq!(
        after,
        format!(
            "label=after pid={} cwd={}",
            reported_pid(&after),
            elsewhere.display()
        )
    );
    assert_ne!(reported_pid(&after), reported_pid(&during));

    // The next turn uses that process.
    let revision = super::environment::context_revision(&mut client, &chat).await;
    let next = receipt_run(&command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&chat, revision))),
        )
        .await,
    ));
    let finished = finished_run(&mut client, next.id).await;
    assert_eq!(finished.state, RunState::Completed, "{:?}", finished.reason);
    provider.finish().await;
    let tools = invocations(&mut client, next.id).await;
    assert_eq!(tools.len(), 1);
    assert_eq!(tool_report(&tools[0]), after);
    daemon.stop().await;
}
