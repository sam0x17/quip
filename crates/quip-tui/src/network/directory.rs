//! The upstream question for a chat whose stored working directory is gone:
//! "Continue in" another directory, "Fork into" it, or Cancel. The worker
//! asks before it shows such a chat, and the user's choice comes back as
//! [`Action::AnswerDirectory`]. Cancel never reaches the worker.

use super::*;
use std::path::Path;

/// The upstream error when its own working directory was removed.
const PROCESS_CWD_GONE: &str = "Error: The current working directory no longer exists. Change to an existing directory and try again.";

/// The choices that reach the worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DirectoryChoice {
    /// Run the chat in the offered directory through its directory override,
    /// keeping its stored directory, so the next attach asks again.
    Continue,
    /// Copy the chat's active path into a new chat in the offered directory,
    /// bound to this client's environment.
    Fork,
}

/// A chat whose directory is missing, waiting for the user's choice.
pub(crate) struct DirectoryQuestion {
    /// The upstream title: `Session cwd does not exist: <path>`.
    pub(crate) title: String,
    /// The existing directory offered instead, canonical.
    pub(crate) fallback: String,
    /// No chat is shown yet. Cancel exits, and a refused choice ends the
    /// client with the upstream error.
    pub(crate) startup: bool,
    /// The command the daemon refused because the shown chat's directory is
    /// missing. The UI sends it again once the chosen chat is shown.
    pub(crate) refused: Option<Refused>,
    session_id: SessionId,
}

/// A command refused because its chat's directory is missing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// A prompt, as the user typed it.
    Turn(String),
    /// `/run-resume`, which a fork has no run for.
    RunResume,
    Shell(UserShellRequest),
    Extension(ExtensionCommandRequest),
}

impl Refused {
    /// The text the user sent, which Cancel leaves in the editor.
    pub(crate) fn draft(&self) -> String {
        match self {
            Self::Turn(draft) => draft.clone(),
            Self::RunResume => "/run-resume".into(),
            Self::Shell(request) => format!(
                "{}{}",
                if request.exclude_from_context {
                    "!!"
                } else {
                    "!"
                },
                request.command
            ),
            Self::Extension(request) if request.arguments.is_empty() => {
                format!("/{}", request.command)
            }
            Self::Extension(request) => format!("/{} {}", request.command, request.arguments),
        }
    }
}

/// The question for a command the daemon refused because the chat's
/// directory is missing, offering this process's directory as upstream offers its
/// own. `None` for any other refusal, for an ephemeral chat, whose directory
/// cannot change, and when this process's directory is gone too: the
/// refusal is then shown as before.
pub(super) fn refused_question(
    error: &ProtocolError,
    private: bool,
    refused: Refused,
) -> Option<DirectoryQuestion> {
    let Some(ErrorDetail::MissingWorkingDirectory {
        session_id,
        cwd,
        cwd_override,
    }) = &error.detail
    else {
        return None;
    };
    if private {
        return None;
    }
    Some(DirectoryQuestion {
        title: format!(
            "Session cwd does not exist: {}",
            cwd_override.as_deref().unwrap_or(cwd)
        ),
        fallback: fallback_directory(None, std::env::current_dir().ok())?,
        startup: false,
        refused: Some(refused),
        session_id: *session_id,
    })
}

impl DirectoryQuestion {
    /// The chat whose directory is missing.
    pub(crate) fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// The upstream three options, in its order and words.
    pub(crate) fn options(&self) -> Vec<String> {
        vec![
            format!("Continue in {} (asks again next time)", self.fallback),
            format!(
                "Fork into {} (new session ID, original kept)",
                self.fallback
            ),
            "Cancel".into(),
        ]
    }
}

#[cfg(test)]
impl DirectoryQuestion {
    pub(crate) fn for_tests(
        session_id: SessionId,
        cwd: &str,
        fallback: &str,
        startup: bool,
    ) -> Self {
        Self {
            title: format!("Session cwd does not exist: {cwd}"),
            fallback: fallback.into(),
            startup,
            refused: None,
            session_id,
        }
    }

    pub(crate) fn refused_for_tests(session_id: SessionId, refused: Refused) -> Self {
        Self {
            title: "Session cwd does not exist: /gone/project".into(),
            fallback: "/here".into(),
            startup: false,
            refused: Some(refused),
            session_id,
        }
    }
}

