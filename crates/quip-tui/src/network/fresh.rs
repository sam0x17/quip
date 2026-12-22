//! Let a blank local launch discover its models, permissions and resources
//! against an in-memory chat. Only an explicit first action creates a saved
//! identity and captures the environment on disk.
use super::*;
use quip_runtime::chat_setup::PreparedSetup;

#[derive(Default)]
pub(super) struct State {
    pub(super) id: Option<SessionId>,
    /// After acceptance retry only the saved bind, never the draft.
    pub(super) accepted: Option<SessionId>,
    /// Delivered only after the matching durable chat is shown.
    pub(super) goal: Option<Box<GoalRequest>>,
    pub(super) shell: Option<shell::FirstShell>,
    pub(super) previous: Option<Box<Previous>>,
    pub(super) changes: Vec<ChatModelChange>,
}

// Keep the original binding through setup and any trust question.
// Discard it only after the replacement history can be shown.
pub(super) struct Previous {
    pub(super) id: SessionId,
    client: Option<Client>,
    opened: Option<(SessionId, CommandId)>,
    command: Option<String>,
}

impl State {
    pub(super) fn launch(mode: &LaunchMode, setup: &PreparedSetup, remote: bool) -> Self {
        let defer = !remote
            && setup.initial_id.is_none()
            && matches!(
                mode,
                LaunchMode::New {
                    ephemeral: false,
                    initial_prompt: None,
                    ..
                }
            );
        Self {
            id: defer.then(SessionId::new),
            ..Self::default()
        }
    }
}

// A moved preview applies the user's later model choices to its own socket.
async fn replay_models(
    id: SessionId,
    mut expected_revision: Revision,
    changes: &[ChatModelChange],
    client: &mut Client,
) -> Result<(), TuiError> {
    for change in changes {
        let update = ChatModelUpdate {
            session_id: id,
            expected_revision,
            change: change.clone(),
        };
        match exchange(client, ClientAction::SetChatModels(update)).await {
            Ok(ServerResult::ChatModels(state)) if state.session_id == id => {
                expected_revision = state.preferences.revision;
            }
            _ => {
                return Err(TuiError::Message(
                    "Could not carry over model settings. Review them before sending your draft."
                        .into(),
                ));
            }
        }
    }
    Ok(())
}

impl Worker {
    pub(super) fn retain_draft(
        &mut self,
        id: SessionId,
        client: Option<Client>,
        command: Option<String>,
    ) {
        self.fresh.previous = Some(Box::new(Previous {
            id,
            client,
            opened: self.opened,
            command,
        }));
    }

    pub(super) async fn finish_switch(
        &mut self,
        result: Result<(), TuiError>,
    ) -> Result<(), TuiError> {
        let Err(error) = result else { return Ok(()) };
        let Some(previous) = self.fresh.previous.take() else {
            return Err(error);
        };
        self.client = previous.client;
        self.private_scope = Some(previous.id);
        self.opened = previous.opened;
        self.pending_attach = None;
        self.directory.moved = None;
        self.fresh.id = Some(previous.id);
        self.error(error, previous.command).await;
        Ok(())
    }

    pub(super) fn blank_draft(&self, id: SessionId) -> bool {
        self.fresh.id == Some(id)
            && self.private_scope == Some(id)
            && !self.ephemeral_launch
            && self.anonymous.is_none()
            && self.run.is_none()
            && self.attached.as_ref().is_some_and(|session| {
                session.id == id
                    && session.parent_id.is_none()
                    && self.branch.as_ref().is_some_and(|branch| {
                        branch.session_id == id
                            && branch.id == session.active_branch
                            && branch.head.is_none()
                    })
            })
    }

