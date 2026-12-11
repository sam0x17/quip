//! A fake daemon for the RPC's unit tests. It answers `Status`, the replay
//! of an ephemeral chat's creation, the chat's state the event stream reads
//! when it binds, `WaitEvents` from a list of events, an export that sends
//! its first chunk and never the second, durable commands once the test
//! releases them, a shell command's records from a script, and reads of the
//! blobs it holds, the chat's extension commands from a list, refuses
//! anything else as not found, and counts connections and requests. Shell
//! actions can be refused or have their connection closed unanswered.

use crate::{RuntimePaths, framing};
use quip_types::{
    Branch, BranchId, ChatModelPreferences, ChatModelState, ClientAction, ClientRequest, Command,
    CommandOutcome, CommandResult, ConversationNode, DisplayProfile, ErrorCode, EventWait,
    ExtensionCommandInfo, ExtensionCommandList, JournalEvent, PROTOCOL_VERSION, ProtocolError,
    ResourceInventory, SESSION_TRANSFER_CHUNK_BYTES, ServerResponse, ServerResult, Session,
    SessionId, SessionTransferAction, SessionTransferResult, UserShellAction, UserShellRecord,
    UserShellRequest, UserShellStatus,
};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};
use tokio::{
    io::BufReader,
    net::{UnixListener, UnixStream},
    sync::Notify,
};

/// What happens to the next shell action of one kind.
#[derive(Clone, Debug)]
pub(crate) enum ShellFault {
    /// Refused with this code and message.
    Refuse(ErrorCode, &'static str),
    /// The connection closes without an answer.
    HangUp,
    /// Answered with no record, as for a shell on another branch.
    Missing,
}

#[derive(Clone, Default)]
pub(crate) struct FakeDaemon {
    pub connections: Arc<AtomicUsize>,
    /// Connections the client closed.
    pub closed: Arc<AtomicUsize>,
    pub statuses: Arc<AtomicUsize>,
    /// While set, requests are read and never answered, as at the daemon's
    /// connection cap.
    pub silent: Arc<AtomicBool>,
    /// The chat's journal head that `WaitEvents` reports.
    pub head: Arc<AtomicU64>,
    pub pid: Arc<AtomicU64>,
    /// When the chat a creation replay reports was created.
    pub created_at: Arc<AtomicU64>,
    /// The errors the next creation replays answer, one each.
    pub refusals: Arc<Mutex<VecDeque<ErrorCode>>>,
    /// The bound chat's nodes, all on its active branch, oldest first.
    pub nodes: Arc<Mutex<Vec<ConversationNode>>>,
    /// Blob reads asked for. Only the blobs in `blobs` are read.
    pub blob_reads: Arc<AtomicUsize>,
    /// The bytes of the blobs it holds, by digest.
    pub blobs: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    /// The records of the shell command, oldest first: its start and each
    /// inspection answer with the next, and the last one stays. A cancel
    /// leaves only the last record, cancelled.
    pub shells: Arc<Mutex<VecDeque<UserShellRecord>>>,
    /// The shell actions received: `start`, `inspect`, `active` or `cancel`.
    pub shell_actions: Arc<Mutex<Vec<&'static str>>>,
    /// The shell command started.
    pub shell: Arc<Mutex<Option<UserShellRequest>>>,
    /// Faults for shell actions, oldest first: an action named as the
    /// first one is (`start`, `inspect`, `active` or `cancel`) takes it
    /// instead of being served.
    pub shell_faults: Arc<Mutex<VecDeque<(&'static str, ShellFault)>>>,
    /// The events `WaitEvents` pages, oldest first.
    pub events: Arc<Mutex<Vec<JournalEvent>>>,
    /// Each long-polling `WaitEvents`: the events it asked for at most and
    /// those it was given.
    pub waits: Arc<Mutex<Vec<(u32, usize)>>>,
    /// While set, `WaitEvents` fails as a daemon of another protocol does.
    pub incompatible: Arc<AtomicBool>,
    /// Export chunks read, the first of which the daemon answers.
    pub export_reads: Arc<AtomicUsize>,
    /// Durable commands received. Each is answered, with the chat it names
    /// and no events, once `release` is notified.
    pub commands: Arc<AtomicUsize>,
    pub release: Arc<Notify>,
    /// The chat's extension commands, which a listing answers.
    pub extension_commands: Arc<Mutex<Vec<ExtensionCommandInfo>>>,
    /// Listings of the extension commands asked for.
    pub listings: Arc<AtomicUsize>,
    /// While set, a listing is never answered, as with an extension that
    /// hangs at startup.
    pub hold_listings: Arc<AtomicBool>,
}

fn shell_action(action: &UserShellAction) -> &'static str {
    match action {
        UserShellAction::Start(_) => "start",
        UserShellAction::Inspect { .. } => "inspect",
        UserShellAction::Active(_) => "active",
        UserShellAction::Cancel { .. } => "cancel",
    }
}

pub(crate) fn session(id: SessionId, created_at: u64) -> Session {
    Session {
        id,
        root_id: id,
        parent_id: None,
        copied_from: None,
        cwd: "/".into(),
        name: String::new(),
        environment: None,
        active_branch: BranchId::new(),
        metadata_revision: 0,
        created_at,
        updated_at: created_at,
        archived: false,
        binding: None,
    }
}

impl FakeDaemon {
    /// Makes the next creation replay fail with `code`.
    pub fn refuse_replay(&self, code: ErrorCode) {
        self.refusals.lock().unwrap().push_back(code);
    }