/// The worker's memory of a question between its answer and the attach.
#[derive(Default)]
pub(super) struct State {
    /// The chat the user chose to continue in its override. Its next attach
    /// shows it without asking; the one after asks again, as upstream does.
    checked: Option<SessionId>,
    /// The status upstream shows once the chosen chat is shown.
    notice: Option<(SessionId, String)>,
    /// A committed move can wait for the new folder's trust prompt.
    /// Show the confirmation only with the matching destination.
    pub(super) moved: Option<(SessionId, String, bool)>,
}

/// A choice being committed.
pub(super) struct Step {
    question: DirectoryQuestion,
    kind: StepKind,
    /// The chat as read when the choice was made, or again after a revision
    /// conflict.
    source: Session,
    retried: bool,
    /// An attempt of the command being sent got no reply, so the daemon may
    /// have committed it.
    unanswered: bool,
}

impl Step {
    /// The command was sent and no reply came; it is sent again as is.
    pub(super) fn went_unanswered(&mut self) {
        self.unanswered = true;
    }

    fn definite(&self, error: &ProtocolError) -> bool {
        definite(error, self.unanswered)
    }
}

/// Whether a refusal shows that a command did not commit. The daemon replays
/// a committed command before it checks one, so a failed check, a revision
/// conflict or an unknown chat is definite. A daemon that cannot read the
/// request (another protocol version, an action it cannot decode) refuses
/// before that lookup, so its refusal is definite only while no earlier
/// attempt went `unanswered`, as for `quip session refresh-env`. An internal
/// error never is.
pub(super) fn definite(error: &ProtocolError, unanswered: bool) -> bool {
    match error.code {
        ErrorCode::Busy | ErrorCode::Internal => false,
        _ => !(unanswered && quip_runtime::refused_unread(error)),
    }
}

enum StepKind {
    Continue,
    Fork {
        snapshot: EnvironmentId,
    },
    /// Compatibility with daemons that refused to fork an empty chat.
    /// A new daemon copies its settings in the fork transaction.
    Empty {
        snapshot: EnvironmentId,
    },
}

impl StepKind {
    fn snapshot(&self) -> Option<EnvironmentId> {
        match self {
            Self::Continue => None,
            Self::Fork { snapshot } | Self::Empty { snapshot } => Some(*snapshot),
        }
    }
}

/// The canonical path of an existing directory, as the daemon requires for
/// an override or a fork.
fn existing_directory(path: &Path) -> Option<String> {
    let path = std::fs::canonicalize(path)
        .ok()
        .filter(|path| path.is_dir())?;
    path.into_os_string().into_string().ok()
}

/// Upstream offers its runtime directory: the shown chat's, or this process's
/// (`process`) when no chat is shown or the chat's directory is gone too.
pub(super) fn fallback_directory(
    attached: Option<&Session>,
    process: Option<std::path::PathBuf>,
) -> Option<String> {
    attached
        .and_then(|session| existing_directory(Path::new(session.effective_cwd())))
        .or_else(|| process.and_then(|cwd| existing_directory(&cwd)))
}

/// Whether a launch straight into a chat will ask about its missing stored
/// directory before showing it. Upstream asks before its interface starts, so the
/// client then draws in place on the main screen, as it does for the launch
/// picker, and enters fullscreen only once a chat is shown. A chat that
/// cannot be read in time launches as usual, and the worker still asks.
pub(crate) async fn asks_at_launch(client: &mut Client, mode: &LaunchMode) -> bool {
    let LaunchMode::Resume {
        session: Some(id), ..
    } = mode
    else {
        return false;
    };
    match tokio::time::timeout(
        Duration::from_millis(250),
        client.request(ClientAction::GetSession { session_id: *id }),
    )
    .await
    {
        Ok(Ok(ServerResult::Session(session))) => {
            session.id == *id && !session.archived && !Path::new(&session.cwd).exists()
        }
        _ => false,
    }
}

/// Whether the daemon refused a command only because the chat changed
/// since it was read.
pub(super) fn stale_revision(error: &ProtocolError) -> bool {
    error.code == ErrorCode::Conflict && refusal(error).starts_with("expected revision ")
}

