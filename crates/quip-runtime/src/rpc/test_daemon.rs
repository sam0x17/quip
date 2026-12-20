//! A fake daemon for the RPC's unit tests. It answers `Status`, the replay
//! of an ephemeral chat's creation, the chat's state the event stream reads
//! when it binds, `WaitEvents` from a list of events, an export that sends
//! its first chunk and never the second, durable commands once the test
//! releases them, a shell command's records from a script, and reads of the
//! blobs it holds, the chat's extension commands from a list, turns: their
//! start, held while the test asks, pause and resume of the chat's one run,
//! its tool calls, queued messages and uploads, refuses anything else as not
//! found, and counts connections and requests. Shell actions can be refused
//! or have their connection closed unanswered.

use crate::{RuntimePaths, framing};
use quip_types::{
    BlobRef, Branch, BranchId, ChatModelPreferences, ChatModelState, ClientAction, ClientRequest,
    Command, CommandOutcome, CommandRequest, CommandResult, ConversationNode, DisplayProfile,
    ErrorCode, EventWait, ExtensionCommandInfo, ExtensionCommandList, JournalEvent,
    PROTOCOL_VERSION, ProtocolError, QueuedInput, ResourceInventory, Run, RunState,
    SESSION_TRANSFER_CHUNK_BYTES, ServerResponse, ServerResult, Session, SessionId,
    SessionTransferAction, SessionTransferResult, ToolInvocation, UserShellAction, UserShellRecord,
    UserShellRequest, UserShellStatus,
};
use sha2::{Digest, Sha256};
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
    /// While set, a listing is answered only once `listing_release` is
    /// notified, as with an extension that hangs at startup.
    pub hold_listings: Arc<AtomicBool>,
    pub listing_release: Arc<Notify>,
    /// The chat's unfinished run, which a turn's start creates running, a
    /// pause pauses and a resume runs again at the next epoch.
    pub run: Arc<Mutex<Option<Run>>>,
    /// The turn commands received, in order: `start`, `pause`, `resume`,
    /// `queue` and `take`, each when it arrives.
    pub turn_actions: Arc<Mutex<Vec<&'static str>>>,
    /// The turns started, as sent.
    pub starts: Arc<Mutex<Vec<CommandRequest>>>,
    /// While set, a turn's start is answered only once `turn_release` is
    /// notified.
    pub hold_starts: Arc<AtomicBool>,
    pub turn_release: Arc<Notify>,
    /// Refusals for the next turn starts and resumes, one each.
    pub turn_refusals: Arc<Mutex<VecDeque<(ErrorCode, &'static str)>>>,
    /// The messages queued, oldest first, which a take empties.
    pub queued: Arc<Mutex<Vec<QueuedInput>>>,
    /// The uploads stored, by digest.
    pub uploads: Arc<Mutex<Vec<BlobRef>>>,
    /// While set, an upload is never answered.
    pub hold_uploads: Arc<AtomicBool>,
    /// While set, a pause leaves the run working, asking to pause.
    pub slow_pause: Arc<AtomicBool>,
    /// The chat's active branch while it has no nodes.
    pub active_branch: Arc<Mutex<Option<BranchId>>>,
    /// The tool calls of the chat's runs, in the order they are listed.
    pub tools: Arc<Mutex<Vec<ToolInvocation>>>,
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

/// A command outcome with no events.
fn outcome(request: &CommandRequest, result: CommandResult) -> ServerResult {
    ServerResult::Command(Box::new(CommandOutcome {
        command_id: request.id,
        first_event: 0,
        last_event: 0,
        result,
    }))
}

fn refusal(code: ErrorCode, message: &str) -> ProtocolError {
    ProtocolError {
        code,
        message: message.into(),
        detail: None,
    }
}

impl FakeDaemon {
    /// The chat's active branch while it has no nodes.
    pub fn branch(&self) -> BranchId {
        *self
            .active_branch
            .lock()
            .unwrap()
            .get_or_insert_with(BranchId::new)
    }

    /// A run of the chat on its active branch in `state`, which becomes the
    /// chat's run.
    pub fn set_run(&self, state: RunState, pause_requested: bool) -> Run {
        let run = Run {
            id: quip_types::RunId::new(),
            session_id: SessionId::new(),
            branch_id: self.branch(),
            epoch: 1,
            state,
            reason: None,
            pause_requested,
            pause_reason: None,
            final_response: None,
            attempt_started_at: None,
            model_retry: None,
        };
        *self.run.lock().unwrap() = Some(run.clone());
        run
    }

    /// The chat's run, by state.
    pub fn run_state(&self) -> Option<RunState> {
        self.run.lock().unwrap().as_ref().map(|run| run.state)
    }

    /// Answers a turn's start, pause or resume, or a queued message's
    /// command, as the chat's one run allows.
    async fn turn(&self, action: ClientAction) -> Result<ServerResult, ProtocolError> {
        let refused = || {
            let next = self.turn_refusals.lock().unwrap().pop_front();
            next.map(|(code, message)| Err(refusal(code, message)))
        };
        match action {
            ClientAction::StartTurn(request) => {
                self.turn_actions.lock().unwrap().push("start");
                self.starts.lock().unwrap().push((*request).clone());
                if self.hold_starts.load(Ordering::SeqCst) {
                    self.turn_release.notified().await;
                }
                if let Some(refused) = refused() {
                    return refused;
                }
                let Command::BeginTurn {
                    id,
                    session_id,
                    branch_id,
                    supersede,
                    ..
                } = request.command
                else {
                    return Err(refusal(ErrorCode::InvalidRequest, "not a turn"));
                };
                let mut current = self.run.lock().unwrap();
                match (&*current, supersede) {
                    (None, None) => {}
                    (Some(run), Some(lease)) if run.lease() == lease => {}
                    _ => {
                        return Err(refusal(
                            ErrorCode::Conflict,
                            "session already has a live run",
                        ));
                    }
                }
                let run = Run {
                    id,
                    session_id,
                    branch_id,
                    epoch: 1,
                    state: RunState::Running,
                    reason: None,
                    pause_requested: false,
                    pause_reason: None,
                    final_response: None,
                    attempt_started_at: None,
                    model_retry: None,
                };
                *current = Some(run.clone());
                Ok(outcome(&request, CommandResult::Run(run)))
            }
            ClientAction::CancelTurn(request) => {
                self.turn_actions.lock().unwrap().push("pause");
                let Command::RequestRunPause { lease } = request.command else {
                    return Err(refusal(ErrorCode::InvalidRequest, "not a pause"));
                };
                let mut current = self.run.lock().unwrap();
                let Some(run) = current.as_mut().filter(|run| run.lease() == lease) else {
                    return Err(refusal(ErrorCode::Conflict, "the run changed"));
                };
                run.pause_requested = true;
                if !self.slow_pause.load(Ordering::SeqCst) {
                    run.state = RunState::Paused;
                }
                Ok(outcome(&request, CommandResult::Run(run.clone())))
            }
            ClientAction::ResumeTurn(request) => {
                self.turn_actions.lock().unwrap().push("resume");
                if let Some(refused) = refused() {
                    return refused;
                }
                let Command::ResumeRun {
                    run_id,
                    expected_epoch,
                } = request.command
                else {
                    return Err(refusal(ErrorCode::InvalidRequest, "not a resume"));
                };
                let mut current = self.run.lock().unwrap();
                let Some(run) = current
                    .as_mut()
                    .filter(|run| run.id == run_id && run.epoch == expected_epoch)
                else {
                    return Err(refusal(ErrorCode::Conflict, "the run changed"));
                };
                run.epoch += 1;
                run.state = RunState::Running;
                run.pause_requested = false;
                Ok(outcome(&request, CommandResult::Run(run.clone())))
            }
            _ => Err(refusal(ErrorCode::InvalidRequest, "not a turn command")),
        }
    }

    /// Answers a queued message's command at once.
    fn queue(&self, request: &CommandRequest) -> Option<Result<ServerResult, ProtocolError>> {
        match &request.command {
            Command::QueueInput { lease, input, .. } => {
                self.turn_actions.lock().unwrap().push("queue");
                let current = self.run.lock().unwrap();
                let working = current.as_ref().is_some_and(|run| {
                    run.lease() == *lease
                        && !run.pause_requested
                        && matches!(run.state, RunState::Running | RunState::Waiting)
                });
                if !working {
                    return Some(Err(refusal(
                        ErrorCode::Conflict,
                        "the active turn changed before the input was queued",
                    )));
                }
                self.queued.lock().unwrap().push(input.clone());
                Some(Ok(outcome(request, CommandResult::QueuedInput(input.id))))
            }
            Command::TakeQueuedInputs { .. } => {
                self.turn_actions.lock().unwrap().push("take");
                let taken = std::mem::take(&mut *self.queued.lock().unwrap());
                Some(Ok(outcome(request, CommandResult::TakenInputs(taken))))
            }
            _ => None,
        }
    }

    /// Stores an upload, answering with its reference.
    async fn store(&self, base64: &str, media_type: &str) -> ServerResult {
        if self.hold_uploads.load(Ordering::SeqCst) {
            self.uploads.lock().unwrap().push(BlobRef {
                sha256: String::new(),
                byte_length: 0,
                media_type: "held".into(),
            });
            std::future::pending::<()>().await;
        }
        let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, base64)
            .expect("uploads are base64");
        let media_type = match media_type {
            "text/plain" => "text/plain".to_owned(),
            _ => match bytes.get(..4) {
                Some([0x89, b'P', b'N', b'G']) => "image/png".to_owned(),
                _ => "image/jpeg".to_owned(),
            },
        };
        let reference = BlobRef {
            sha256: Sha256::digest(&bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
            byte_length: bytes.len() as u64,
            media_type,
        };
        self.uploads.lock().unwrap().push(reference.clone());
        ServerResult::StoredBlob(reference)
    }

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
                chat.active_branch = match self.nodes.lock().unwrap().first() {
                    Some(node) => node.branch_id,
                    None => self.branch(),
                };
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
                if let Some(answer) = self.queue(&request) {
                    return answer;
                }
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
                    self.listing_release.notified().await;
                }
                Ok(ServerResult::ExtensionCommands(ExtensionCommandList {
                    commands: self.extension_commands.lock().unwrap().clone(),
                    diagnostics: Vec::new(),
                }))
            }
            ClientAction::GetSessionResources { .. } => {
                Ok(ServerResult::SessionResources(ResourceInventory::default()))
            }
            ClientAction::GetActiveRun { .. } => {
                Ok(ServerResult::ActiveRun(self.run.lock().unwrap().clone()))
            }
            ClientAction::ListRunTools {
                run_id,
                after,
                limit,
            } => {
                let tools = self.tools.lock().unwrap();
                let of_run = tools.iter().filter(|tool| tool.run_id == run_id);
                let later = of_run
                    .skip_while(|tool| after.is_some_and(|after| tool.id != after))
                    .skip(usize::from(after.is_some()));
                Ok(ServerResult::Tools(
                    later.take(limit as usize).cloned().collect(),
                ))
            }
            ClientAction::GetRun { run_id } => self
                .run
                .lock()
                .unwrap()
                .clone()
                .filter(|run| run.id == run_id)
                .map(ServerResult::Run)
                .ok_or_else(|| refusal(ErrorCode::NotFound, "no such run")),
            action @ (ClientAction::StartTurn(_)
            | ClientAction::CancelTurn(_)
            | ClientAction::ResumeTurn(_)) => self.turn(action).await,
            ClientAction::ExpandPromptTemplate { .. } => Ok(ServerResult::ExpandedPrompt(None)),
            ClientAction::StoreImageBlob { base64 } => Ok(self.store(&base64, "image").await),
            ClientAction::StoreTextBlob { base64 } => Ok(self.store(&base64, "text/plain").await),
            ClientAction::GetGoalCard { .. } => Ok(ServerResult::GoalCard(None)),
            ClientAction::GetChatModels { session_id } => {
                Ok(ServerResult::ChatModels(ChatModelState {
                    turn_preferences: None,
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
                    switch_effort: Default::default(),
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
