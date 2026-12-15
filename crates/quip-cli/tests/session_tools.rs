//! `quip session tools` against a journal-only daemon, and against a fake
//! daemon whose chat another client changes between the read and the change
//! or whose chat only a bound connection reads.

use quip_types::*;
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    process::{Child, Command as Process, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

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
        // A short root keeps the socket path within macOS's limit.
        let root = tempfile::Builder::new()
            .prefix("quip-tools-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        for name in ["state", "work"] {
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

    fn command(&self) -> Process {
        let mut command = Process::new(env!("CARGO_BIN_EXE_quip"));
        command
            .env_clear()
            .envs(BASE)
            .arg("--state-dir")
            .arg(self.path("state"))
            .arg("--config-dir")
            .arg(self.root.path().join("config"))
            .current_dir(self.path("work"))
            .stdin(Stdio::null());
        command
    }

    fn quip(&self, arguments: &[&str]) -> Output {
        self.command().args(arguments).output().unwrap()
    }

    fn daemon(&self) -> Daemon {
        let mut daemon = Daemon(
            self.command()
                .args(["daemon", "run"])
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

    fn create(&self, parent: Option<SessionId>) -> Session {
        let mut arguments = vec!["session".to_owned(), "new".into()];
        if let Some(parent) = parent {
            arguments.extend(["--parent".into(), parent.to_string()]);
        }
        let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
        let output = self.quip(&arguments);
        let CommandResult::Session(session) = outcome(&output).result else {
            panic!("expected a chat: {output:?}");
        };
        session
    }

    fn tools(&self, id: SessionId, options: &[&str]) -> Output {
        let id = id.to_string();
        let arguments: Vec<&str> = ["session", "tools", id.as_str()]
            .into_iter()
            .chain(options.iter().copied())
            .collect();
        self.quip(&arguments)
    }

    /// The chat's tool state, which the command prints as it is, without
    /// the result envelope.
    fn show(&self, id: SessionId) -> ChatToolsState {
        let output = self.tools(id, &[]);
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    /// Replaces the chat's selection and returns the saved record.
    fn set(&self, id: SessionId, options: &[&str]) -> ToolFlagRecord {
        match outcome(&self.tools(id, options)).result {
            CommandResult::ChatTools(record) => record,
            other => panic!("expected a tool flag record, got {other:?}"),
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

fn refused(output: &Output, code: i32, stderr: &str) {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stderr), stderr);
}

fn list(entries: &[&str]) -> Vec<String> {
    entries.iter().map(|entry| (*entry).to_owned()).collect()
}

#[test]
fn a_chats_tool_selection_is_shown_replaced_and_reset() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon();
    let root = fixture.create(None);
    let child = fixture.create(Some(root.id));
    assert_eq!(
        fixture.show(root.id),
        ChatToolsState {
            session_id: root.id,
            record: ToolFlagRecord::default(),
            ancestors: Vec::new(),
        }
    );

    // Each list's last occurrence wins, and --no-tools beats
    // --no-builtin-tools.
    let saved = fixture.set(
        root.id,
        &[
            "-t",
            "bash",
            "--tools",
            " read, grep ,",
            "--exclude-tools",
            "mcp__*",
            "--no-builtin-tools",
            "--no-tools",
            "--no-mcp",
        ],
    );
    let selected = ToolFlags {
        tools: Some(list(&["read", "grep"])),
        no_tools: Some(NoTools::All),
        exclude: list(&["mcp__*"]),
        no_mcp: true,
    };
    assert_eq!(
        saved,
        ToolFlagRecord {
            revision: 1,
            flags: selected.clone(),
        }
    );
    assert_eq!(fixture.show(root.id).record, saved);
    // The child is capped by its parent's selection without one of its own.
    assert_eq!(
        fixture.show(child.id),
        ChatToolsState {
            session_id: child.id,
            record: ToolFlagRecord::default(),
            ancestors: vec![Some(selected)],
        }
    );

    // Any option replaces the whole selection: what it leaves out is gone.
    let saved = fixture.set(root.id, &["--tools", "-bash"]);
    assert_eq!(saved.revision, 2);
    assert_eq!(
        saved.flags,
        ToolFlags {
            tools: Some(list(&["-bash"])),
            ..ToolFlags::default()
        }
    );
    // The same selection again changes nothing.
    assert_eq!(fixture.set(root.id, &["--tools=-bash"]), saved);

    // A list the selection refuses is refused before the daemon is asked.
    refused(
        &fixture.tools(root.id, &["--tools", "read,+grep"]),
        2,
        "quip: --tools: tool names cannot be mixed with +name or -name entries\n",
    );
    refused(
        &fixture.tools(root.id, &["-t", "+gr*p"]),
        2,
        "quip: -t: +name and -name entries take exact tool names, not patterns: +gr*p\n",
    );
    let output = fixture.tools(root.id, &["--reset", "--no-mcp"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("cannot be used with"),
        "{output:?}"
    );
    assert_eq!(fixture.show(root.id).record, saved);

    let cleared = fixture.set(root.id, &["--reset"]);
    assert_eq!(
        cleared,
        ToolFlagRecord {
            revision: 3,
            flags: ToolFlags::default(),
        }
    );
    assert_eq!(fixture.show(child.id).ancestors, vec![None]);
    // An empty exclusion is a tool option too, and saves no flags.
    assert_eq!(fixture.set(root.id, &["--exclude-tools", ""]), cleared);

    // An unknown chat.
    let unknown = SessionId::new();
    refused(
        &fixture.tools(unknown, &[]),
        7,
        &format!("quip: session {unknown} was not found\n"),
    );

    // A deleted chat and its deleted child are shown, but not changed.
    let saved = fixture.set(root.id, &["--no-mcp"]);
    let archive = fixture.quip(&["session", "archive", &root.id.to_string()]);
    assert!(archive.status.success(), "{archive:?}");
    assert_eq!(fixture.show(root.id).record, saved);
    assert_eq!(
        fixture.show(child.id),
        ChatToolsState {
            session_id: child.id,
            record: ToolFlagRecord::default(),
            ancestors: vec![Some(saved.flags.clone())],
        }
    );
    for id in [root.id, child.id] {
        for options in [&["--no-tools"][..], &["--reset"]] {
            refused(
                &fixture.tools(id, options),
                3,
                "quip: invalid operation: chat is archived\n",
            );
        }
    }
    assert_eq!(fixture.show(root.id).record, saved);
}

/// A selection this build cannot decode, as a later build or a hand edit
/// can leave, fails every read of its chat and of the chats below it.
/// `--reset` clears it whatever its revision; on a chat below it, whose own
/// selection is readable, it names the chat to clear.
#[test]
fn reset_clears_a_selection_this_build_cannot_read() {
    check_reset(
        r#"{"revision":7,"flags":{"tools":["read"],"allow_net":true}}"#.into(),
        "serialization error: unknown field `allow_net`, expected one of `tools`, \
         `no_tools`, `exclude`, `no_mcp` at line 1 column 51",
        8,
    );
}

#[test]
fn reset_clears_an_oversized_selection_at_revision_one() {
    // Whitespace alone takes a readable record over the limit.
    let record = r#"{"revision":7,"flags":{"tools":["read"]}}"#.to_owned()
        + &" ".repeat(quip_store::MAX_RECORD_BYTES);
    check_reset(
        record,
        "corrupt journal: stored record exceeds its size limit",
        1,
    );
}

fn check_reset(record: String, problem: &str, revision: Revision) {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon();
    let root = fixture.create(None);
    let child = fixture.create(Some(root.id));
    fixture.set(root.id, &["--tools", "read"]);
    let child_record = fixture.set(child.id, &["--tools", "grep"]);
    rusqlite::Connection::open(fixture.path("state").join("journal.sqlite3"))
        .unwrap()
        .execute(
            "UPDATE chat_tool_flags SET record = ?2 WHERE session_id = ?1",
            [root.id.to_string(), record],
        )
        .unwrap();
    for (id, options) in [
        (root.id, &[][..]),
        (child.id, &[]),
        (root.id, &["--tools", "bash"]),
    ] {
        let owner = if id == root.id {
            "this chat's tool selection".to_owned()
        } else {
            format!("the tool selection of chat {}, above this one,", root.id)
        };
        refused(
            &fixture.tools(id, options),
            1,
            &format!(
                "quip: {owner} cannot be read: {problem}. Clear it with quip session tools {} --reset.\n",
                root.id
            ),
        );
    }
    refused(
        &fixture.tools(child.id, &["--reset"]),
        1,
        &format!(
            "quip: the tool selection of chat {root}, above this one, cannot be read: {problem}. \
             Clear it with quip session tools {root} --reset.\n",
            root = root.id
        ),
    );

    let archive = fixture.quip(&["session", "archive", &root.id.to_string()]);
    assert!(archive.status.success(), "{archive:?}");
    for id in [root.id, child.id] {
        refused(
            &fixture.tools(id, &[]),
            1,
            &format!(
                "quip: the tool selection of archived chat {root} cannot be read: {problem}. \
                 Restore it with quip session unarchive {root} before running quip session tools {root} --reset.\n",
                root = root.id
            ),
        );
    }
    let restore = fixture.quip(&["session", "unarchive", &root.id.to_string()]);
    assert!(restore.status.success(), "{restore:?}");

    assert_eq!(
        fixture.set(root.id, &["--reset"]),
        ToolFlagRecord {
            revision,
            flags: ToolFlags::default(),
        }
    );
    assert_eq!(
        fixture.show(child.id),
        ChatToolsState {
            session_id: child.id,
            record: child_record,
            ancestors: vec![None],
        }
    );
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

fn read_request(stream: &mut BufReader<UnixStream>) -> ClientRequest {
    let mut line = String::new();
    assert!(stream.read_line(&mut line).unwrap() > 0);
    serde_json::from_str(&line).unwrap()
}

fn answer(
    stream: &mut BufReader<UnixStream>,
    request: &ClientRequest,
    result: Result<ServerResult, ProtocolError>,
) {
    serde_json::to_writer(
        stream.get_mut(),
        &ServerResponse {
            version: PROTOCOL_VERSION,
            request_id: request.request_id,
            result,
        },
    )
    .unwrap();
    stream.get_mut().write_all(b"\n").unwrap();
    stream.get_mut().flush().unwrap();
}

fn chat(id: SessionId) -> Session {
    Session {
        id,
        root_id: id,
        parent_id: None,
        copied_from: None,
        cwd: "/tmp".into(),
        name: String::new(),
        environment: None,
        active_branch: BranchId::new(),
        metadata_revision: 1,
        created_at: 0,
        updated_at: 0,
        archived: false,
        binding: None,
    }
}

/// Reads each change and answers it with `results`, after a read that
/// reports the next revision. Returns the changes' command IDs and
/// revisions.
fn serve_changes(
    listener: &UnixListener,
    id: SessionId,
    results: Vec<Result<(), ProtocolError>>,
) -> Vec<(CommandId, Revision)> {
    let mut stream = accept(listener);
    let mut changes = Vec::new();
    for (revision, result) in (4..).zip(results) {
        let request = read_request(&mut stream);
        assert!(
            matches!(request.action, ClientAction::GetChatTools { session_id } if session_id == id)
        );
        let state = ChatToolsState {
            session_id: id,
            record: ToolFlagRecord {
                revision,
                flags: ToolFlags {
                    exclude: list(&["grep"]),
                    ..ToolFlags::default()
                },
            },
            ancestors: Vec::new(),
        };
        answer(&mut stream, &request, Ok(ServerResult::ChatTools(state)));
        let request = read_request(&mut stream);
        let ClientAction::Execute(command) = &request.action else {
            panic!("expected a change, got {:?}", request.action);
        };
        let Command::SetChatTools {
            session_id,
            expected_revision,
            flags,
        } = &command.command
        else {
            panic!(
                "expected a tool selection change, got {:?}",
                command.command
            );
        };
        assert_eq!(*session_id, id);
        assert_eq!(
            *flags,
            ToolFlags {
                no_tools: Some(NoTools::Builtin),
                ..ToolFlags::default()
            }
        );
        changes.push((command.id, *expected_revision));
        let result = result.map(|()| {
            ServerResult::Command(Box::new(CommandOutcome {
                command_id: command.id,
                first_event: 9,
                last_event: 9,
                result: CommandResult::ChatTools(ToolFlagRecord {
                    revision: revision + 1,
                    flags: flags.clone(),
                }),
            }))
        });
        answer(&mut stream, &request, result);
    }
    changes
}

/// A change another client made after the read is read again and replaced
/// once more, under a new command ID. A second such change is reported.
#[test]
fn a_selection_changed_meanwhile_is_read_again_and_replaced_once_more() {
    let conflict =
        || ProtocolError::new(ErrorCode::Conflict, "conflict: chat tool settings changed");
    let fixture = Fixture::new();
    let listener = UnixListener::bind(fixture.path("state").join("daemon.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let id = SessionId::new();

    let (output, changes) = thread::scope(|scope| {
        let client = scope.spawn(|| fixture.tools(id, &["--no-builtin-tools"]));
        let changes = serve_changes(&listener, id, vec![Err(conflict()), Ok(())]);
        (client.join().unwrap(), changes)
    });
    let CommandResult::ChatTools(record) = outcome(&output).result else {
        panic!("expected a tool flag record: {output:?}");
    };
    assert_eq!(record.revision, 6);
    assert_eq!(
        changes.iter().map(|change| change.1).collect::<Vec<_>>(),
        [4, 5]
    );
    assert_ne!(
        changes[0].0, changes[1].0,
        "a refused command is not sent again"
    );

    let (output, changes) = thread::scope(|scope| {
        let client = scope.spawn(|| fixture.tools(id, &["--no-builtin-tools"]));
        let changes = serve_changes(&listener, id, vec![Err(conflict()), Err(conflict())]);
        (client.join().unwrap(), changes)
    });
    assert_eq!(changes.len(), 2);
    refused(&output, 3, "quip: conflict: chat tool settings changed\n");
}

/// An ephemeral chat is not in the journal a connection reads without a
/// binding, so the command binds to a chat the journal does not know and
/// reads it again, from the chat's memory journal.
#[test]
fn a_chat_the_journal_does_not_know_is_bound_and_read_again() {
    let fixture = Fixture::new();
    let listener = UnixListener::bind(fixture.path("state").join("daemon.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let id = SessionId::new();
    let state = ChatToolsState {
        session_id: id,
        record: ToolFlagRecord {
            revision: 2,
            flags: ToolFlags {
                no_mcp: true,
                ..ToolFlags::default()
            },
        },
        ancestors: Vec::new(),
    };

    let output = thread::scope(|scope| {
        let client = scope.spawn(|| fixture.tools(id, &[]));
        let mut stream = accept(&listener);
        let request = read_request(&mut stream);
        assert!(
            matches!(request.action, ClientAction::GetChatTools { session_id } if session_id == id)
        );
        answer(
            &mut stream,
            &request,
            Err(ProtocolError::new(
                ErrorCode::NotFound,
                format!("session {id} was not found"),
            )),
        );
        let request = read_request(&mut stream);
        assert!(
            matches!(request.action, ClientAction::BindSession { session_id } if session_id == id)
        );
        answer(
            &mut stream,
            &request,
            Ok(ServerResult::BoundSession {
                session: chat(id),
                ephemeral: true,
            }),
        );
        let request = read_request(&mut stream);
        assert!(
            matches!(request.action, ClientAction::GetChatTools { session_id } if session_id == id)
        );
        answer(
            &mut stream,
            &request,
            Ok(ServerResult::ChatTools(state.clone())),
        );
        client.join().unwrap()
    });
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<ChatToolsState>(&output.stdout).unwrap(),
        state
    );

    // A chat no journal knows is refused by the binding.
    let not_found = || {
        Err(ProtocolError::new(
            ErrorCode::NotFound,
            format!("session {id} was not found"),
        ))
    };
    let output = thread::scope(|scope| {
        let client = scope.spawn(|| fixture.tools(id, &["--reset"]));
        let mut stream = accept(&listener);
        let request = read_request(&mut stream);
        assert!(matches!(request.action, ClientAction::GetChatTools { .. }));
        answer(&mut stream, &request, not_found());
        let request = read_request(&mut stream);
        assert!(matches!(request.action, ClientAction::BindSession { .. }));
        answer(&mut stream, &request, not_found());
        client.join().unwrap()
    });
    refused(&output, 7, &format!("quip: session {id} was not found\n"));
}

#[test]
fn a_repaired_parent_does_not_reset_the_child_from_the_cli() {
    let fixture = Fixture::new();
    let listener = UnixListener::bind(fixture.path("state").join("daemon.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let root = SessionId::new();
    let child = SessionId::new();
    let mut session = chat(child);
    session.parent_id = Some(root);
    session.root_id = root;

    for options in [&[][..], &["--reset"]] {
        let output = thread::scope(|scope| {
            let client = scope.spawn(|| fixture.tools(child, options));
            let mut stream = accept(&listener);
            let request = read_request(&mut stream);
            assert!(
                matches!(request.action, ClientAction::GetChatTools {session_id} if session_id == child)
            );
            answer(
                &mut stream,
                &request,
                Err(ProtocolError::new(
                    ErrorCode::Internal,
                    "serialization error: old flags",
                )),
            );
            let request = read_request(&mut stream);
            assert!(
                matches!(request.action, ClientAction::GetSession {session_id} if session_id == child)
            );
            answer(
                &mut stream,
                &request,
                Ok(ServerResult::Session(session.clone())),
            );
            for id in [root, child] {
                let request = read_request(&mut stream);
                assert!(
                    matches!(request.action, ClientAction::GetChatTools {session_id} if session_id == id)
                );
                let mut record = ToolFlagRecord::default();
                if id == child {
                    record.flags.no_mcp = true;
                }
                answer(
                    &mut stream,
                    &request,
                    Ok(ServerResult::ChatTools(ChatToolsState {
                        session_id: id,
                        record,
                        ancestors: if id == child { vec![None] } else { Vec::new() },
                    })),
                );
            }
            drop(stream);
            client.join().unwrap()
        });
        refused(
            &output,
            3,
            "quip: the tool selection changed during lookup. Retry to see the current selection.\n",
        );
    }
}