impl Worker {
    /// Whether a persistent chat can be shown. When its stored directory is
    /// gone (the upstream `existsSync` test, so a regular file counts as existing)
    /// the user is asked instead, and the attach stops here. A chat the user
    /// just chose to continue is shown without asking, and so is the result
    /// of a `/tree` move, fork or clone or a branch summary's jump: upstream asks
    /// when it switches or imports a session, never in `navigateTree` or
    /// `fork`, which keep the directory the chat runs in.
    pub(super) async fn directory_ready(&mut self, session: &mut Session) -> bool {
        // Shown in the directory just chosen, even when the stored one is
        // back or is a file.
        if self.paths.is_remote()
            || self.directory.checked == Some(session.id)
            || self
                .deferred_tree
                .as_ref()
                .is_some_and(|(id, ..)| *id == session.id)
        {
            return true;
        }
        let stored = Path::new(&session.cwd);
        if stored.exists() {
            // A stored path that is a file keeps the override that lets the
            // chat run at all.
            if stored.is_dir() {
                self.clear_stale_override(session).await;
            }
            return true;
        }
        let startup = self.attached.is_none();
        let update = match fallback_directory(self.attached.as_ref(), std::env::current_dir().ok())
        {
            Some(fallback) => Update::DirectoryMissing(Box::new(DirectoryQuestion {
                title: format!("Session cwd does not exist: {}", session.cwd),
                fallback,
                startup,
                refused: None,
                session_id: session.id,
            })),
            None => Update::DirectoryFailed {
                message: PROCESS_CWD_GONE.into(),
                startup,
            },
        };
        self.emit(update).await;
        false
    }

    /// Binding another chat on an ephemeral chat's connection releases that
    /// chat, which must survive a Cancel. So the next chat is read over
    /// another connection and checked before it is bound. A chat that cannot
    /// be read this way is left to the bind, which reports it.
    pub(super) async fn directory_ready_before_bind(&mut self, id: SessionId) -> bool {
        match self
            .durable(ClientAction::GetSession { session_id: id })
            .await
        {
            Ok(ServerResult::Session(mut session)) if session.id == id && !session.archived => {
                self.directory_ready(&mut session).await
            }
            _ => true,
        }
    }

    /// Upstream asks only while the stored directory is missing, so once it exists
    /// again the override chosen meanwhile is cleared, also for the agent
    /// chats that share it, and the chat runs in its own directory again. A
    /// chat changed by another client is read again and cleared once more
    /// if its override is still set. Nothing is reported: a failure leaves
    /// the override, and the chat is shown either way.
    async fn clear_stale_override(&mut self, session: &mut Session) {
        for _ in 0..2 {
            if session
                .binding
                .as_ref()
                .is_none_or(|binding| binding.cwd_override.is_none())
            {
                return;
            }
            let command = CommandRequest::new(Command::SetSessionCwdOverride {
                session_id: session.id,
                expected_revision: session.metadata_revision,
                cwd: None,
                descendants: true,
            });
            match self
                .durable(ClientAction::SessionEnvironment(Box::new(command)))
                .await
            {
                Ok(ServerResult::Command(receipt)) => {
                    if let CommandResult::EnvironmentBound {
                        session: cleared, ..
                    } = receipt.result
                        && cleared.id == session.id
                    {
                        *session = cleared;
                    }
                    return;
                }
                Err(TuiError::Runtime(RuntimeError::Remote(error))) if stale_revision(&error) => {
                    match self.durable_session(session.id).await {
                        Ok(current) if Path::new(&current.cwd).exists() => *session = current,
                        _ => return,
                    }
                }
                _ => return,
            }
        }
    }

    /// Reports a choice that could not be made. At startup upstream prints the
    /// error in red and exits 1; in a chat it is the status.
    async fn directory_failed(&self, question: &DirectoryQuestion, message: String) {
        let startup = question.startup;
        self.emit(Update::DirectoryFailed {
            message: if startup {
                format!("Error: {message}")
            } else {
                message
            },
            startup,
        })
        .await;
    }

    /// Requests about a chat that is not the ephemeral chat shown, whose
    /// connection only reaches that chat.
    async fn durable(&mut self, action: ClientAction) -> Result<ServerResult, TuiError> {
        if self.private_scope.is_some() {
            let mut client = connect(&self.paths).await?;
            return exchange(&mut client, action).await;
        }
        self.ask(action).await
    }