    // Prepare the replacement on its own socket. A refused creation or
    // model change must leave the current draft and its opener intact.
    pub(super) async fn moved_preview(
        &self,
        cwd: &str,
        name: &str,
    ) -> Result<(Client, SessionId, CommandId), TuiError> {
        let id = SessionId::new();
        let action = EnvironmentStore::create_session_with(
            &self.paths.state,
            std::path::Path::new(cwd),
            true,
            SessionCreation {
                id: Some(id),
                tools: self.chat_flags.creation_tools(),
                name: name.into(),
            },
        )?;
        let ClientAction::OpenEphemeral { ref request, .. } = action else {
            unreachable!("expected a temporary chat")
        };
        let creation = request.id;
        let Command::CreateSession { branch_id, .. } = request.command else {
            unreachable!("expected a new session")
        };
        let mut client = connect(&self.paths).await?;
        match exchange(&mut client, action).await? {
            ServerResult::Command(receipt)
                if receipt.command_id == creation
                    && matches!(&receipt.result, CommandResult::Session(s) if s.id == id
                    && s.root_id == id && s.parent_id.is_none() && s.active_branch == branch_id
                    && s.environment.is_none() && s.cwd == cwd && s.effective_cwd()==cwd && s.name == name) =>
                {}
            _ => {
                return Err(TuiError::Message(
                    "Unexpected draft creation receipt.".into(),
                ));
            }
        }
        let setup = PreparedSetup {
            models: self.chat_flags.setup.models.clone(),
            ..Default::default()
        };
        tokio::time::timeout(
            Duration::from_secs(10),
            quip_runtime::chat_setup::apply_model_and_name(&mut client, id, &setup, false),
        )
        .await
        .map_err(|_| TuiError::Message("Model setup timed out.".into()))??;
        if !self.fresh.changes.is_empty() {
            let unexpected =
                || TuiError::Message("Could not confirm the draft model settings.".into());
            let expected_revision = match exchange(
                &mut client,
                ClientAction::GetChatModels { session_id: id },
            )
            .await?
            {
                ServerResult::ChatModels(state) if state.session_id == id => {
                    state.preferences.revision
                }
                _ => return Err(unexpected()),
            };
            replay_models(id, expected_revision, &self.fresh.changes, &mut client).await?;
        }
        Ok((client, id, creation))
    }

    pub(super) async fn refuse_first_turn(&mut self, target: SessionId, error: TuiError) {
        let message = match &error {
            TuiError::Runtime(RuntimeError::Remote(error)) if quip_runtime::refused_unread(error) => {
                "This daemon cannot save the first submission. Update Quip and run quip restart. Your draft is preserved.".into()
            }
            TuiError::Runtime(RuntimeError::Remote(error)) => refusal(error),
            _ => self.said(&error).await,
        };
        self.emit(Update::FirstTurnRefused { target, message })
            .await;
    }

