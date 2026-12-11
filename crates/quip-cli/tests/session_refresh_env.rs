//! `quip session refresh-env` against a journal-only daemon, and against a
//! fake daemon that loses replies. The client's environment is cleared and
//! set by each test, so the snapshot it captures is known.

use quip_types::*;
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command as Process, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

/// macOS adds `__CF_USER_TEXT_ENCODING` to a process's environment when it
/// is missing, so it is set here on every platform.
const BASE: [(&str, &str); 4] = [
    ("HOME", "/nonexistent-home"),
    ("PATH", "/usr/bin:/bin"),
    ("SHELL", "/bin/sh"),
    ("__CF_USER_TEXT_ENCODING", "0x1F5:0x0:0x0"),
];

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("quip-refresh-env-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        for name in ["state", "work", "other"] {
            std::fs::create_dir(root.path().join(name)).unwrap();
        }
        std::fs::set_permissions(
            root.path().join("state"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        Self { root }
    }

    fn path(&self, name: &str) -> PathBuf {
        std::fs::canonicalize(self.root.path().join(name)).unwrap()
    }

    /// `quip` with only `BASE` and `variables` in its environment.
    fn quip(&self, arguments: &[&str], variables: &[(&str, &str)]) -> Output {
        let mut command = Process::new(env!("CARGO_BIN_EXE_quip"));
        command
            .env_clear()
            .envs(BASE.iter().chain(variables).copied())
            .arg("--state-dir")
            .arg(self.path("state"))
            .arg("--config-dir")
            .arg(self.root.path().join("config"))
            .args(arguments)
            .current_dir(self.path("work"))
            .stdin(Stdio::null());
        command.output().unwrap()
    }

    fn daemon(&self) -> Daemon {
        let mut daemon = Daemon(
            Process::new(env!("CARGO_BIN_EXE_quip"))
                .env_clear()
                .envs(BASE)
                .arg("--state-dir")
                .arg(self.path("state"))
                .arg("--config-dir")
                .arg(self.root.path().join("config"))
                .args(["daemon", "run"])
                .current_dir(self.path("work"))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let socket = self.path("state").join("daemon.sock");
        let deadline = Instant::now() + Duration::from_secs(10);
        while UnixStream::connect(&socket).is_err() {
            assert!(
                daemon.0.try_wait().unwrap().is_none(),
                "daemon exited before binding"
            );
            assert!(Instant::now() < deadline, "daemon socket did not appear");
            thread::sleep(Duration::from_millis(20));
        }
        daemon
    }

    fn snapshots(&self) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(self.path("state").join("environments"))
            .map(|entries| entries.map(|entry| entry.unwrap().path()).collect())
            .unwrap_or_default();
        files.sort();
        files
    }

    fn snapshot(&self, id: EnvironmentId) -> PathBuf {
        self.path("state")
            .join("environments")
            .join(format!("{id}.json"))
    }

    fn create(&self, cwd: &Path, parent: Option<SessionId>, variables: &[(&str, &str)]) -> Session {
        let mut arguments = vec![
            "session".to_owned(),
            "new".into(),
            "--cwd".into(),
            cwd.to_str().unwrap().into(),
        ];
        if let Some(parent) = parent {
            arguments.extend(["--parent".into(), parent.to_string()]);
        }
        let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
        let output = self.quip(&arguments, variables);
        let CommandResult::Session(session) = outcome(&output).result else {
            panic!("expected a chat: {output:?}");
        };
        session
    }

    fn show(&self, id: SessionId) -> Session {
        let output = self.quip(&["session", "show", &id.to_string()], &[]);
        assert!(output.status.success(), "{output:?}");
        match serde_json::from_slice(&output.stdout).unwrap() {
            ServerResult::Session(session) => session,
            other => panic!("expected a chat, got {other:?}"),
        }
    }
}

fn outcome(output: &Output) -> CommandOutcome {
    assert!(output.status.success(), "{output:?}");
    match serde_json::from_slice(&output.stdout).unwrap() {
        ServerResult::Command(outcome) => *outcome,
        other => panic!("expected a receipt, got {other:?}"),
    }
}

