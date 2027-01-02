//! A different daemon environment must never stand in for a stored snapshot.
use super::{
    journal::{client, receipt},
    mail::request,
    tools::completed,
    *,
};
use quip_runtime::{
    Client, EnvironmentStore, RuntimeError, Settings, SettingsStore,
    settings::{ExtensionSettings, McpConnectionScope, McpServerSettings},
};
use quip_test_support::{
    bounded::{bounded, eventually},
    canary::{Canary, SecretScan},
    extension::ExtensionScript,
    mcp::StdioScript,
    provider::FakeProvider,
    script, sse,
    store_oracle::consistent,
};
use quip_types::{
    ClientAction, Command as Action, CommandId, CommandRequest, CommandResult, EnvironmentProblem,
    ErrorCode, ErrorDetail, Message, NodeId, Role, RunId, ServerResult, Session, SessionId,
    UserShellAction, UserShellRequest, UserShellStatus,
};
use serde_json::json;
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs,
    time::Duration,
};

pub(super) async fn boot<'a>(
    dirs: &'a RuntimeDirs,
    provider: &FakeProvider,
    label: &str,
) -> ProcessDaemon<'a> {
    let mut daemon = ProcessDaemon::spawn(
        Path::new(QUIP),
        dirs,
        &[
            (format!("QUIP_{label}_ONLY").into(), "1".into()),
            ("HOME".into(), dirs.config.clone().into()),
        ],
        &["--endpoint", &provider.endpoint()],
        None,
    );
    daemon.ready().await;
    daemon
}

pub(super) async fn stop(daemon: &mut ProcessDaemon<'_>) {
    use rustix::process::{Pid, Signal, kill_process};
    assert!(daemon.try_wait().is_none());
    kill_process(
        Pid::from_raw(daemon.id().try_into().unwrap()).unwrap(),
        Signal::TERM,
    )
    .unwrap();
    eventually("foreground daemon exit", DEFAULT, || {
        daemon.try_wait().is_some_and(|status| {
            assert!(status.success(), "{status}");
            true
        })
    })
    .await;
}

pub(super) fn capture(dirs: &RuntimeDirs, secrets: &[Canary]) -> (Session, Output) {
    let output = run(
        cli(dirs)
            .env("LANG", "C.UTF-8")
            .env("QUIP_E_ONLY", "1")
            .envs(secrets.iter().map(|secret| (&secret.name, &secret.value)))
            .args(["session", "new", "--name", "private environment"]),
        &[],
    );
    assert!(output.status.success());
    let ServerResult::Command(receipt) = serde_json::from_slice(&output.stdout).unwrap() else {
        panic!("expected receipt")
    };
    let CommandResult::Session(chat) = receipt.result else {
        panic!("expected session")
    };
    let snapshot = EnvironmentStore::open(&dirs.state)
        .unwrap()
        .load(chat.environment.unwrap())
        .unwrap();
    for marker in secrets {
        assert!(
            snapshot
                .iter()
                .any(|(k, v)| k == OsStr::new(&marker.name) && v == OsStr::new(&marker.value))
        );
    }
    (chat, output)
}

fn recorders(dirs: &RuntimeDirs, mut settings: Settings) {
    let (executable, args) = StdioScript::new("catalog")
        .tool("list", json!({"type":"object"}))
        .env_dump(dirs.cwd.join("mcp"))
        .pid_file(dirs.cwd.join("mcp.pid"))
        .command();
    settings.mcp.servers.insert(
        "catalog".into(),
        McpServerSettings::Stdio {
            enabled: true,
            executable,
            args,
            cwd: dirs.cwd.clone(),
            inherit_environment: Some(vec!["QUIP_E_ONLY".into()]),
            connection_scope: McpConnectionScope::Chat,
        },
    );
    let (executable, args) = ExtensionScript::new("notes")
        .tool("save", json!({"type":"object"}))
        .env_dump(dirs.cwd.join("extension"))
        .pid_file(dirs.cwd.join("extension.pid"))
        .command();
    let mut extension = ExtensionSettings::new(executable);
    extension.enabled = true;
    extension.args = args;
    settings.extensions.insert("notes", extension);
    SettingsStore::open(&dirs.config)
        .unwrap()
        .initialize(settings)
        .unwrap();
}

