//! The daemon and its two-socket client both map the same installed test
//! executable. Only the service manager and inference provider are local
//! stand-ins. No real service, user storage or credential is used.
use super::*;
use crate::service::mounted;
use std::path::PathBuf;

mod terminal;

const DAEMON: &str = "server::secret_review::journey::mounted::daemon";
const CLIENT: &str = "server::secret_review::journey::mounted::client";

// These two children run alone. Record only a source location on
// failure. Private process output must stay out of test diagnostics.
fn trace_failure(actor: &'static str) {
    std::panic::set_hook(Box::new(move |failure| {
        if let Some(location) = failure.location() {
            let _ = fs::write(
                format!("failed-{actor}"),
                format!("{}:{}", location.file(), location.line()),
            );
        }
    }));
}

fn helper() -> PathBuf {
    let path = PathBuf::from(std::env::var_os("QUIP_TEST_REVIEW_GIT_HELPER").unwrap());
    assert!(path.is_absolute() && path.is_file());
    path
}

#[tokio::test]
#[ignore = "requires the isolated command helper and a stripped test image"]
async fn installed_private_turn() {
    mounted::launch(DAEMON, &helper()).await;
}

#[tokio::test]
#[ignore = "client subprocess of installed_private_turn"]
async fn client() {
    trace_failure("terminal");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    let (status, root, branch, run, stale): (
        LifecycleStatus,
        SessionId,
        BranchId,
        Option<RunId>,
        Option<(CommandId, CommandId)>,
    ) = serde_json::from_str(&line).unwrap();
    assert_eq!(status.identity.executable, std::env::current_exe().unwrap());
    assert_ne!(status.identity.pid, std::process::id());
    let home = std::env::current_dir().unwrap();
    assert_eq!(status.identity.state_dir, home.join("state"));
    assert_eq!(status.identity.config_dir, home.join("config"));
    terminal::exercise(status, root, branch, run, stale).await;
}

fn journal(paths: &RuntimePaths) {
    assert!(paths.database().is_file());
    for item in fs::read_dir(&paths.state).unwrap() {
        let item = item.unwrap();
        if item
            .file_name()
            .to_string_lossy()
            .starts_with("journal.sqlite3")
        {
            assert!(item.file_type().unwrap().is_file());
            public_only(&fs::read(item.path()).unwrap());
        }
    }
}

