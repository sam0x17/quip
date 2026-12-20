//! A terminal launch that opens an existing chat, end to end in a
//! pseudo-terminal. With a prompt, `quip -c PROMPT` or `quip --session ID
//! PROMPT`, the terminal opens the chat and sends the prompt as its next
//! turn. `quip --fork PREFIX --name NAME` copies a chat into the current
//! directory and shows the copy's history under the new name. A scripted
//! daemon answers each request on every connection the client opens and
//! records them; nothing else runs.

#[allow(dead_code)]
#[path = "support/pty.rs"]
mod pty;

use pty::terminal;
use quip_types::*;
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    process::{Child, Command as Process, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// The chat the daemon serves and every request it was asked.
struct Daemon {
    /// The chat the terminal shows: the one it opens, or the copy a fork
    /// makes, renamed as the client asks.
    session: Mutex<Session>,
    branch: Branch,
    /// The shown chat's history.
    history: Vec<ConversationNode>,
    /// The chat a fork copies, with its branch.
    source: Option<(Session, Branch)>,
    /// How many forks to refuse first, as a daemon that drains to stop
    /// refuses new work.
    drained_forks: Mutex<usize>,
    /// How many import commits to refuse first, in the same way.
    drained_imports: Mutex<usize>,
    seen: Mutex<Vec<ClientAction>>,
}

impl Daemon {
    fn new(session: Session, branch: Branch) -> Self {
        Self {
            session: Mutex::new(session),
            branch,
            history: Vec::new(),
            source: None,
            drained_forks: Mutex::new(0),
            drained_imports: Mutex::new(0),
            seen: Mutex::default(),
        }
    }

    fn session(&self) -> Session {
        self.session.lock().unwrap().clone()
    }

    fn answer(&self, action: &ClientAction) -> Result<ServerResult, ProtocolError> {
        let id = self.session().id;
        Ok(match action {
            ClientAction::SetLaunchResources(resources) if resources.exact_session => {
                ServerResult::LaunchResourcesSet
            }
            ClientAction::GetDisplayProfile => ServerResult::DisplayProfile(None),
            ClientAction::ResolveSession { .. } => ServerResult::SessionMatch(Some(
                self.source
                    .as_ref()
                    .map_or_else(|| self.session(), |(source, _)| source.clone()),
            )),
            ClientAction::GetSession { session_id } if *session_id == id => {
                ServerResult::Session(self.session())
            }
            // `-c`'s lookup: the one chat, stored in the project.
            ClientAction::LatestSessionAt { .. } => {
                ServerResult::SessionMatch(Some(self.session()))
            }
            ClientAction::ListSessionPage { before: None, .. } => {
                ServerResult::Sessions(vec![self.session()])
            }
            ClientAction::ListSessionPage { .. } => ServerResult::Sessions(Vec::new()),
            ClientAction::BindSession { session_id } if *session_id == id => {
                ServerResult::BoundSession {
                    session: self.session(),
                    ephemeral: false,
                }
            }
            ClientAction::GetBranch { branch_id }
                if self
                    .source
                    .as_ref()
                    .is_some_and(|(_, branch)| branch.id == *branch_id) =>
            {
                ServerResult::Branch(self.source.as_ref().unwrap().1.clone())
            }
            ClientAction::Execute(request) => match &request.command {
                Command::ForkSession { .. } if self.source.is_some() => {
                    if take_one(&self.drained_forks) {
                        return Err(ProtocolError::new(
                            ErrorCode::Busy,
                            SHUTDOWN_ADMISSION_CLOSED,
                        ));
                    }
                    receipt(request, self.session())
                }
                Command::RenameSession {
                    session_id, name, ..
                } if *session_id == id => {
                    let mut session = self.session.lock().unwrap();
                    session.name = name.clone();
                    session.metadata_revision += 1;
                    receipt(request, session.clone())
                }
                _ => {
                    return Err(ProtocolError::new(
                        ErrorCode::NotFound,
                        "not served by this fixture",
                    ));
                }
            },
            // A native import: the file is staged and inspected, then
            // committed into this fixture's chat.
            ClientAction::SessionTransfer(action) => match &**action {
                SessionTransferAction::BeginImport { .. } | SessionTransferAction::Write { .. } => {
                    ServerResult::SessionTransfer(Box::new(SessionTransferResult::Received {
                        length: 0,
                    }))
                }
                SessionTransferAction::Inspect => ServerResult::SessionTransfer(Box::new(
                    SessionTransferResult::Inspected(SessionImportPreview {
                        format: SessionImportFormat::Quip,
                        sha256: "0".repeat(64),
                        name: "earlier work".into(),
                        cwd: Some(self.session().cwd),
                        branches: 1,
                        nodes: 0,
                        existing: None,
                        foreign: None,
                    }),
                )),
                SessionTransferAction::Commit { .. } => {
                    if take_one(&self.drained_imports) {
                        return Err(ProtocolError::new(
                            ErrorCode::Busy,
                            SHUTDOWN_ADMISSION_CLOSED,
                        ));
                    }
                    ServerResult::SessionTransfer(Box::new(SessionTransferResult::Imported(
                        SessionImportReceipt {
                            session: self.session(),
                            format: SessionImportFormat::Quip,
                            applied: true,
                        },
                    )))
                }
                _ => {
                    return Err(ProtocolError::new(
                        ErrorCode::NotFound,
                        "not served by this fixture",
                    ));
                }
            },
            ClientAction::GetChatTools { session_id } if *session_id == id => {
                ServerResult::ChatTools(ChatToolsState {
                    session_id: id,
                    record: ToolFlagRecord::default(),
                    ancestors: Vec::new(),
                })
            }
            ClientAction::GetBranch { branch_id } if *branch_id == self.branch.id => {
                ServerResult::Branch(self.branch.clone())
            }
            ClientAction::ReadBranch { before: None, .. } => {
                ServerResult::Nodes(self.history.clone())
            }
            ClientAction::ReadBranch { .. } => ServerResult::Nodes(Vec::new()),
            ClientAction::GetActiveRun { .. } => ServerResult::ActiveRun(None),
            ClientAction::GetChatModels { session_id } if *session_id == id => {
                ServerResult::ChatModels(chat_models(id))
            }
            ClientAction::GetSessionResources { .. } => {
                ServerResult::SessionResources(Default::default())
            }
            ClientAction::ListExtensionCommands { .. } => {
                ServerResult::ExtensionCommands(Default::default())
            }
            ClientAction::GetQueuedInputs { .. } => ServerResult::QueuedInputs(Vec::new()),
            ClientAction::StartTurn(command) => {
                let Command::BeginTurn {
                    id: run_id,
                    session_id,
                    branch_id,
                    ..
                } = &command.command
                else {
                    unreachable!("a turn starts with BeginTurn")
                };
                ServerResult::Command(Box::new(CommandOutcome {
                    command_id: command.id,
                    first_event: 1,
                    last_event: 2,
                    result: CommandResult::Run(Run {
                        id: *run_id,
                        session_id: *session_id,
                        branch_id: *branch_id,
                        epoch: 1,
                        state: RunState::Running,
                        reason: None,
                        pause_requested: false,
                        pause_reason: None,
                        final_response: None,
                        attempt_started_at: None,
                        model_retry: None,
                    }),
                }))
            }
            _ => {
                return Err(ProtocolError::new(
                    ErrorCode::NotFound,
                    "not served by this fixture",
                ));
            }
        })
    }

    /// Answers each request on `stream` until the client closes it.
    fn serve(&self, stream: UnixStream) {
        let mut stream = BufReader::new(stream);
        loop {
            let mut line = String::new();
            if stream.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let request: ClientRequest = serde_json::from_str(&line).unwrap();
            self.seen.lock().unwrap().push(request.action.clone());
            let response = ServerResponse {
                version: PROTOCOL_VERSION,
                request_id: request.request_id,
                result: self.answer(&request.action),
            };
            let mut bytes = serde_json::to_vec(&response).unwrap();
            bytes.push(b'\n');
            if stream.get_mut().write_all(&bytes).is_err() {
                return;
            }
        }
    }

    /// The turn the client started, if it started one.
    fn turn(&self) -> Option<(SessionId, Message)> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .find_map(|action| match action {
                ClientAction::StartTurn(command) => match &command.command {
                    Command::BeginTurn {
                        session_id,
                        message,
                        ..
                    } => Some((*session_id, message.clone())),
                    _ => None,
                },
                _ => None,
            })
    }
}