fn begin(chat: &Session, expected_revision: u64) -> ClientAction {
    ClientAction::StartTurn(Box::new(CommandRequest::new(Action::BeginTurn {
        id: RunId::new(),
        session_id: chat.id,
        branch_id: chat.active_branch,
        expected_revision,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, "Exercise the fixture."),
        supersede: None,
        from_queue: None,
    })))
}

pub(super) async fn turn(rpc: &mut Client, chat: &Session) -> RunId {
    let ServerResult::Branch(branch) = request(
        rpc,
        ClientAction::GetBranch {
            branch_id: chat.active_branch,
        },
    )
    .await
    else {
        panic!("expected branch")
    };
    let CommandResult::Run(run) = receipt(rpc, begin(chat, branch.context_revision))
        .await
        .result
    else {
        panic!("expected run")
    };
    completed(rpc, run.id).await;
    run.id
}

fn shell(chat: &Session) -> UserShellRequest {
    UserShellRequest {
        id: CommandId::new(),
        session_id: chat.id,
        branch_id: chat.active_branch,
        command: "/usr/bin/env -0 > user".into(),
        exclude_from_context: true,
    }
}

async fn user_dump(rpc: &mut Client, chat: &Session) {
    let shell = shell(chat);
    bounded(async {
        loop {
            let start = ClientAction::UserShell(Box::new(UserShellAction::Start(shell.clone())));
            match rpc.request(start).await {
                Ok(_) => break,
                Err(RuntimeError::Remote(error)) if error.code == ErrorCode::Busy => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                _ => panic!("user command refused"),
            }
        }
        loop {
            let inspect = UserShellAction::Inspect {
                scope: shell.scope(),
                id: shell.id,
            };
            let ServerResult::UserShell(Some(result)) =
                request(rpc, ClientAction::UserShell(Box::new(inspect))).await
            else {
                panic!("missing user shell record")
            };
            match result.status {
                UserShellStatus::Running => tokio::time::sleep(Duration::from_millis(10)).await,
                UserShellStatus::Completed { exit_code: 0 } => break,
                _ => panic!("user shell dump failed"),
            }
        }
    })
    .await;
}

async fn stored(rpc: &mut Client, session_id: SessionId) -> Session {
    let ServerResult::Session(session) =
        request(rpc, ClientAction::GetSession { session_id }).await
    else {
        panic!("expected session")
    };
    session
}

fn check_dump(dirs: &RuntimeDirs, chat: &Session, private: &Canary, kind: &str) {
    let cwd = if kind == "mcp" {
        dirs.cwd.as_path()
    } else {
        Path::new(chat.effective_cwd())
    };
    let path = cwd.join(kind);
    let mut dump = script::environment(&path);
    fs::remove_file(path).unwrap(); // The next boot must produce its own dump.
    for key in ["_", "SHLVL", "OLDPWD"] {
        dump.remove(OsStr::new(key));
    }
    // Core Foundation can supply the current user's text encoding when
    // any of the recorders starts, even with a cleared environment.
    #[cfg(target_os = "macos")]
    if let Some(encoding) = dump.remove(OsStr::new("__CF_USER_TEXT_ENCODING")) {
        let mut fields = encoding
            .to_str()
            .unwrap()
            .split(':')
            .map(|field| u32::from_str_radix(field.strip_prefix("0x").unwrap(), 16).unwrap());
        assert_eq!(fields.next(), Some(rustix::process::geteuid().as_raw()));
        assert!(fields.next().is_some() && fields.next().is_some());
        assert!(fields.next().is_none());
    }
    let mut expected: BTreeMap<OsString, OsString> = BTreeMap::from([
        ("QUIP_E_ONLY".into(), "1".into()),
        ("QUIP_SESSION_ID".into(), chat.id.to_string().into()),
        ("QUIP_HOME".into(), dirs.state.clone().into()),
        ("QUIP_CONFIG_HOME".into(), dirs.config.clone().into()),
        ("PWD".into(), cwd.into()),
    ]);
    // Tool launches are distinguished from a shell the user ran directly.
    if kind != "user" {
        expected.insert("QUIP_TOOL_PROCESS".into(), "1".into());
    }
    if kind == "mcp" {
        expected.insert("QUIP_MCP_SCOPE".into(), "chat".into());
    } else {
        expected.extend([
            (OsString::from("HOME"), OsString::from(dirs.path())),
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("SHELL".into(), "/bin/sh".into()),
            ("LANG".into(), "C.UTF-8".into()),
            (private.name.as_str().into(), private.value.as_str().into()),
        ]);
    }
    assert_eq!(
        dump.keys().collect::<Vec<_>>(),
        expected.keys().collect::<Vec<_>>(),
        "{kind}"
    );
    for (name, value) in expected {
        assert!(
            dump[&name] == value,
            "incorrect {kind} binding for {name:?}"
        );
    }
}