fn bound(output: &Output) -> (Session, Vec<SessionId>, bool) {
    match outcome(output).result {
        CommandResult::EnvironmentBound {
            session,
            descendants,
            live_run,
        } => (session, descendants, live_run),
        other => panic!("expected a binding, got {other:?}"),
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn refused(output: &Output, code: i32, message: &str) {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = stderr(output);
    assert!(stderr.starts_with("quip: "), "{stderr}");
    assert!(stderr.contains(message), "{stderr}");
}

#[test]
fn refresh_env_rebinds_moves_and_refuses_with_snapshot_cleanup() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon();
    let (work, other) = (fixture.path("work"), fixture.path("other"));
    let captured = [("KEEP", "same"), ("CHANGE", "secret-one"), ("DROP", "gone")];
    let root = fixture.create(&work, None, &captured);
    let child = fixture.create(&work, Some(root.id), &captured);
    let id = root.id.to_string();

    // A dry run names what would change, and captures and sends nothing.
    let terminal = [("KEEP", "same"), ("CHANGE", "secret-two"), ("NEW", "added")];
    let before = fixture.snapshots();
    let output = fixture.quip(&["session", "refresh-env", &id, "--dry-run"], &terminal);
    assert!(output.status.success(), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report,
        serde_json::json!({
            "session_id": root.id,
            "environment_revision": 1,
            "variables": {"snapshot": 7, "terminal": 7},
            "added": ["NEW"],
            "removed": ["DROP"],
            "changed": ["CHANGE"],
        })
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("secret"));
    assert_eq!(fixture.snapshots(), before);

    // A refresh into another directory moves the child that shares it.
    let output = fixture.quip(
        &[
            "session",
            "refresh-env",
            &id,
            "--cwd",
            &format!("{}/../other", work.display()),
        ],
        &terminal,
    );
    let (refreshed, descendants, live_run) = bound(&output);
    assert_eq!(descendants, [child.id]);
    assert!(!live_run);
    assert_eq!(refreshed.cwd, other.to_str().unwrap());
    assert_eq!(refreshed.environment_revision(), 2);
    assert_eq!(refreshed.environment_source(), EnvironmentSource::Refreshed);
    let environment = refreshed.environment.unwrap();
    assert_ne!(Some(environment), root.environment);
    assert!(fixture.snapshot(environment).is_file());
    assert_eq!(fixture.show(root.id), refreshed);
    assert_eq!(fixture.show(child.id).cwd, other.to_str().unwrap());
    // The child kept its own snapshot, which differs from the root's.
    assert_eq!(fixture.show(child.id).environment, child.environment);
    let output = fixture.quip(&["session", "refresh-env", &id, "--dry-run"], &terminal);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["environment_revision"], 2);
    assert_eq!(report["added"], serde_json::json!([]));
    assert_eq!(report["changed"], serde_json::json!([]));

    // Without descendants, the child stays where it is.
    let output = fixture.quip(
        &[
            "session",
            "refresh-env",
            &id,
            "--cwd",
            work.to_str().unwrap(),
            "--no-descendants",
        ],
        &terminal,
    );
    let (refreshed, descendants, _) = bound(&output);
    assert!(descendants.is_empty());
    assert_eq!(refreshed.cwd, work.to_str().unwrap());
    assert_eq!(refreshed.environment_revision(), 3);
    assert_eq!(fixture.show(child.id).cwd, other.to_str().unwrap());

    // Each refusal deletes the snapshot captured for it.
    let spare = fixture.create(&work, None, &[]);
    let archive = fixture.quip(&["session", "archive", &spare.id.to_string()], &[]);
    assert!(archive.status.success(), "{archive:?}");
    let before = fixture.snapshots();
    let stale = fixture.quip(&["session", "refresh-env", &id, "--revision", "1"], &[]);
    refused(&stale, 3, "current revision is");
    let shell = fixture.quip(
        &["session", "refresh-env", &id],
        &[("SHELL", "/nonexistent/shell")],
    );
    refused(&shell, 3, "SHELL is not an existing absolute file");
    let unknown = SessionId::new().to_string();
    let missing = fixture.quip(&["session", "refresh-env", &unknown], &[]);
    assert_eq!(missing.status.code(), Some(7), "{missing:?}");
    let missing = fixture.quip(
        &["session", "refresh-env", &unknown, "--revision", "1"],
        &[],
    );
    assert_eq!(missing.status.code(), Some(7), "{missing:?}");
    let archived = fixture.quip(&["session", "refresh-env", &spare.id.to_string()], &[]);
    refused(&archived, 3, "restore this chat");
    let no_directory = fixture.quip(
        &[
            "session",
            "refresh-env",
            &id,
            "--cwd",
            other.join("missing").to_str().unwrap(),
        ],
        &[],
    );
    refused(&no_directory, 7, "--cwd");
    // A process a chat's tool started does not refresh the chat.
    let tool = fixture.quip(
        &["session", "refresh-env", &id],
        &[("QUIP_TOOL_PROCESS", "1")],
    );
    refused(
        &tool,
        3,
        "run quip session refresh-env from your own terminal",
    );
    assert_eq!(fixture.snapshots(), before);
    assert_eq!(fixture.show(root.id).environment_revision(), 3);
}

