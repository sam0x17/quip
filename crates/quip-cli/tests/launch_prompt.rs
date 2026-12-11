//! A prompt on the command line of a terminal launch that opens an existing
//! chat, `quip -c PROMPT` or `quip --session ID PROMPT`, end to end in a
//! pseudo-terminal: the terminal opens the chat and sends the prompt as its
//! next turn. A scripted daemon answers each request on every connection the
//! client opens and records them; nothing else runs.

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
    session: Session,
    branch: Branch,
    seen: Mutex<Vec<ClientAction>>,
}

impl Daemon {
    fn answer(&self, action: &ClientAction) -> Result<ServerResult, ProtocolError> {
        let id = self.session.id;
        Ok(match action {
            ClientAction::GetDisplayProfile => ServerResult::DisplayProfile(None),
            ClientAction::GetSession { session_id } if *session_id == id => {
                ServerResult::Session(self.session.clone())
            }
            ClientAction::ListSessionPage { before: None, .. } => {
                ServerResult::Sessions(vec![self.session.clone()])
            }
            ClientAction::ListSessionPage { .. } => ServerResult::Sessions(Vec::new()),
            ClientAction::BindSession { session_id } if *session_id == id => {
                ServerResult::BoundSession {
                    session: self.session.clone(),
                    ephemeral: false,
                }
            }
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

fn chat_models(session_id: SessionId) -> ChatModelState {
    ChatModelState {
        session_id,
        preferences: ChatModelPreferences::default(),
        models: Vec::new(),
        display: DisplayProfile {
            model: "fixture".into(),
            thinking: "off".into(),
            context_tokens: 4_096,
            automatic_compaction: false,
        },
        context_limit: 4_096,
        context_choices: vec![4_096],
        context_reason: String::new(),
        context_hint: String::new(),
        default_thinking: None,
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
    for continued in [true, false] {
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
        let daemon = Arc::new(Daemon {
            session,
            branch,
            seen: Mutex::default(),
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
            .arg(state.path().join("config"));
        if continued {
            command.arg("-c");
        } else {
            command.args(["--session", &id.to_string()]);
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
        assert!(bind < tools && tools < start, "{seen:?}");
        drop(terminal);
    }
}