/// Takes one from `count` unless it is zero, and says whether it did.
fn take_one(count: &Mutex<usize>) -> bool {
    let mut count = count.lock().unwrap();
    let took = *count > 0;
    *count = count.saturating_sub(1);
    took
}

fn receipt(request: &CommandRequest, session: Session) -> ServerResult {
    ServerResult::Command(Box::new(CommandOutcome {
        command_id: request.id,
        first_event: 1,
        last_event: 1,
        result: CommandResult::Session(session),
    }))
}

fn chat_models(session_id: SessionId) -> ChatModelState {
    ChatModelState {
        turn_preferences: None,
        session_id,
        preferences: ChatModelPreferences::default(),
        models: Vec::new(),
        display: DisplayProfile {
            model: "fixture".into(),
            thinking: "off".into(),
            context_tokens: 4_096,
            automatic_compaction: false,
            context_policy: None,
        },
        context_limit: 4_096,
        context_choices: vec![4_096],
        context_reason: String::new(),
        context_hint: String::new(),
        context_conservative: false,
        default_thinking: None,
        thinking_default: None,
        switch_thinking: Default::default(),
        switch_effort: Default::default(),
        providers: Vec::new(),
    }
}

/// Kills the client when a test ends early.
struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Accepts connections until `stop` is set, each served on its own thread.
fn listen(listener: UnixListener, daemon: Arc<Daemon>, stop: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        while !stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    let daemon = daemon.clone();
                    std::thread::spawn(move || daemon.serve(stream));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("accept failed: {error}"),
            }
        }
    });
}