#[test]
fn dry_run_reports_a_missing_snapshot_and_names_without_values() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon();
    let chat = fixture.create(&fixture.path("work"), None, &[("OLD", "secret")]);
    std::fs::remove_file(fixture.snapshot(chat.environment.unwrap())).unwrap();
    let output = fixture.quip(
        &["session", "refresh-env", &chat.id.to_string(), "--dry-run"],
        &[("NAME\u{1b}[2J", "secret-value")],
    );
    assert!(output.status.success(), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report,
        serde_json::json!({
            "session_id": chat.id,
            "environment_revision": 1,
            "variables": {"snapshot": null, "terminal": 5},
            "added": ["HOME", "NAME\\u{1b}[2J", "PATH", "SHELL", "__CF_USER_TEXT_ENCODING"],
            "removed": [],
            "changed": [],
            "problem": "missing",
        })
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("secret"));
    assert!(fixture.snapshots().is_empty());
    // The refresh itself binds the chat again.
    let output = fixture.quip(&["session", "refresh-env", &chat.id.to_string()], &[]);
    let (refreshed, _, _) = bound(&output);
    assert!(fixture.snapshot(refreshed.environment.unwrap()).is_file());
}

/// A fake daemon on the fixture's socket.
fn listen(fixture: &Fixture) -> UnixListener {
    let listener = UnixListener::bind(fixture.path("state").join("daemon.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    listener
}

fn accept(listener: &UnixListener) -> BufReader<UnixStream> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                return BufReader::new(stream);
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(10))
            }
            result => panic!("expected a client connection: {result:?}"),
        }
    }
}

/// Reads one refresh request and returns it with its command ID.
fn read_refresh(stream: &mut BufReader<UnixStream>) -> (ClientRequest, CommandId) {
    let mut line = String::new();
    assert!(stream.read_line(&mut line).unwrap() > 0);
    let request: ClientRequest = serde_json::from_str(&line).unwrap();
    let ClientAction::SessionEnvironment(command) = &request.action else {
        panic!("expected a session environment request");
    };
    assert!(matches!(
        command.command,
        Command::RefreshSessionEnvironment {
            expected_revision: 4,
            descendants: true,
            cwd: None,
            ..
        }
    ));
    let id = command.id;
    (request, id)
}

fn answer(
    stream: &mut BufReader<UnixStream>,
    request: &ClientRequest,
    result: Result<ServerResult, ProtocolError>,
) {
    answer_as(stream, request, PROTOCOL_VERSION, result);
}

/// Answers as a daemon on protocol `version` would.
fn answer_as(
    stream: &mut BufReader<UnixStream>,
    request: &ClientRequest,
    version: u32,
    result: Result<ServerResult, ProtocolError>,
) {
    serde_json::to_writer(
        stream.get_mut(),
        &ServerResponse {
            version,
            request_id: request.request_id,
            result,
        },
    )
    .unwrap();
    stream.get_mut().write_all(b"\n").unwrap();
    stream.get_mut().flush().unwrap();
}

fn receipt(request: &ClientRequest) -> ServerResult {
    let ClientAction::SessionEnvironment(command) = &request.action else {
        unreachable!()
    };
    let Command::RefreshSessionEnvironment {
        session_id,
        environment,
        ..
    } = command.command
    else {
        unreachable!()
    };
    ServerResult::Command(Box::new(CommandOutcome {
        command_id: command.id,
        first_event: 1,
        last_event: 1,
        result: CommandResult::EnvironmentBound {
            session: Session {
                id: session_id,
                root_id: session_id,
                parent_id: None,
                copied_from: None,
                cwd: "/tmp".into(),
                name: String::new(),
                environment: Some(environment),
                active_branch: BranchId::new(),
                metadata_revision: 5,
                created_at: 0,
                updated_at: 0,
                archived: false,
                binding: None,
            },
            descendants: vec![],
            live_run: true,
        },
    }))
}