    /// The fault the next shell action takes, if any.
    fn shell_fault(&self, action: &ClientAction) -> Option<ShellFault> {
        let ClientAction::UserShell(action) = action else {
            return None;
        };
        let mut faults = self.shell_faults.lock().unwrap();
        faults
            .front()
            .is_some_and(|(name, _)| *name == shell_action(action))
            .then(|| faults.pop_front().unwrap().1)
    }

    /// The shell command's next record, as the script gives it.
    fn user_shell(&self, action: UserShellAction) -> Option<UserShellRecord> {
        let mut shells = self.shells.lock().unwrap();
        let name = shell_action(&action);
        if let UserShellAction::Start(request) = &action {
            *self.shell.lock().unwrap() = Some(request.clone());
        }
        self.shell_actions.lock().unwrap().push(name);
        let request = self.shell.lock().unwrap().clone();
        let mut record = match action {
            UserShellAction::Active(_) => shells
                .front()
                .filter(|shell| shell.status == UserShellStatus::Running)
                .cloned()?,
            UserShellAction::Cancel { .. } => {
                let running = shells.front().cloned()?;
                let last = shells.back().cloned()?;
                shells.clear();
                shells.push_back(UserShellRecord {
                    status: UserShellStatus::Cancelled,
                    ..last
                });
                running
            }
            UserShellAction::Start(_) | UserShellAction::Inspect { .. } if shells.len() > 1 => {
                shells.pop_front()?
            }
            UserShellAction::Start(_) | UserShellAction::Inspect { .. } => {
                shells.front().cloned()?
            }
        };
        if let Some(request) = request {
            record.request = request;
        }
        Some(record)
    }