fn launch_terminal(home: &Path) -> tokio::process::Child {
    Process::new(std::env::current_exe().unwrap())
        .env_clear()
        .env("HOME", home)
        .env("TMPDIR", home)
        .args([
            "--ignored",
            "--exact",
            "--color",
            "never",
            "--test-threads",
            "1",
            CLIENT,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

#[tokio::test]
#[ignore = "daemon subprocess of installed_private_turn"]
async fn daemon() {
    trace_failure("service");
    let (expected, paths) = mounted::read();
    let home = std::env::current_dir().unwrap();
    let project = home.join("project");
    fs::DirBuilder::new().mode(0o700).create(&project).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = ExecutionConfig::qwen(
        &format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        ),
        "fixture-qwen",
        helper(),
        65_536,
        4096,
    )
    .unwrap();
    config.skill_settings.enabled = false;

    // The child waits on its inherited pipe until the real daemon identity
    // and startup receipt have been read back from the private installation.
    let peer = launch_terminal(&home);
    let audit = Arc::new(Audit {
        pid: peer.id().unwrap().into(),
        manager: Some(Default::default()),
        ..Audit::default()
    });
    let (ready, started) = oneshot::channel();
    let (stop, stopped) = oneshot::channel::<()>();
    let options = ServeOptions {
        service_id: Some(expected.identity.service_id.clone().unwrap()),
        review_peer: Some(audit.clone()),
        execution: Some(config),
        on_ready: Some(Box::new(move |identity| {
            ready.send(identity.clone()).unwrap();
            Ok(())
        })),
        ..Default::default()
    };
    let server = tokio::spawn(serve_with_options(paths.clone(), options, async {
        let _ = stopped.await;
    }));
    let actual = started.await.unwrap();
    assert_eq!(actual.executable, expected.identity.executable);
    assert_eq!(actual.pid, expected.identity.pid);
    assert_eq!(actual.service_id, expected.identity.service_id);
    mounted::applied(&paths, &actual);
    let mut observer = Client::connect(&paths).await.unwrap();
    let ServerResult::Lifecycle(status) = observer
        .request(ClientAction::Lifecycle(LifecycleCommand::Inspect))
        .await
        .unwrap()
    else {
        panic!("no lifecycle reply")
    };
    assert_eq!(status.identity, actual);
    assert!(status.admission_open && status.generation == 0);
    assert!(
        audit
            .manager
            .as_ref()
            .unwrap()
            .set(mounted::runner(&paths, &status))
            .is_ok()
    );

    let root = SessionId::new();
    let branch = BranchId::new();
    let env = EnvironmentStore::open(&paths.state)
        .unwrap()
        .save([
            ("HOME".into(), home.as_os_str().to_owned()),
            ("PATH".into(), "/usr/bin:/bin".into()),
        ])
        .unwrap();
    let create = Command::CreateSession {
        id: root,
        branch_id: branch,
        parent_id: None,
        cwd: project.to_str().unwrap().into(),
        name: "Installed fixture".into(),
        environment: Some(env),
        tools: None,
    };
    assert!(
        matches!(observer.request(ClientAction::Execute(Box::new(CommandRequest::new(create)))).await.unwrap(),
        ServerResult::Command(receipt) if matches!(receipt.result,CommandResult::Session(_)))
    );
    enum Visit {
        Initial,
        LoseForeground,
        Replacement,
    }
    let mut previous = None;
    let mut terminal = Some(peer);
    for visit in [Visit::Initial, Visit::LoseForeground, Visit::Replacement] {
        let mut peer = terminal.take().unwrap_or_else(|| launch_terminal(&home));
        let pid = peer.id().unwrap();
        let stale = if matches!(visit, Visit::Initial) {
            None
        } else {
            assert_ne!(pid, audit.pid.swap(pid, Ordering::AcqRel));
            // Both new foreground clients must reject the first pair.
            Some((
                *audit.registration.get().unwrap(),
                *audit.attachment.get().unwrap(),
            ))
        };
        let run = (!matches!(visit, Visit::LoseForeground)).then(RunId::new);
        let mut pipe = peer.stdin.take().unwrap();
        let mut line = serde_json::to_vec(&(&status, root, branch, run, stale)).unwrap();
        line.push(b'\n');
        pipe.write_all(&line).await.unwrap();
        if let Some(run) = run {
            previous = Some(
                Box::pin(family::installed_run(
                    &listener,
                    &mut observer,
                    root,
                    run,
                    previous,
                ))
                .await,
            );
            assert!(matches!(
                observer.request(ClientAction::GetRun { run_id: run }).await.unwrap(),
                ServerResult::Run(done) if done.state == RunState::Completed
            ));
            assert!(observer.unknown_tools(root).await.unwrap().is_empty());
            if matches!(visit, Visit::Replacement) {
                pipe.write_all(b".").await.unwrap();
            } else {
                // Simulate terminal loss without a client cleanup request. The
                // daemon, home, saved chat and service generation all survive.
                peer.start_kill().unwrap();
            }
        }
        drop(pipe);
        let output = peer.wait_with_output().await.unwrap();
        public_only(&output.stdout);
        public_only(&output.stderr);
        if matches!(visit, Visit::Initial) {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(output.status.signal(), Some(9));
            journal(&paths);
            continue;
        }
        let passed = format!("test {CLIENT} ... ok");
        assert!(
            output.status.success()
                && output
                    .stdout
                    .split(|&c| c == b'\n')
                    .any(|line| line == passed.as_bytes())
        );
        if matches!(visit, Visit::LoseForeground) {
            assert!(matches!(
                observer
                    .request(ClientAction::GetActiveRun { session_id: root })
                    .await
                    .unwrap(),
                ServerResult::ActiveRun(None)
            ));
        }
    }
    assert!(audit.responses.load(Ordering::Relaxed) > 0);
    journal(&paths);
    drop(observer);
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
    journal(&paths);
    inspect(&project);
}