    async fn durable_session(&mut self, id: SessionId) -> Result<Session, TuiError> {
        match self
            .durable(ClientAction::GetSession { session_id: id })
            .await?
        {
            ServerResult::Session(session) => Ok(session),
            _ => Err(TuiError::Message("unexpected session response".into())),
        }
    }

    /// Starts committing the user's choice, with the chat read again: the
    /// question may have been open for a while.
    pub(super) async fn answer_directory(
        &mut self,
        question: DirectoryQuestion,
        choice: DirectoryChoice,
    ) -> Result<(), TuiError> {
        let source = match self.durable_session(question.session_id).await {
            Ok(source) => source,
            Err(error) => {
                let message = self.said(&error).await;
                self.directory_failed(&question, message).await;
                return Ok(());
            }
        };
        let kind = match choice {
            DirectoryChoice::Continue => StepKind::Continue,
            // Upstream forks in the launching process's environment, so the fork
            // gets this client's, which also binds a chat that had none.
            DirectoryChoice::Fork => match EnvironmentStore::open(&self.paths.state)
                .and_then(|store| store.capture_current())
            {
                Ok(snapshot) => StepKind::Fork { snapshot },
                Err(error) => {
                    self.directory_failed(&question, error.to_string()).await;
                    return Ok(());
                }
            },
        };
        self.commit_directory(Step {
            question,
            kind,
            source,
            retried: false,
            unanswered: false,
        })
        .await
    }

    async fn commit_directory(&mut self, step: Step) -> Result<(), TuiError> {
        if self.stage_directory(step).await {
            self.finish_pending().await?;
        }
        Ok(())
    }

    /// Makes the step's command pending. False when the step failed before
    /// it had one, and said so.
    async fn stage_directory(&mut self, mut step: Step) -> bool {
        // Each call sends a new command.
        step.unanswered = false;
        let fallback = step.question.fallback.clone();
        let source = &step.source;
        let action = match step.kind {
            StepKind::Continue => ClientAction::SessionEnvironment(Box::new(CommandRequest::new(
                Command::SetSessionCwdOverride {
                    session_id: source.id,
                    expected_revision: source.metadata_revision,
                    cwd: Some(fallback),
                    descendants: true,
                },
            ))),
            StepKind::Fork { snapshot } => {
                let branch = match self
                    .durable(ClientAction::GetBranch {
                        branch_id: source.active_branch,
                    })
                    .await
                {
                    Ok(ServerResult::Branch(branch)) => branch,
                    result => {
                        let message = match result {
                            Err(error) => self.said(&error).await,
                            Ok(_) => "unexpected branch response".into(),
                        };
                        self.discard_snapshot(snapshot);
                        self.directory_failed(&step.question, message).await;
                        return false;
                    }
                };
                ClientAction::Execute(Box::new(CommandRequest::new(Command::ForkSession {
                    source_session_id: source.id,
                    expected_revision: source.metadata_revision,
                    expected_context_revision: branch.context_revision,
                    target: SessionForkTarget::ActiveLeaf,
                    id: SessionId::new(),
                    branch_id: BranchId::new(),
                    cwd: Some(fallback),
                    environment: Some(snapshot),
                })))
            }
            StepKind::Empty { snapshot } => {
                // The new chat keeps the chat's own tool selection, as a fork
                // would; without it the chat would come back with every tool.
                let tools = match self
                    .durable(ClientAction::GetChatTools {
                        session_id: source.id,
                    })
                    .await
                {
                    Ok(ServerResult::ChatTools(state)) if state.session_id == source.id => {
                        Some(state.record.flags).filter(|flags| !flags.is_default())
                    }
                    result => {
                        let message = match result {
                            Err(error) => self.said(&error).await,
                            Ok(_) => "unexpected tool selection response".into(),
                        };
                        self.discard_snapshot(snapshot);
                        self.directory_failed(&step.question, message).await;
                        return false;
                    }
                };
                ClientAction::Execute(Box::new(CommandRequest::new(Command::CreateSession {
                    id: SessionId::new(),
                    branch_id: BranchId::new(),
                    parent_id: None,
                    cwd: fallback,
                    name: source.name.clone(),
                    environment: Some(snapshot),
                    tools,
                })))
            }
        };
        self.pending = Some(Pending {
            action,
            after: After::Directory(Box::new(step)),
        });
        true
    }