    async fn answer(&self, action: ClientAction) -> Result<ServerResult, ProtocolError> {
        match action {
            ClientAction::Status => {
                self.statuses.fetch_add(1, Ordering::SeqCst);
                Ok(ServerResult::Status {
                    journal_version: 1,
                    last_event: 0,
                    daemon_pid: self.pid.load(Ordering::SeqCst) as u32,
                })
            }
            ClientAction::OpenEphemeral { request, .. } => {
                if let Some(code) = self.refusals.lock().unwrap().pop_front() {
                    return Err(ProtocolError {
                        code,
                        message: "refused by the fake daemon".into(),
                        detail: None,
                    });
                }
                let Command::CreateSession { id, .. } = request.command else {
                    panic!("expected a creation");
                };
                Ok(ServerResult::Command(Box::new(CommandOutcome {
                    command_id: request.id,
                    first_event: 1,
                    last_event: 1,
                    result: CommandResult::Session(session(
                        id,
                        self.created_at.load(Ordering::SeqCst),
                    )),
                })))
            }
            ClientAction::GetSession { session_id } => {
                let mut chat = session(session_id, 0);
                if let Some(node) = self.nodes.lock().unwrap().first() {
                    chat.active_branch = node.branch_id;
                }
                Ok(ServerResult::Session(chat))
            }
            ClientAction::GetBranch { branch_id } => Ok(ServerResult::Branch(Branch {
                id: branch_id,
                session_id: SessionId::new(),
                head: self.nodes.lock().unwrap().last().map(|node| node.id),
                context_revision: 0,
            })),
            ClientAction::ReadBranch { before, limit, .. } => {
                let nodes = self.nodes.lock().unwrap();
                let older = nodes
                    .iter()
                    .rev()
                    .skip_while(|node| before.is_some_and(|before| node.id != before))
                    .skip(usize::from(before.is_some()));
                Ok(ServerResult::Nodes(
                    older.take(limit as usize).cloned().collect(),
                ))
            }
            ClientAction::ReadSessionNodes { after, limit, .. } => {
                let nodes = self.nodes.lock().unwrap();
                let newer = nodes
                    .iter()
                    .skip_while(|node| after.is_some_and(|after| node.id != after))
                    .skip(usize::from(after.is_some()));
                Ok(ServerResult::SessionNodes(
                    newer.take(limit as usize).cloned().collect(),
                ))
            }
            ClientAction::ReadBlob {
                reference,
                offset,
                length,
            } => {
                self.blob_reads.fetch_add(1, Ordering::SeqCst);
                let blobs = self.blobs.lock().unwrap();
                let Some(blob) = blobs.get(&reference.sha256) else {
                    return Err(ProtocolError {
                        code: ErrorCode::NotFound,
                        message: "no such blob here".into(),
                        detail: None,
                    });
                };
                let start = (offset as usize).min(blob.len());
                let end = (start + length as usize).min(blob.len());
                Ok(ServerResult::BlobChunk {
                    reference,
                    offset,
                    bytes: blob[start..end].to_vec(),
                })
            }
            ClientAction::UserShell(action) => Ok(ServerResult::UserShell(
                self.user_shell(*action).map(Box::new),
            )),
            ClientAction::WaitEvents { .. } if self.incompatible.load(Ordering::SeqCst) => {
                Err(ProtocolError {
                    code: ErrorCode::VersionMismatch,
                    message: "another protocol".into(),
                    detail: None,
                })
            }
            ClientAction::WaitEvents {
                after,
                limit,
                wait_ms,
                ..
            } => {
                let page: Vec<JournalEvent> = self
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|event| event.sequence > after)
                    .take(limit as usize)
                    .cloned()
                    .collect();
                if wait_ms > 0 {
                    self.waits.lock().unwrap().push((limit, page.len()));
                }
                if page.is_empty() && limit > 0 && wait_ms > 0 {
                    // A short wait keeps a polling client from spinning.
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                let last = self
                    .events
                    .lock()
                    .unwrap()
                    .last()
                    .map(|event| event.sequence);
                let session_head = last.unwrap_or(0).max(self.head.load(Ordering::SeqCst));
                Ok(ServerResult::EventWait(Box::new(EventWait {
                    events: page,
                    head: session_head.max(9),
                    session_head,
                    preview: None,
                    timed_out: false,
                })))
            }
            ClientAction::SessionTransfer(action) => match *action {
                SessionTransferAction::Export { .. } => Ok(ServerResult::SessionTransfer(
                    Box::new(SessionTransferResult::Exported {
                        length: 2 * SESSION_TRANSFER_CHUNK_BYTES as u64,
                        sha256: "0".repeat(64),
                    }),
                )),
                SessionTransferAction::Read { offset, length } => {
                    if self.export_reads.fetch_add(1, Ordering::SeqCst) > 0 {
                        std::future::pending::<()>().await;
                    }
                    let bytes = vec![b'x'; length as usize];
                    Ok(ServerResult::SessionTransfer(Box::new(
                        SessionTransferResult::Data {
                            offset,
                            base64: base64::Engine::encode(
                                &base64::engine::general_purpose::STANDARD,
                                bytes,
                            ),
                        },
                    )))
                }
                _ => Ok(ServerResult::SessionTransfer(Box::new(
                    SessionTransferResult::Closed,
                ))),
            },
            ClientAction::Execute(request) => {
                self.commands.fetch_add(1, Ordering::SeqCst);
                self.release.notified().await;
                let session_id = match request.command {
                    Command::RenameSession { session_id, .. }
                    | Command::ArchiveSession { session_id, .. } => session_id,
                    _ => SessionId::new(),
                };
                Ok(ServerResult::Command(Box::new(CommandOutcome {
                    command_id: request.id,
                    first_event: 0,
                    last_event: 0,
                    result: CommandResult::Session(session(session_id, 0)),
                })))
            }
            ClientAction::ListExtensionCommands { .. } => {
                self.listings.fetch_add(1, Ordering::SeqCst);
                if self.hold_listings.load(Ordering::SeqCst) {
                    std::future::pending::<()>().await;
                }
                Ok(ServerResult::ExtensionCommands(ExtensionCommandList {
                    commands: self.extension_commands.lock().unwrap().clone(),
                    diagnostics: Vec::new(),
                }))
            }
            ClientAction::GetSessionResources { .. } => {
                Ok(ServerResult::SessionResources(ResourceInventory::default()))
            }
            ClientAction::GetActiveRun { .. } => Ok(ServerResult::ActiveRun(None)),
            ClientAction::GetGoalCard { .. } => Ok(ServerResult::GoalCard(None)),
            ClientAction::GetChatModels { session_id } => {
                Ok(ServerResult::ChatModels(ChatModelState {
                    session_id,
                    preferences: ChatModelPreferences::default(),
                    models: Vec::new(),
                    display: DisplayProfile {
                        model: "qwen".into(),
                        thinking: "off".into(),
                        context_tokens: 65_536,
                        automatic_compaction: true,
                        context_policy: None,
                    },
                    context_limit: 65_536,
                    context_choices: Vec::new(),
                    context_reason: String::new(),
                    context_hint: String::new(),
                    context_conservative: false,
                    default_thinking: None,
                    providers: Vec::new(),
                    switch_thinking: Default::default(),
                    thinking_default: None,
                }))
            }
            _ => Err(ProtocolError {
                code: ErrorCode::NotFound,
                message: "nothing here".into(),
                detail: None,
            }),
        }
    }