    /// A first turn uses the draft for discovery and a separate durable
    /// connection for uploads. An interrupted handoff, failed template or
    /// lost upload receipt leaves the chat in memory.
    pub(super) async fn prepare_first_turn(
        &mut self,
        draft: SessionId,
        target: SessionId,
        revision: Option<Revision>,
    ) -> Result<Option<(Client, ClientAction, Option<CancellationToken>)>, TuiError> {
        let changed =
            || TuiError::Message("Chat settings changed. Review your draft before sending.".into());
        let session = self
            .attached
            .as_ref()
            .filter(|session| {
                draft != target
                    && self.blank_draft(draft)
                    && self.fresh.accepted.is_none()
                    && session.root_id == draft
                    && !session.archived
            })
            .cloned()
            .ok_or_else(changed)?;
        let (_, creation) = self
            .opened
            .filter(|(id, _)| *id == draft)
            .ok_or_else(changed)?;
        let preferences = self
            .chat_model_state
            .as_ref()
            .filter(|state| {
                state.session_id == draft
                    && revision.is_none_or(|expected| expected == state.preferences.revision)
            })
            .ok_or_else(changed)?
            .preferences
            .clone();
        let view = self.read_trust(draft).await?;
        if view.session_id != draft || !self.trust.ready_for_first_input(&view) {
            return Err(TuiError::Message(
                "Review project trust with /trust before sending your draft.".into(),
            ));
        }
        let trust = FirstTurnTrust::from(&view);
        let (reply, receive) = tokio::sync::oneshot::channel();
        self.emit(Update::ConfirmFirstTurn {
            target,
            trust: Box::new(trust.clone()),
            revision: preferences.revision,
            branch: session.active_branch,
            reply,
        })
        .await;
        let Ok(input) = receive.await else {
            return Ok(None);
        };
        enum Prepared {
            Prompt(Message),
            Goal(GoalUserCommand),
            Shell(UserShellRequest),
        }
        let mut shell_cancel = None;
        let (prepared, uploads) = match input {
            FirstInput::Prompt { prompt, literal } => {
                let prompt = self.editor_prompt(draft, prompt.text, prompt.attachments);
                let expanded = self
                    .expand_template(
                        draft,
                        session.active_branch,
                        &prompt,
                        PromptOrigin::Editor { literal },
                    )
                    .await?;
                let (message, uploads) = prompt.prepare_with_text(expanded.as_deref())?;
                (Prepared::Prompt(message), uploads)
            }
            FirstInput::Create(spec) => {
                (Prepared::Goal(GoalUserCommand::Create { spec }), Vec::new())
            }
            FirstInput::Queue(spec) => {
                (Prepared::Goal(GoalUserCommand::Queue { spec }), Vec::new())
            }
            FirstInput::Shell { request, cancel } => {
                if request.session_id != draft || request.branch_id != session.active_branch {
                    return Err(changed());
                }
                shell_cancel = Some(cancel);
                (Prepared::Shell(request), Vec::new())
            }
        };
        let mut client = connect(&self.paths).await?;
        for upload in uploads {
            upload.check(&exchange(&mut client, upload.action()).await?)?;
        }
        if self.updates.is_closed() {
            return Ok(None);
        }
        // Capture only once, after every preflight check and upload.
        let ClientAction::Execute(create) = EnvironmentStore::create_session_with(
            &self.paths.state,
            std::path::Path::new(session.effective_cwd()),
            false,
            SessionCreation {
                id: Some(target),
                tools: self.chat_flags.creation_tools(),
                name: session.name.clone(),
            },
        )?
        else {
            unreachable!("a durable creation uses a snapshot")
        };
        let Command::CreateSession { branch_id, .. } = create.command else {
            unreachable!("expected a new session")
        };
        let action = match prepared {
            Prepared::Prompt(message) => ClientAction::StartFirstTurn(Box::new(FirstTurnRequest {
                draft,
                creation,
                create: create.command,
                preferences,
                trust,
                turn: CommandRequest::new(Command::BeginTurn {
                    id: RunId::new(),
                    session_id: target,
                    branch_id,
                    expected_revision: 0,
                    user_node_id: NodeId::new(),
                    message,
                    from_queue: None,
                    supersede: None,
                }),
            })),
            Prepared::Goal(command) => ClientAction::StartFirstGoal(Box::new(FirstTurnRequest {
                draft,
                creation,
                create: create.command,
                preferences,
                trust,
                turn: GoalRequest {
                    id: CommandId::new(),
                    session_id: target,
                    command,
                },
            })),
            Prepared::Shell(mut request) => {
                request.session_id = target;
                request.branch_id = branch_id;
                ClientAction::StartFirstShell(Box::new(FirstTurnRequest {
                    draft,
                    creation,
                    create: create.command,
                    preferences,
                    trust,
                    turn: request,
                }))
            }
        };
        Ok(Some((client, action, shell_cancel)))
    }