fn requested_environment(request: &ClientRequest) -> EnvironmentId {
    let ClientAction::SessionEnvironment(command) = &request.action else {
        unreachable!()
    };
    let Command::RefreshSessionEnvironment { environment, .. } = command.command else {
        unreachable!()
    };
    environment
}

#[test]
fn a_lost_reply_or_busy_daemon_resends_the_same_command_and_keeps_the_snapshot() {
    let fixture = Fixture::new();
    let listener = listen(&fixture);
    let id = SessionId::new();
    let client = thread::scope(|scope| {
        let client = scope.spawn(|| {
            fixture.quip(
                &["session", "refresh-env", &id.to_string(), "--revision", "4"],
                &[],
            )
        });
        // The first connection closes without a reply, the second is busy.
        let mut stream = accept(&listener);
        let (first, command) = read_refresh(&mut stream);
        drop(stream);
        let mut stream = accept(&listener);
        let (busy, again) = read_refresh(&mut stream);
        assert_eq!(again, command);
        answer(
            &mut stream,
            &busy,
            Err(ProtocolError::new(ErrorCode::Busy, "journal busy")),
        );
        drop(stream);
        let mut stream = accept(&listener);
        let (last, again) = read_refresh(&mut stream);
        assert_eq!(again, command);
        assert_eq!(requested_environment(&last), requested_environment(&first));
        answer(&mut stream, &last, Ok(receipt(&last)));
        let output = client.join().unwrap();
        (output, requested_environment(&first))
    });
    let (output, environment) = client;
    let (session, _, live_run) = bound(&output);
    assert!(live_run);
    assert_eq!(session.environment, Some(environment));
    assert_eq!(fixture.snapshots(), [fixture.snapshot(environment)]);
}

#[test]
fn an_unconfirmed_refresh_exits_1_and_keeps_its_snapshot() {
    let fixture = Fixture::new();
    let listener = listen(&fixture);
    let id = SessionId::new();
    let output = thread::scope(|scope| {
        let client = scope.spawn(|| {
            fixture.quip(
                &["session", "refresh-env", &id.to_string(), "--revision", "4"],
                &[],
            )
        });
        let mut commands = Vec::new();
        for _ in 0..3 {
            let mut stream = accept(&listener);
            commands.push(read_refresh(&mut stream).1);
        }
        assert!(commands.iter().all(|command| *command == commands[0]));
        client.join().unwrap()
    });
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        stderr(&output).contains(&format!("the refresh of chat {id} is unconfirmed")),
        "{output:?}"
    );
    assert_eq!(fixture.snapshots().len(), 1);
}

#[test]
fn a_refusal_from_the_daemon_deletes_the_new_snapshot() {
    let fixture = Fixture::new();
    let listener = listen(&fixture);
    let id = SessionId::new();
    let output = thread::scope(|scope| {
        let client = scope.spawn(|| {
            fixture.quip(
                &["session", "refresh-env", &id.to_string(), "--revision", "4"],
                &[],
            )
        });
        let mut stream = accept(&listener);
        let (request, _) = read_refresh(&mut stream);
        assert!(fixture.snapshot(requested_environment(&request)).is_file());
        answer(
            &mut stream,
            &request,
            Err(ProtocolError::new(
                ErrorCode::Conflict,
                "expected revision 4, current revision is 6",
            )),
        );
        client.join().unwrap()
    });
    refused(&output, 3, "expected revision 4, current revision is 6");
    assert!(fixture.snapshots().is_empty());
}

/// A daemon's answer to a request it cannot decode, as `undecodable` in the
/// daemon's server words it.
fn unreadable() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::InvalidRequest,
        "the daemon cannot read this request (unknown variant `session_environment`); if Quip was updated, run `quip restart` so the daemon matches this client",
    )
}