#[test]
fn a_prompt_with_continue_or_session_is_sent_to_the_chat_once_it_is_open() {
    use rustix::fs::{OFlags, fcntl_setfl};
    for choice in ["-c", "--session", "--session-id"] {
        let state = tempfile::Builder::new()
            .prefix("quip-lp-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(state.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let project = tempfile::Builder::new()
            .prefix("quip-lp-project-")
            .tempdir_in("/tmp")
            .unwrap();
        let cwd = project.path().canonicalize().unwrap();
        let id = SessionId::new();
        let branch = Branch {
            id: BranchId::new(),
            session_id: id,
            head: None,
            context_revision: 3,
        };
        let session = Session {
            id,
            root_id: id,
            parent_id: None,
            copied_from: None,
            cwd: cwd.display().to_string(),
            name: "earlier work".into(),
            environment: None,
            active_branch: branch.id,
            metadata_revision: 1,
            created_at: 1,
            updated_at: 1,
            archived: false,
            binding: None,
        };
        let daemon = Arc::new(Daemon::new(session, branch));
        let stop = Arc::new(AtomicBool::new(false));
        let listener = UnixListener::bind(state.path().join("daemon.sock")).unwrap();
        listen(listener, daemon.clone(), stop.clone());

        let (controller, terminal) = terminal();
        rustix::termios::tcsetwinsize(
            &terminal,
            rustix::termios::Winsize {
                ws_row: 24,
                ws_col: 80,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )
        .unwrap();
        let mut command = Process::new(env!("CARGO_BIN_EXE_quip"));
        command
            .env_remove("HOME")
            .current_dir(&cwd)
            .arg("--state-dir")
            .arg(state.path())
            .arg("--config-dir")
            .arg(state.path().join("config"));
        command.arg(choice);
        if choice != "-c" {
            command.arg(id.to_string());
        }
        command
            .arg("Run the tests again")
            .stdin(Stdio::from(terminal.try_clone().unwrap()))
            .stdout(Stdio::from(terminal.try_clone().unwrap()))
            .stderr(Stdio::null());
        let mut child = ChildGuard(command.spawn().unwrap());
        drop(command);
        // Keep reading what the client draws, so it never waits on a full
        // terminal.
        fcntl_setfl(&controller, OFlags::RDWR | OFlags::NONBLOCK).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut buffer = [0; 4096];
        let turn = loop {
            if let Some(turn) = daemon.turn() {
                break turn;
            }
            if let Some(status) = child.0.try_wait().unwrap() {
                panic!("the client exited before sending the prompt: {status}");
            }
            assert!(
                Instant::now() < deadline,
                "no turn: {:?}",
                daemon.seen.lock().unwrap()
            );
            if rustix::io::read(&controller, &mut buffer).is_err() {
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        drop(child);
        stop.store(true, Ordering::Relaxed);
        assert_eq!(turn, (id, Message::text(Role::User, "Run the tests again")));
        // The chat was bound and its tool selection read before the turn.
        let seen = daemon.seen.lock().unwrap();
        let at = |found: &dyn Fn(&ClientAction) -> bool| seen.iter().position(found).unwrap();
        let bind = at(&|action| matches!(action, ClientAction::BindSession { .. }));
        let tools = at(&|action| matches!(action, ClientAction::GetChatTools { .. }));
        let start = at(&|action| matches!(action, ClientAction::StartTurn(_)));
        let setup = seen.iter().position(|action| {
            matches!(action, ClientAction::SetLaunchResources(resources) if resources.exact_session)
        });
        if choice == "--session-id" {
            assert!(setup.is_some_and(|index| index < bind), "{seen:?}");
        } else {
            assert!(setup.is_none(), "{seen:?}");
        }
        assert!(bind < tools && tools < start, "{seen:?}");
        drop(terminal);
    }
}

/// A terminal `--session` launch that starts after an update has stopped
/// the old daemon waits for the next one, saying so on stderr as the
/// terminal says its own waits, instead of exiting 8 at once, then opens
/// the chat there and sends the prompt.
#[test]
fn a_session_launch_during_an_update_waits_for_the_next_daemon() {
    use rustix::fs::{OFlags, fcntl_setfl};
    let state = tempfile::Builder::new()
        .prefix("quip-lp-")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(state.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let project = tempfile::Builder::new()
        .prefix("quip-lp-project-")
        .tempdir_in("/tmp")
        .unwrap();
    let cwd = project.path().canonicalize().unwrap();
    // The record `quip update` keeps while it replaces the daemon with the
    // build of revision 1e0240e8.
    let config = state.path().join("config");
    let service = config.join("service");
    std::fs::create_dir_all(&service).unwrap();
    let digest = "b3eb849f5e13ec24cda96b188bc5336383677b16ea47004a5307f33457dbc899";
    std::fs::write(
        service.join("update.json"),
        serde_json::json!({
            "candidate": {"executable": service.join("bin").join(digest).join("quip")},
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        config.join(format!("source-update-{digest}.rev")),
        "1e0240e8bf3d5156d7f26d8d4d7cbfc599012a06\n",
    )
    .unwrap();
    let id = SessionId::new();
    let branch = Branch {
        id: BranchId::new(),
        session_id: id,
        head: None,
        context_revision: 3,
    };
    let session = Session {
        id,
        root_id: id,
        parent_id: None,
        copied_from: None,
        cwd: cwd.display().to_string(),
        name: "earlier work".into(),
        environment: None,
        active_branch: branch.id,
        metadata_revision: 1,
        created_at: 1,
        updated_at: 1,
        archived: false,
        binding: None,
    };
    let daemon = Arc::new(Daemon::new(session, branch));
    let stop = Arc::new(AtomicBool::new(false));

    let (controller, terminal) = terminal();
    rustix::termios::tcsetwinsize(
        &terminal,
        rustix::termios::Winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )
    .unwrap();
    let mut command = Process::new(env!("CARGO_BIN_EXE_quip"));
    command
        .env_remove("HOME")
        .current_dir(&cwd)
        .arg("--state-dir")
        .arg(state.path())
        .arg("--config-dir")
        .arg(&config)
        .args(["--session", &id.to_string(), "Run the tests again"])
        .stdin(Stdio::from(terminal.try_clone().unwrap()))
        .stdout(Stdio::from(terminal.try_clone().unwrap()))
        .stderr(Stdio::piped());
    let mut child = ChildGuard(command.spawn().unwrap());
    drop(command);
    let (sender, lines) = std::sync::mpsc::channel();
    let stderr = child.0.stderr.take().unwrap();
    let said = std::thread::spawn(move || {
        let mut said = String::new();
        for line in BufReader::new(stderr).lines() {
            let line = line.unwrap();
            let _ = sender.send(line.clone());
            said.push_str(&line);
            said.push('\n');
        }
        said
    });
    // The next daemon listens only once the launch says it waits.
    let first = lines.recv_timeout(Duration::from_secs(20));
    assert_eq!(
        first.as_deref(),
        Ok("quip: Updating Quip to 1e0240e8…"),
        "the launch did not say it waits"
    );
    let listener = UnixListener::bind(state.path().join("daemon.sock")).unwrap();
    listen(listener, daemon.clone(), stop.clone());
    fcntl_setfl(&controller, OFlags::RDWR | OFlags::NONBLOCK).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut buffer = [0; 4096];
    let turn = loop {
        if let Some(turn) = daemon.turn() {
            break turn;
        }
        if let Some(status) = child.0.try_wait().unwrap() {
            panic!("the client exited before sending the prompt: {status}");
        }
        assert!(
            Instant::now() < deadline,
            "no turn: {:?}",
            daemon.seen.lock().unwrap()
        );
        if rustix::io::read(&controller, &mut buffer).is_err() {
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    drop(child);
    stop.store(true, Ordering::Relaxed);
    assert_eq!(turn, (id, Message::text(Role::User, "Run the tests again")));
    // Nothing else, such as a connection error, reached stderr.
    assert_eq!(said.join().unwrap(), "quip: Updating Quip to 1e0240e8…\n");
    // The chat was found on the next daemon before the terminal bound it.
    let seen = daemon.seen.lock().unwrap();
    assert!(
        matches!(seen.first(), Some(ClientAction::ResolveSession { reference, .. }) if *reference == id.to_string()),
        "{seen:?}"
    );
    drop(terminal);
}

/// `quip --session FILE` whose import commit the daemon refuses because it
/// drains to stop: nothing was imported, so the launch says it waits and
/// imports the file again on the daemon that answers next, then opens that
/// chat and sends the prompt. The refused commit's snapshot is removed.
#[test]
fn a_session_file_import_refused_as_the_daemon_drains_is_sent_again() {
    use rustix::fs::{OFlags, fcntl_setfl};
    let state = tempfile::Builder::new()
        .prefix("quip-lp-")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(state.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let project = tempfile::Builder::new()
        .prefix("quip-lp-project-")
        .tempdir_in("/tmp")
        .unwrap();
    let cwd = project.path().canonicalize().unwrap();
    std::fs::write(cwd.join("chat.jsonl"), "{\"type\":\"session\"}\n").unwrap();
    let id = SessionId::new();
    let branch = Branch {
        id: BranchId::new(),
        session_id: id,
        head: None,
        context_revision: 3,
    };
    let session = Session {
        id,
        root_id: id,
        parent_id: None,
        copied_from: None,
        cwd: cwd.display().to_string(),
        name: "earlier work".into(),
        environment: None,
        active_branch: branch.id,
        metadata_revision: 1,
        created_at: 1,
        updated_at: 1,
        archived: false,
        binding: None,
    };
    let daemon = Arc::new(Daemon {
        drained_imports: Mutex::new(1),
        ..Daemon::new(session, branch)
    });
    let stop = Arc::new(AtomicBool::new(false));
    let listener = UnixListener::bind(state.path().join("daemon.sock")).unwrap();
    listen(listener, daemon.clone(), stop.clone());

    let (controller, terminal) = terminal();
    rustix::termios::tcsetwinsize(
        &terminal,
        rustix::termios::Winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )
    .unwrap();
    let mut command = Process::new(env!("CARGO_BIN_EXE_quip"));
    command
        .env_remove("HOME")
        .current_dir(&cwd)
        .arg("--state-dir")
        .arg(state.path())
        .arg("--config-dir")
        .arg(state.path().join("config"))
        .args(["--session", "./chat.jsonl", "Run the tests again"])
        .stdin(Stdio::from(terminal.try_clone().unwrap()))
        .stdout(Stdio::from(terminal.try_clone().unwrap()))
        .stderr(Stdio::piped());
    let mut child = ChildGuard(command.spawn().unwrap());
    drop(command);
    let stderr = child.0.stderr.take().unwrap();
    let said = std::thread::spawn(move || {
        let mut said = String::new();
        std::io::Read::read_to_string(&mut BufReader::new(stderr), &mut said).unwrap();
        said
    });
    fcntl_setfl(&controller, OFlags::RDWR | OFlags::NONBLOCK).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut buffer = [0; 4096];
    let turn = loop {
        if let Some(turn) = daemon.turn() {
            break turn;
        }
        if let Some(status) = child.0.try_wait().unwrap() {
            panic!("the client exited before sending the prompt: {status}");
        }
        assert!(
            Instant::now() < deadline,
            "no turn: {:?}",
            daemon.seen.lock().unwrap()
        );
        if rustix::io::read(&controller, &mut buffer).is_err() {
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    drop(child);
    stop.store(true, Ordering::Relaxed);
    assert_eq!(turn, (id, Message::text(Role::User, "Run the tests again")));
    // A daemon that drains is restarting, whatever its records say.
    assert_eq!(said.join().unwrap(), "quip: Restarting the daemon…\n");
    let seen = daemon.seen.lock().unwrap();
    let commits: Vec<Option<EnvironmentId>> = seen
        .iter()
        .filter_map(|action| match action {
            ClientAction::SessionTransfer(action) => match &**action {
                SessionTransferAction::Commit { environment, .. } => Some(*environment),
                _ => None,
            },
            _ => None,
        })
        .collect();
    let [Some(refused), Some(kept)] = commits[..] else {
        panic!("expected two commits, each with a snapshot: {commits:?}");
    };
    let snapshots: Vec<String> = state
        .path()
        .join("environments")
        .read_dir()
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        !snapshots
            .iter()
            .any(|name| name.contains(&refused.to_string())),
        "the refused commit's snapshot is removed: {snapshots:?}"
    );
    assert!(
        snapshots
            .iter()
            .any(|name| name.contains(&kept.to_string())),
        "{snapshots:?}"
    );
    drop(terminal);
}

/// `quip --fork PREFIX --name copy` finds the chat by the start of its ID,
/// copies it into the current directory with a snapshot of the client's
/// environment, names the copy and shows its history with the new name in
/// the footer. A fork that the daemon refuses because it drains to stop
/// made no copy: the launch waits, saying so, and forks again on the daemon
/// that answers next, and the refused fork's snapshot is removed.
#[test]
fn a_fork_opens_the_copy_with_its_history_and_new_name() {
    for drained in [false, true] {
        fork_and_open(drained);
    }
}

fn fork_and_open(drained: bool) {
    use rustix::fs::{OFlags, fcntl_setfl};
    let state = tempfile::Builder::new()
        .prefix("quip-lp-")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(state.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let project = tempfile::Builder::new()
        .prefix("quip-lp-project-")
        .tempdir_in("/tmp")
        .unwrap();
    let cwd = project.path().canonicalize().unwrap();
    let chat = |id: SessionId, cwd: &str, branch: BranchId| Session {
        id,
        root_id: id,
        parent_id: None,
        copied_from: None,
        cwd: cwd.into(),
        name: "earlier work".into(),
        environment: None,
        active_branch: branch,
        metadata_revision: 1,
        created_at: 1,
        updated_at: 1,
        archived: false,
        binding: None,
    };
    let (source_id, copy_id) = (SessionId::new(), SessionId::new());
    let source_branch = Branch {
        id: BranchId::new(),
        session_id: source_id,
        head: Some(NodeId::new()),
        context_revision: 3,
    };
    let node = ConversationNode {
        step_ms: None,
        id: NodeId::new(),
        session_id: copy_id,
        branch_id: BranchId::new(),
        parent: None,
        payload: NodePayload::Message(Message::text(Role::User, "Plan the refactor")),
        created_at: 1,
    };
    let branch = Branch {
        id: node.branch_id,
        session_id: copy_id,
        head: Some(node.id),
        context_revision: 1,
    };
    let source = chat(source_id, "/elsewhere", source_branch.id);
    let copy = chat(copy_id, cwd.to_str().unwrap(), branch.id);
    let daemon = Arc::new(Daemon {
        history: vec![node],
        source: Some((source, source_branch)),
        drained_forks: Mutex::new(usize::from(drained)),
        ..Daemon::new(copy, branch)
    });
    let stop = Arc::new(AtomicBool::new(false));
    let listener = UnixListener::bind(state.path().join("daemon.sock")).unwrap();
    listen(listener, daemon.clone(), stop.clone());

    let (controller, terminal) = terminal();
    rustix::termios::tcsetwinsize(
        &terminal,
        rustix::termios::Winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )
    .unwrap();
    let prefix = source_id.to_string()[..8].to_owned();
    let mut command = Process::new(env!("CARGO_BIN_EXE_quip"));
    command
        // An SSH suggestion must not hide the name of the fork.
        .env("SSH_TTY", "/dev/pts/fixture")
        .env_remove("HOME")
        .env("NO_COLOR", "1")
        .current_dir(&cwd)
        .arg("--state-dir")
        .arg(state.path())
        .arg("--config-dir")
        .arg(state.path().join("config"))
        .args(["--fork", &prefix, "--name", "copy"])
        .stdin(Stdio::from(terminal.try_clone().unwrap()))
        .stdout(Stdio::from(terminal.try_clone().unwrap()))
        .stderr(Stdio::piped());
    let mut child = ChildGuard(command.spawn().unwrap());
    drop(command);
    let stderr = child.0.stderr.take().unwrap();
    let said = std::thread::spawn(move || {
        let mut said = String::new();
        std::io::Read::read_to_string(&mut BufReader::new(stderr), &mut said).unwrap();
        said
    });
    fcntl_setfl(&controller, OFlags::RDWR | OFlags::NONBLOCK).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut buffer = [0; 4096];
    let mut drawn = Vec::new();
    loop {
        let text = screen(&drawn).join("\n");
        if text.contains("Plan the refactor") && text.contains("\u{2022} copy") {
            break;
        }
        if let Some(status) = child.0.try_wait().unwrap() {
            panic!("the client exited before showing the copy: {status}: {text}");
        }
        assert!(
            Instant::now() < deadline,
            "the copy was not shown: {text}\n{:?}",
            daemon.seen.lock().unwrap()
        );
        match rustix::io::read(&controller, &mut buffer) {
            Ok(count) if count > 0 => drawn.extend_from_slice(&buffer[..count]),
            _ => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    drop(child);
    stop.store(true, Ordering::Relaxed);
    // A daemon that drains is restarting, whatever its records say.
    assert_eq!(
        said.join().unwrap(),
        if drained {
            "quip: Restarting the daemon…\n"
        } else {
            ""
        }
    );
    let seen = daemon.seen.lock().unwrap();
    let cwd = cwd.to_str().unwrap();
    assert!(
        seen.iter().any(|action| matches!(
            action,
            ClientAction::ResolveSession { reference, cwd: from }
                if *reference == prefix && from == cwd
        )),
        "{seen:?}"
    );
    let commands: Vec<&Command> = seen
        .iter()
        .filter_map(|action| match action {
            ClientAction::Execute(request) => Some(&request.command),
            _ => None,
        })
        .collect();
    let commands = if drained {
        let Some(Command::ForkSession {
            environment: Some(refused),
            ..
        }) = commands.first()
        else {
            panic!("expected the refused fork first: {commands:?}");
        };
        assert!(
            !state
                .path()
                .join("environments")
                .read_dir()
                .unwrap()
                .any(|entry| entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains(&refused.to_string())),
            "the refused fork's snapshot is removed"
        );
        &commands[1..]
    } else {
        &commands[..]
    };
    let [
        Command::ForkSession {
            source_session_id,
            expected_context_revision,
            target,
            cwd: Some(fork_cwd),
            environment: Some(environment),
            ..
        },
        Command::RenameSession {
            session_id, name, ..
        },
    ] = commands[..]
    else {
        panic!("expected a fork, then a rename: {commands:?}");
    };
    assert_eq!(*source_session_id, source_id);
    assert_eq!(*expected_context_revision, 3);
    assert_eq!(*target, SessionForkTarget::ActiveLeaf);
    assert_eq!(fork_cwd, cwd);
    assert_eq!((*session_id, name.as_str()), (copy_id, "copy"));
    // The copy keeps the snapshot it is bound to.
    assert!(
        state
            .path()
            .join("environments")
            .read_dir()
            .unwrap()
            .any(|entry| entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(&environment.to_string()))
    );
    assert!(seen.iter().any(|action| matches!(
        action,
        ClientAction::BindSession { session_id } if *session_id == copy_id
    )));
    drop(terminal);
}

/// A terminal launch whose `--session` or `--fork` lookup the daemon takes
/// but never answers stops with an error, as the terminal's own requests
/// do, instead of waiting without a word.
#[test]
fn a_lookup_the_daemon_never_answers_stops_a_terminal_launch() {
    use std::io::Read;
    let state = tempfile::Builder::new()
        .prefix("quip-lp-")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(state.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let listener = UnixListener::bind(state.path().join("daemon.sock")).unwrap();
    // Takes every connection and reads its requests, but never answers.
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            std::thread::spawn(move || {
                let mut buffer = [0; 4096];
                while matches!(stream.read(&mut buffer), Ok(count) if count > 0) {}
            });
        }
    });
    for flag in ["--session", "--fork"] {
        let (_controller, terminal) = terminal();
        let started = Instant::now();
        let mut command = Process::new(env!("CARGO_BIN_EXE_quip"));
        command
            .env_remove("HOME")
            .env("NO_COLOR", "1")
            .current_dir(state.path())
            .arg("--state-dir")
            .arg(state.path())
            .arg("--config-dir")
            .arg(state.path().join("config"))
            .args([flag, "abc"])
            .stdin(Stdio::from(terminal.try_clone().unwrap()))
            .stdout(Stdio::from(terminal.try_clone().unwrap()))
            .stderr(Stdio::piped());
        let mut child = ChildGuard(command.spawn().unwrap());
        drop(command);
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "{flag}: the launch kept waiting"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        let mut stderr = String::new();
        child
            .0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        assert_eq!(status.code(), Some(1), "{flag}: {stderr}");
        assert_eq!(
            stderr,
            "Error: daemon connection timed out; run quip restart if the daemon stays unresponsive\n",
            "{flag}"
        );
        drop(terminal);
    }
}

/// The text an 80 by 24 terminal shows after `output`: only cursor
/// positioning, screen clearing and printed characters count, which is all
/// the client's frames use to place text.
fn screen(output: &[u8]) -> Vec<String> {
    const ROWS: usize = 24;
    const COLUMNS: usize = 80;
    let text = String::from_utf8_lossy(output);
    let mut grid = vec![vec![' '; COLUMNS]; ROWS];
    let (mut row, mut column) = (0, 0);
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        match character {
            '\u{1b}' => match characters.next() {
                Some('[') => {
                    let mut parameters = String::new();
                    let end = loop {
                        match characters.next() {
                            Some(end @ '\u{40}'..='\u{7e}') => break end,
                            Some(parameter) => parameters.push(parameter),
                            None => break '\0',
                        }
                    };
                    match end {
                        'H' => {
                            let mut at = parameters
                                .split(';')
                                .map(|value| value.parse::<usize>().unwrap_or(1).max(1) - 1);
                            row = at.next().unwrap_or(0);
                            column = at.next().unwrap_or(0);
                        }
                        'J' if parameters == "2" => grid = vec![vec![' '; COLUMNS]; ROWS],
                        _ => {}
                    }
                }
                // An operating system command ends with BEL or ST.
                Some(']') => {
                    for character in characters.by_ref() {
                        if character == '\u{7}' || character == '\u{1b}' {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\r' => column = 0,
            '\n' => row += 1,
            character if character.is_control() => {}
            character => {
                if row < ROWS && column < COLUMNS {
                    grid[row][column] = character;
                }
                column += 1;
            }
        }
    }
    grid.into_iter()
        .map(|row| row.into_iter().collect::<String>().trim_end().to_owned())
        .collect()
}
