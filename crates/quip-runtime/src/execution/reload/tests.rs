use crate::{
    Client, EnvironmentStore, ExecutionConfig, RuntimeError, RuntimePaths,
    resources::SLOW_DISCOVERY, serve_with_executor,
};
use quip_types::*;
use std::{
    fs,
    future::Future,
    io::ErrorKind,
    os::unix::fs::DirBuilderExt,
    path::Path,
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

/// The terminal's request connection gives up after this long.
const WORKER_TIMEOUT: Duration = Duration::from_secs(2);
/// The terminal's side connections wait this long for a reload.
const SIDE_TIMEOUT: Duration = Duration::from_secs(30);
const SKILLS: usize = 300;

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), future)
        .await
        .expect("the daemon answered in time")
}

async fn ask(client: &mut Client, action: ClientAction) -> ServerResult {
    bounded(client.request(action)).await.unwrap()
}

/// Many skill directories, each with a `SKILL.md`.
fn skill_tree(home: &Path) {
    for index in 0..SKILLS {
        let directory = home.join(format!(".codex/skills/skill-{index:03}"));
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join("SKILL.md"),
            format!("---\nname: skill-{index:03}\ndescription: Skill {index}.\n---\nbody"),
        )
        .unwrap();
    }
}

fn session(reply: ServerResult) -> Session {
    let ServerResult::Command(outcome) = reply else {
        panic!("expected a command receipt, got {reply:?}");
    };
    let CommandResult::Session(session) = outcome.result else {
        panic!("expected a chat");
    };
    session
}

async fn connect(paths: &RuntimePaths) -> Client {
    bounded(async {
        loop {
            match Client::connect(paths).await {
                Ok(client) => break client,
                Err(RuntimeError::Io(error))
                    if matches!(
                        error.kind(),
                        ErrorKind::NotFound | ErrorKind::ConnectionRefused
                    ) => {}
                Err(error) => panic!("could not connect to the daemon: {error}"),
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
}

/// A reload whose skill discovery takes longer than the terminal's request
/// connection waits still answers on the connection that sent it, within
/// the side connection's timeout. While it runs, the supervisor and the
/// connection that keeps an ephemeral chat bound answer at once, and the
/// chat stays bound to that connection.
#[tokio::test]
async fn a_slow_reload_answers_on_its_own_connection_and_holds_up_no_other() {
    let directory = tempfile::Builder::new()
        .prefix("quip-reload-")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = RuntimePaths::new(
        directory.path().join("state"),
        directory.path().join("config"),
    )
    .unwrap();
    let cwd = directory.path().join("project");
    let home = directory.path().join("home");
    for path in [&paths.state, &paths.config, &cwd] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    skill_tree(&home);
    let config = ExecutionConfig::qwen(
        // No turn runs, so nothing connects to this endpoint.
        "http://127.0.0.1:9/v1/chat/completions",
        "fixture",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let daemon = tokio::spawn(serve_with_executor(paths.clone(), config, async {
        let _ = stopped.await;
    }));

    // A chat whose skill discovery takes 2.5 seconds, reloaded from its own
    // connection, as the terminal reloads a chat on a side connection.
    let mut side = connect(&paths).await;
    let delay = WORKER_TIMEOUT + Duration::from_millis(500);
    let environment = EnvironmentStore::open(&paths.state)
        .unwrap()
        .save(vec![
            ("HOME".into(), home.clone().into()),
            (SLOW_DISCOVERY.into(), delay.as_millis().to_string().into()),
        ])
        .unwrap();
    let slow = session(
        ask(
            &mut side,
            ClientAction::Execute(Box::new(CommandRequest::new(Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: cwd.to_string_lossy().into_owned(),
                name: "slow skills".into(),
                environment: Some(environment),
                tools: None,
            }))),
        )
        .await,
    );
    // The terminal's worker connection holds an ephemeral chat, which lives
    // only while a connection holds it.
    let mut worker = connect(&paths).await;
    let ephemeral = session(
        ask(
            &mut worker,
            ClientAction::OpenEphemeral {
                request: Box::new(CommandRequest::new(Command::CreateSession {
                    id: SessionId::new(),
                    branch_id: BranchId::new(),
                    parent_id: None,
                    cwd: cwd.to_string_lossy().into_owned(),
                    name: String::new(),
                    environment: None,
                    tools: None,
                })),
                environment: InlineEnvironment(String::new()),
            },
        )
        .await,
    );
    let reloading = Instant::now();
    let reload = tokio::spawn(async move {
        tokio::time::timeout(
            SIDE_TIMEOUT,
            side.request(ClientAction::ReloadSessionResources {
                session_id: slow.id,
            }),
        )
        .await
    });

    tokio::time::sleep(Duration::from_millis(300)).await;
    while reloading.elapsed() < WORKER_TIMEOUT {
        assert!(!reload.is_finished(), "the reload was not slow");
        let asked = Instant::now();
        let ServerResult::McpSession(view) = ask(
            &mut worker,
            ClientAction::Mcp(Box::new(McpSessionRequest {
                session_id: ephemeral.id,
                action: McpSessionAction::View {
                    connect: false,
                    keepalive: true,
                },
            })),
        )
        .await
        else {
            panic!("expected the ephemeral chat's MCP view");
        };
        assert_eq!(view.session_id, ephemeral.id);
        let ServerResult::Session(session) = ask(
            &mut worker,
            ClientAction::GetSession {
                session_id: ephemeral.id,
            },
        )
        .await
        else {
            panic!("expected the ephemeral chat");
        };
        assert_eq!(session.id, ephemeral.id);
        assert!(
            asked.elapsed() < Duration::from_millis(500),
            "{:?}",
            asked.elapsed()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let reply = reload
        .await
        .unwrap()
        .expect("the reload answered within the side timeout")
        .unwrap();
    let elapsed = reloading.elapsed();
    assert!(elapsed >= delay, "{elapsed:?}");
    let ServerResult::ResourcesReloaded(reloaded) = reply else {
        panic!("expected the reloaded resources, got {reply:?}");
    };
    assert_eq!(reloaded.mcp, McpReload::Restarted);
    // The skills shipped with Quip are listed after the tree's.
    assert_eq!(
        reloaded.inventory.skills.len(),
        SKILLS + quip_tools::skills::BUILTIN_SKILLS.len()
    );
    assert!(reloaded.inventory.skill_diagnostics.is_empty());

    // The worker connection still holds the ephemeral chat.
    let ServerResult::Session(session) = ask(
        &mut worker,
        ClientAction::GetSession {
            session_id: ephemeral.id,
        },
    )
    .await
    else {
        panic!("expected the ephemeral chat");
    };
    assert!(!session.archived);
    let ServerResult::BoundSession {
        session,
        ephemeral: true,
    } = ask(
        &mut worker,
        ClientAction::BindSession {
            session_id: ephemeral.id,
        },
    )
    .await
    else {
        panic!("expected the ephemeral chat to stay bound");
    };
    assert_eq!(session.id, ephemeral.id);
    drop(worker);
    stop.send(()).unwrap();
    bounded(daemon).await.unwrap().unwrap();
}