/// Runs a refresh against a fake daemon that drops the first connection
/// without a reply when `drop_first` is set, then answers the next attempt
/// with `refusal` as a daemon on protocol `version`. Returns the output and
/// the command ID of every attempt; no further attempt may follow.
fn refused_after(
    fixture: &Fixture,
    drop_first: bool,
    version: u32,
    refusal: ProtocolError,
) -> (Output, Vec<CommandId>) {
    let listener = listen(fixture);
    let id = SessionId::new();
    let result = thread::scope(|scope| {
        let client = scope.spawn(|| {
            fixture.quip(
                &["session", "refresh-env", &id.to_string(), "--revision", "4"],
                &[],
            )
        });
        let mut commands = Vec::new();
        if drop_first {
            let mut stream = accept(&listener);
            commands.push(read_refresh(&mut stream).1);
        }
        let mut stream = accept(&listener);
        let (request, command) = read_refresh(&mut stream);
        commands.push(command);
        assert!(fixture.snapshot(requested_environment(&request)).is_file());
        answer_as(&mut stream, &request, version, Err(refusal));
        (client.join().unwrap(), commands)
    });
    assert!(listener.accept().is_err(), "a further attempt followed");
    result
}

#[test]
fn a_daemon_that_cannot_read_a_retry_leaves_the_refresh_unconfirmed_and_keeps_the_snapshot() {
    let newer = format!(
        "protocol {PROTOCOL_VERSION} is unsupported; daemon uses {}; upgrade client/daemon together",
        PROTOCOL_VERSION + 1
    );
    let older = format!(
        "protocol {PROTOCOL_VERSION} is unsupported; daemon uses {}; upgrade client/daemon together",
        PROTOCOL_VERSION - 1
    );
    for (version, refusal, reported) in [
        // The daemon restarted into an update.
        (
            PROTOCOL_VERSION + 1,
            ProtocolError::new(ErrorCode::VersionMismatch, newer.clone()),
            format!("VersionMismatch: {newer}"),
        ),
        // The daemon restarted into an older build, which says to restart it.
        (
            PROTOCOL_VERSION - 1,
            ProtocolError::new(ErrorCode::VersionMismatch, older.clone()),
            format!(
                "VersionMismatch: {older}; the daemon is older than this client: if Quip was updated, run `quip restart`"
            ),
        ),
        // An older build on this protocol, without the request.
        (
            PROTOCOL_VERSION,
            unreadable(),
            format!("InvalidRequest: {}", unreadable().message),
        ),
    ] {
        let fixture = Fixture::new();
        let (output, commands) = refused_after(&fixture, true, version, refusal);
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0], commands[1]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        let stderr = stderr(&output);
        assert!(
            stderr.contains("is unconfirmed") && stderr.contains(&reported),
            "{stderr}"
        );
        // The first attempt may have bound the chat to it.
        assert_eq!(fixture.snapshots().len(), 1);
    }
}

#[test]
fn a_refusal_of_the_first_attempt_or_a_check_after_a_lost_reply_deletes_the_snapshot() {
    let mismatch = format!(
        "protocol {PROTOCOL_VERSION} is unsupported; daemon uses {}; upgrade client/daemon together",
        PROTOCOL_VERSION + 1
    );
    for (drop_first, version, refusal, message) in [
        // Nothing reached a daemon that could have committed it.
        (
            false,
            PROTOCOL_VERSION + 1,
            ProtocolError::new(ErrorCode::VersionMismatch, mismatch.clone()),
            mismatch.as_str(),
        ),
        (
            false,
            PROTOCOL_VERSION,
            unreadable(),
            "the daemon cannot read this request",
        ),
        // The daemon read the retry and replays a committed command before it
        // checks one, so its check shows the lost attempt did not commit.
        (
            true,
            PROTOCOL_VERSION,
            ProtocolError::new(
                ErrorCode::InvalidRequest,
                "This terminal's SHELL is not an existing absolute file; the environment was not refreshed.",
            ),
            "SHELL is not an existing absolute file",
        ),
        (
            true,
            PROTOCOL_VERSION,
            ProtocolError::new(
                ErrorCode::Conflict,
                "expected revision 4, current revision is 6",
            ),
            "current revision is 6",
        ),
    ] {
        let fixture = Fixture::new();
        let (output, commands) = refused_after(&fixture, drop_first, version, refusal);
        assert!(commands.iter().all(|command| *command == commands[0]));
        refused(&output, 3, message);
        assert!(fixture.snapshots().is_empty(), "{message}");
    }
}