    /// The daemon refused the choice. A chat changed by another client is
    /// read again and tried once more; a chat with nothing to copy becomes a
    /// new empty chat; any other refusal is final and deletes the snapshot
    /// captured for it, unless the fork may have committed after all. True
    /// when a new attempt is pending, for the caller to send.
    pub(super) async fn directory_refused(
        &mut self,
        mut step: Step,
        error: ProtocolError,
    ) -> Result<bool, TuiError> {
        if stale_revision(&error) && !step.retried && !matches!(step.kind, StepKind::Empty { .. }) {
            match self.durable_session(step.source.id).await {
                Ok(source) => {
                    step.source = source;
                    step.retried = true;
                    return Ok(self.stage_directory(step).await);
                }
                Err(error) => {
                    if let Some(snapshot) = step.kind.snapshot() {
                        self.discard_snapshot(snapshot);
                    }
                    let message = self.said(&error).await;
                    self.directory_failed(&step.question, message).await;
                    return Ok(false);
                }
            }
        }
        if let StepKind::Fork { snapshot } = step.kind
            && error.code == ErrorCode::InvalidRequest
            && refusal(&error) == "nothing to clone yet"
        {
            step.kind = StepKind::Empty { snapshot };
            return Ok(self.stage_directory(step).await);
        }
        let mut message = refusal(&error);
        if let Some(snapshot) = step.kind.snapshot() {
            if step.definite(&error) {
                self.discard_snapshot(snapshot);
            } else {
                // A fork bound to the snapshot may exist: purge removes the
                // snapshot once nothing uses it.
                message = format!(
                    "{}. The fork may already exist; check the session list before forking again.",
                    message.trim_end_matches('.')
                );
            }
        }
        self.directory_failed(&step.question, message).await;
        Ok(false)
    }

    /// A snapshot captured for a fork or refresh the daemon definitely
    /// refused is bound to nothing. A failure leaves it for `quip env purge`.
    pub(super) fn discard_snapshot(&self, snapshot: EnvironmentId) {
        if let Ok(store) = EnvironmentStore::open(&self.paths.state) {
            let _ = store.discard(snapshot);
        }
    }

    /// The choice committed: show the chosen chat, then the upstream status in a
    /// chat. At startup upstream shows none.
    pub(super) async fn directory_done(
        &mut self,
        step: Step,
        result: CommandResult,
    ) -> Result<(), TuiError> {
        let question = step.question;
        let (id, notice) = match (step.kind, result) {
            (StepKind::Continue, CommandResult::EnvironmentBound { session, .. })
                if session.id == question.session_id =>
            {
                self.directory.checked = Some(session.id);
                (
                    session.id,
                    format!("Resumed session in {}", question.fallback),
                )
            }
            (StepKind::Fork { .. } | StepKind::Empty { .. }, CommandResult::Session(session)) => (
                session.id,
                format!(
                    "Forked into new session {} in {}",
                    session.id, question.fallback
                ),
            ),
            _ => {
                self.directory_failed(
                    &question,
                    "daemon receipt does not match the requested operation".into(),
                )
                .await;
                return Ok(());
            }
        };
        self.directory.notice = (!question.startup).then_some((id, notice));
        self.chat_flags.replaced(question.session_id, id);
        // The command line's prompt for the chat goes to the one that
        // replaced it.
        if let Some((owner, _)) = &mut self.deferred_prompt
            && *owner == question.session_id
        {
            *owner = id;
        }
        self.attach(id).await
    }

    /// Once a chat is shown, it asks again next time, and the upstream status for
    /// the choice that opened it follows.
    pub(super) async fn directory_shown(&mut self, session: &Session) {
        let id = session.id;
        if let Some((owner, cwd, live_run)) = self.directory.moved.take()
            && id == owner
            && session.cwd == cwd
            && session.effective_cwd() == cwd
        {
            let suffix = if live_run {
                " The current turn keeps its original directory."
            } else {
                ""
            };
            self.emit(Update::EnvironmentRefreshed(format!(
                "Moved chat to {cwd}.{suffix}"
            )))
            .await;
        }
        if self.directory.checked == Some(id) {
            self.directory.checked = None;
        }
        if let Some((_, notice)) = self
            .directory
            .notice
            .take_if(|(session_id, _)| *session_id == id)
        {
            self.emit(Update::StatusNotice(notice)).await;
        }
    }
}