#[tokio::test]
async fn shell_user_shell_mcp_and_extension_see_one_snapshot_before_and_after_restart() {
    for crash in [false, true] {
        let dirs = RuntimeDirs::new("env");
        recorders(&dirs, Settings::default());
        let secret = Canary::new("private");
        let dump = sse::reply_then_tool(
            "dump",
            "bash",
            json!({"command": "/usr/bin/env -0 > shell"}),
        );
        let provider = FakeProvider::start(vec![
            dump.clone(),
            sse::answer("First."),
            dump,
            sse::answer("Second."),
        ])
        .await;
        let mut owner = boot(&dirs, &provider, "A").await;
        let (chat, _) = capture(&dirs, std::slice::from_ref(&secret));
        for boot_number in 1..=2 {
            let mut rpc = client(&dirs).await;
            let current = stored(&mut rpc, chat.id).await;
            assert_eq!(current.environment, chat.environment);
            turn(&mut rpc, &chat).await;
            user_dump(&mut rpc, &chat).await;
            for kind in ["shell", "user", "mcp", "extension"] {
                check_dump(&dirs, &chat, &secret, kind);
            }
            drop(rpc);
            if crash && boot_number == 1 {
                owner.sigkill();
            } else {
                stop(&mut owner).await;
            }
            if boot_number == 1 {
                owner = boot(&dirs, &provider, "B").await;
            }
        }
        let requests = provider.finish().await;
        assert_eq!(requests.len(), 4);
        SecretScan::new()
            .bytes("model requests", serde_json::to_vec(&requests).unwrap())
            .assert_absent(&[secret]);
        consistent(&dirs.state.join("journal.sqlite3"));
    }
}

#[tokio::test]
async fn a_missing_snapshot_blocks_dispatch_without_falling_back() {
    for problem in [EnvironmentProblem::Missing, EnvironmentProblem::Invalid] {
        let dirs = RuntimeDirs::new("bad-env");
        recorders(&dirs, Settings::default());
        let provider = FakeProvider::start(vec![]).await;
        let mut first = boot(&dirs, &provider, "A").await;
        let (chat, _) = capture(&dirs, &[]);
        first.sigkill();
        let path = dirs
            .state
            .join("environments")
            .join(format!("{}.json", chat.environment.unwrap()));
        if problem == EnvironmentProblem::Missing {
            fs::remove_file(path).unwrap();
        } else {
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_len(8)
                .unwrap();
        }
        let mut second = boot(&dirs, &provider, "B").await;
        let mut rpc = client(&dirs).await;
        for action in [
            begin(&chat, 0),
            ClientAction::UserShell(Box::new(UserShellAction::Start(shell(&chat)))),
        ] {
            let Err(RuntimeError::Remote(error)) = bounded(rpc.request(action)).await else {
                panic!("expected refusal")
            };
            assert_eq!(error.code, ErrorCode::InvalidRequest);
            assert_eq!(
                error.detail,
                Some(ErrorDetail::EnvironmentUnavailable {
                    session_id: chat.id,
                    environment: chat.environment,
                    problem,
                })
            );
            assert!(
                error
                    .message
                    .contains(&format!("quip session refresh-env {}", chat.id))
            );
            assert!(!error.message.contains("QUIP_B_ONLY"));
        }
        assert!(history(&mut rpc, chat.active_branch).await.is_empty());
        drop(rpc);
        stop(&mut second).await;
        assert!(provider.finish().await.is_empty());
        for name in ["user", "mcp.pid", "extension.pid"] {
            assert!(!dirs.cwd.join(name).exists());
        }
        consistent(&dirs.state.join("journal.sqlite3"));
    }
}

#[tokio::test]
async fn child_agent_dispatch_inherits_the_parent_snapshot() {
    worktree_child(None).await;
}