    fn start(&self, paths: &RuntimePaths) {
        std::fs::create_dir_all(&paths.state).unwrap();
        let listener = UnixListener::bind(paths.socket()).unwrap();
        let daemon = self.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                daemon.connections.fetch_add(1, Ordering::SeqCst);
                let daemon = daemon.clone();
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    while let Ok(Some(frame)) = framing::read_frame(&mut stream).await {
                        if daemon.silent.load(Ordering::SeqCst) {
                            std::future::pending::<()>().await;
                        }
                        let request: ClientRequest = serde_json::from_slice(&frame).unwrap();
                        let result = match daemon.shell_fault(&request.action) {
                            Some(ShellFault::HangUp) => break,
                            Some(ShellFault::Refuse(code, message)) => Err(ProtocolError {
                                code,
                                message: message.into(),
                                detail: None,
                            }),
                            Some(ShellFault::Missing) => Ok(ServerResult::UserShell(None)),
                            // A client that hangs up while waiting for an
                            // answer closes the connection, as the daemon
                            // notices.
                            None => tokio::select! {
                                result = daemon.answer(request.action) => result,
                                () = hung_up(stream.get_ref()) => break,
                            },
                        };
                        let response = ServerResponse {
                            version: PROTOCOL_VERSION,
                            request_id: request.request_id,
                            result,
                        };
                        if framing::write_frame(stream.get_mut(), &response)
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    daemon.closed.fetch_add(1, Ordering::SeqCst);
                });
            }
        });
    }
}

/// Resolves when the client closes `stream`. Clients send nothing while
/// they wait for an answer, so any byte read here is the end.
async fn hung_up(stream: &UnixStream) {
    let mut byte = [0_u8; 1];
    loop {
        if stream.readable().await.is_err() {
            return;
        }
        match stream.try_read(&mut byte) {
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            _ => return,
        }
    }
}

pub(crate) struct Fixture {
    _root: tempfile::TempDir,
    pub paths: RuntimePaths,
    pub daemon: FakeDaemon,
}

/// A fake daemon with process ID 77 on a socket of its own.
pub(crate) fn fixture() -> Fixture {
    // A short root under /tmp fits macOS's Unix socket path limit.
    let root = tempfile::Builder::new()
        .prefix("quip-pool-")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
    let daemon = FakeDaemon::default();
    daemon.pid.store(77, Ordering::SeqCst);
    daemon.start(&paths);
    Fixture {
        _root: root,
        paths,
        daemon,
    }
}