    /// Once a request might have reached the journal, its exact receipt
    /// is the only safe way to transition away from the draft.
    pub(super) async fn finish_first_turn(
        &mut self,
        mut client: Option<Client>,
        mut action: ClientAction,
        mut uncertain: bool,
        shell_cancel: Option<CancellationToken>,
    ) -> Result<(), TuiError> {
        let create = match &action {
            ClientAction::StartFirstTurn(first) => &first.create,
            ClientAction::StartFirstGoal(first) => &first.create,
            ClientAction::StartFirstShell(first) | ClientAction::CancelFirstShell(first) => {
                &first.create
            }
            _ => unreachable!("a first submission retries its original request"),
        };
        let Command::CreateSession {
            id: target,
            environment: Some(snapshot),
            ..
        } = *create
        else {
            unreachable!("a first turn always has a captured environment")
        };
        let (client, result) = loop {
            if self.updates.is_closed() {
                if !uncertain {
                    self.discard_snapshot(snapshot);
                }
                return Ok(());
            }
            if shell_cancel
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
                && let ClientAction::StartFirstShell(first) = action
            {
                if !uncertain {
                    self.discard_snapshot(snapshot);
                    self.refuse_first_turn(
                        target,
                        TuiError::Message("Shell command cancelled.".into()),
                    )
                    .await;
                    return Ok(());
                }
                // A missing start reply is ambiguous. This operation can
                // cancel the original or fence it out, never launch it.
                action = ClientAction::CancelFirstShell(first);
            }
            let mut socket = match client.take() {
                Some(socket) => socket,
                None => match connect(&self.paths).await {
                    Ok(socket) => socket,
                    Err(error) => {
                        // A reconnect failure says nothing about the receipt.
                        self.pending = Some(Pending {
                            action,
                            after: After::FirstTurn {
                                uncertain,
                                shell_cancel,
                            },
                        });
                        return Err(error);
                    }
                },
            };
            if self.updates.is_closed() {
                if !uncertain {
                    self.discard_snapshot(snapshot);
                }
                return Ok(());
            }
            if let (ClientAction::StartFirstShell(_), Some(cancel)) = (&action, &shell_cancel) {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        // The exchange may have written part or all of the
                        // start. Its socket cannot carry another request.
                        uncertain = true;
                        continue;
                    }
                    result = exchange(&mut socket, action.clone()) => break (socket, result),
                }
            }
            let result = exchange(&mut socket, action.clone()).await;
            break (socket, result);
        };
        let matches_receipt = |reply: &ServerResult| match (&action, reply) {
            (ClientAction::StartFirstTurn(first), _) => {
                goals::matches_held_turn(&first.turn, reply)
            }
            (ClientAction::StartFirstGoal(first), ServerResult::GoalCommand(receipt)) => {
                first.turn.session_id == target && receipt.command_id == first.turn.id
            }
            (
                ClientAction::StartFirstShell(first) | ClientAction::CancelFirstShell(first),
                ServerResult::UserShell(Some(record)),
            ) => first.turn.session_id == target && record.request == first.turn,
            _ => false,
        };
        let status = match result {
            Ok(ServerResult::UserShell(None))
                if matches!(action, ClientAction::CancelFirstShell(_)) =>
            {
                self.discard_snapshot(snapshot);
                self.refuse_first_turn(
                    target,
                    TuiError::Message("Shell command cancelled.".into()),
                )
                .await;
                return Ok(());
            }
            Ok(reply) if matches_receipt(&reply) => {
                // The saved identity already has every launch setting and
                // the reviewed trust decision. Never reapply either on bind.
                self.fresh = State {
                    accepted: Some(target),
                    ..Default::default()
                };
                let (draft, reviewed) = match &action {
                    ClientAction::StartFirstTurn(first) => (first.draft, &first.trust),
                    ClientAction::StartFirstGoal(first) => (first.draft, &first.trust),
                    ClientAction::StartFirstShell(first)
                    | ClientAction::CancelFirstShell(first) => (first.draft, &first.trust),
                    _ => unreachable!("checked first submission"),
                };
                self.trust.saved_draft(draft, target, reviewed);
                match (action, reply) {
                    (ClientAction::StartFirstGoal(first), _) => {
                        self.fresh.goal = Some(Box::new(first.turn));
                    }
                    (
                        ClientAction::StartFirstShell(first),
                        ServerResult::UserShell(Some(record)),
                    ) => {
                        self.fresh.shell = Some(shell::FirstShell::accepted(
                            &self.paths,
                            client,
                            first,
                            record,
                            shell_cancel.expect("shell cancellation handle"),
                        ));
                    }
                    (ClientAction::CancelFirstShell(_), ServerResult::UserShell(Some(record))) => {
                        self.fresh.shell = Some(shell::FirstShell::settled(record));
                    }
                    _ => {}
                };
                self.client = None;
                self.private_scope = None;
                self.opened = None;
                self.answered().await;
                return self.attach(target).await;
            }
            Ok(_) => "Unexpected receipt. Checking the original submission…",
            Err(TuiError::Runtime(RuntimeError::Remote(error)))
                if !matches!(action, ClientAction::CancelFirstShell(_))
                    && (directory::definite(&error, uncertain)
                        || (!uncertain
                            && error.code == ErrorCode::Busy
                            && !transient_busy(&error))) =>
            {
                if !uncertain {
                    self.discard_snapshot(snapshot);
                }
                self.refuse_first_turn(target, error.into()).await;
                return Ok(());
            }
            Err(TuiError::Runtime(RuntimeError::Remote(error))) if transient_busy(&error) => {
                self.pending = Some(Pending {
                    action,
                    after: After::FirstTurn {
                        uncertain,
                        shell_cancel,
                    },
                });
                self.emit(Update::Status(
                    "Waiting for the daemon to accept the first submission…".into(),
                ))
                .await;
                return Ok(());
            }
            Err(TuiError::Runtime(RuntimeError::Remote(error)))
                if quip_runtime::refused_unread(&error) =>
            {
                "First submission receipt pending. Update Quip and run quip restart to check it."
            }
            Err(error) => {
                self.connection_failed(&error).await;
                "Checking the original submission with the daemon…"
            }
        };
        self.pending = Some(Pending {
            action,
            after: After::FirstTurn {
                uncertain: true,
                shell_cancel,
            },
        });
        self.emit(Update::Status(status.into())).await;
        Ok(())
    }
}