#[tokio::test]
async fn child_agent_dispatch_on_another_model_inherits_the_parent_snapshot() {
    worktree_child(Some("alternate")).await;
}

// Research agents cannot use shell or MCP. Exercise both through a child
// with full permissions in an isolated checkout. The server has a fixed
// directory and a per-chat connection, while the shell uses the checkout.
async fn worktree_child(requested: Option<&str>) {
    use super::{
        agents::git,
        mail::{active, next, send},
    };
    use quip_runtime::{ExecutionSettings, ExternalQwenSettings};
    use quip_test_support::provider::COMPLETIONS_PATH;
    use quip_types::{AgentPermissions, AgentWorkspace};
    use tokio::net::TcpListener;
    let dirs = RuntimeDirs::new("child-env");
    git(&dirs.cwd, &["init", "-q", "-b", "main"]);
    git(&dirs.cwd, &["config", "user.name", "Fixture User"]);
    git(
        &dirs.cwd,
        &["config", "user.email", "fixture@example.invalid"],
    );
    git(&dirs.cwd, &["commit", "-qm", "initial", "--allow-empty"]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}{COMPLETIONS_PATH}",
        listener.local_addr().unwrap()
    );
    recorders(
        &dirs,
        Settings {
            execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
                endpoint,
                model: "primary".into(),
                additional_models: vec!["alternate".into()],
                ..Default::default()
            }),
            ..Settings::default()
        },
    );
    let mut owner = ProcessDaemon::spawn(
        Path::new(QUIP),
        &dirs,
        &[("QUIP_A_ONLY".into(), "1".into())],
        &[],
        None,
    );
    owner.ready().await;
    let secret = Canary::new("child");
    let (root, _) = capture(&dirs, std::slice::from_ref(&secret));
    let mut spawn = cli(&dirs);
    spawn.args([
        "agents",
        &root.id.to_string(),
        "spawn",
        "Check the fixture.",
        "--workspace",
        "worktree",
    ]);
    if let Some(model) = requested {
        spawn.args(["--model", model]);
    }
    success(&mut spawn, &[]);
    let (call, first) = next(&listener).await;
    let mut rpc = client(&dirs).await;
    let ServerResult::Agents(children) = request(
        &mut rpc,
        ClientAction::ListAgents {
            parent_id: root.id,
            after: None,
            limit: 8,
            visible_only: false,
            include_capacity: false,
        },
    )
    .await
    else {
        panic!("expected agent list")
    };
    let [child] = children.as_slice() else {
        panic!("expected one child")
    };
    let expected = requested.unwrap_or("primary");
    assert_eq!(child.model, expected);
    assert_eq!(first["model"], expected);
    assert_eq!(child.permissions, AgentPermissions::FULL);
    let AgentWorkspace::Worktree { directory, .. } = &child.workspace else {
        panic!("expected a worktree")
    };
    let child_run = active(&mut rpc, child.id).await;
    assert!(
        first["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "mcp__catalog__list")
    );
    let chat = stored(&mut rpc, child.id).await;
    assert_eq!(chat.environment, root.environment);
    assert_eq!(chat.effective_cwd(), directory.as_str());
    assert_ne!(chat.effective_cwd(), root.effective_cwd());
    check_dump(&dirs, &chat, &secret, "mcp");
    send(
        call,
        sse::tool(
            "dump",
            "bash",
            json!({"command": "/usr/bin/env -0 > shell"}),
        ),
    )
    .await;
    let (call, second) = next(&listener).await;
    assert_eq!(second["model"], expected);
    check_dump(&dirs, &chat, &secret, "shell");
    send(call, sse::answer("Checked.")).await;
    let (call, parent) = next(&listener).await;
    assert_eq!(parent["model"], "primary");
    assert_eq!(
        stored(&mut rpc, root.id).await.environment,
        root.environment
    );
    completed(&mut rpc, child_run.id).await;
    let run = active(&mut rpc, root.id).await;
    send(call, sse::answer("Complete.")).await;
    completed(&mut rpc, run.id).await;
    drop(rpc);
    stop(&mut owner).await;
    SecretScan::new()
        .bytes(
            "child and parent requests",
            serde_json::to_vec(&[first, second, parent]).unwrap(),
        )
        .assert_absent(&[secret]);
    consistent(&dirs.state.join("journal.sqlite3"));
}
