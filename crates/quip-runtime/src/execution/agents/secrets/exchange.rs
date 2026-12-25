use super::*;
pub(super) mod native;
pub(super) mod pair;

const NATIVE_ENABLED: bool = cfg!(any(
    test,
    all(
        feature = "native-secrets",
        any(target_os = "linux", target_os = "macos")
    )
));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReviewRoot {
    pub(crate) session: SessionId,
    branch: BranchId,
    revision: Revision,
    environment: Revision,
}

impl ReviewRoot {
    pub(crate) fn new(session: &Session) -> Option<Self> {
        (!session.archived && session.parent_id.is_none() && session.root_id == session.id)
            .then_some(Self {
                session: session.id,
                branch: session.active_branch,
                revision: session.metadata_revision,
                environment: session.environment_revision(),
            })
    }

    pub(crate) fn accepts(self, request: &Exchange) -> bool {
        match request {
            Exchange::Register { root, branch, .. } | Exchange::Attach { root, branch, .. } => {
                !root.0.is_nil()
                    && !branch.0.is_nil()
                    && *root == self.session
                    && *branch == self.branch
            }
            // The connection validates all attachment and correlation IDs.
            _ => true,
        }
    }
}

#[derive(Default)]
pub(crate) struct SecretConnection {
    peer: Option<pair::Peer>,
    primary: Option<pair::Primary>,
    attachment: Option<Attachment>,
}

struct Attachment {
    coordination: Arc<Coordination>,
    daemon: CommandId,
    owner: Owner,
    attempted: bool,
    native: bool,
    ticket: Option<Arc<native::Ticket>>,
}

/// A single fresh turn may use the socket that actually requested review.
/// This value is neither serialized with the command nor cloned on replay.
pub(crate) struct ReviewStart {
    coordination: std::sync::Weak<Coordination>,
    owner: Owner,
    command: CommandId,
    run: RunId,
    pub(super) prompt: NodeId,
    phase: StartPhase,
}

// There is no ticket-less start in an installed build. Promotion consumes
// the staged ticket in the journal job and pins the resulting run lease.
enum StartPhase {
    #[cfg(test)]
    Fixture,
    Staged(Arc<native::Ticket>),
    Promoted(RunLease),
}

impl ReviewStart {
    #[cfg(test)]
    pub(super) fn fixture(owner: Owner, run: RunId) -> Self {
        Self {
            coordination: std::sync::Weak::new(),
            owner,
            run,
            prompt: NodeId(run.0),
            command: CommandId::new(),
            phase: StartPhase::Fixture,
        }
    }

    pub(in crate::execution) fn replayed() -> ProtocolError {
        // The ordinary prompt is durable, but this socket did not start
        // the executor. Never restore the draft or repeat the command.
        ProtocolError::new(
            ErrorCode::Internal,
            "Turn already recorded without a fresh review start.",
        )
    }

    pub(in crate::execution) fn accepts(&self, request: &CommandRequest) -> bool {
        let staged = match &self.phase {
            #[cfg(test)]
            StartPhase::Fixture => true,
            StartPhase::Staged(ticket) => ticket.accepts(request),
            StartPhase::Promoted(_) => false,
        };
        staged
            && request.id == self.command
            && matches!(&request.command, Command::BeginTurn {
                id, session_id, branch_id, user_node_id, message, from_queue: None, supersede: None, ..
            } if *id == self.run && *user_node_id == self.prompt && *session_id == self.owner.root
                && *branch_id == self.owner.branch && message.role == Role::User)
    }

    pub(in crate::execution) fn ready(&self, store: &Store) -> bool {
        let owner = self.owner;
        owner.current(store)
            && match &self.phase {
                StartPhase::Staged(ticket) => ticket.current(store, owner),
                StartPhase::Promoted(_) => false,
                #[cfg(test)]
                StartPhase::Fixture => self.coordination.upgrade().is_some_and(|coordination| {
                    coordination
                        .reviews
                        .lock()
                        .is_some_and(|mut state| state.terminal(owner).is_some())
                }),
            }
            && matches!(store.active_goal(owner.root), Ok(None))
            && matches!(store.active_run(owner.root), Ok(None))
            && store
                .queued_inputs(owner.root, owner.branch)
                .is_ok_and(|rows| rows.is_empty())
    }

    fn matches_run(&self, run: &Run) -> bool {
        self.run == run.id
            && self.owner.root == run.session_id
            && self.owner.branch == run.branch_id
            && run.epoch == 1
            && run.state == RunState::Running
            && !run.pause_requested
    }

    /// In the journal job that just committed BeginTurn, before launching
    /// an executor or acknowledging the turn. Never activate a replay.
    pub(in crate::execution) fn activate(
        &mut self,
        store: &mut Store,
        run: &Run,
        now: impl FnOnce() -> Instant,
    ) -> std::result::Result<(), ProtocolError> {
        let ticket = match &self.phase {
            #[cfg(test)]
            StartPhase::Fixture => return Ok(()),
            StartPhase::Staged(ticket) => ticket,
            StartPhase::Promoted(_) => return Err(Self::replayed()),
        };
        if !self.matches_run(run) {
            ticket.retire(self.owner);
            return Err(protocol(
                ErrorCode::Internal,
                "Your prompt was saved, but Quip could not confirm the new turn. Check the chat before sending again.",
            ));
        }
        if ticket.promote(store, self.owner, now).is_some() {
            self.phase = StartPhase::Promoted(run.lease());
            return Ok(());
        }
        ticket.retire(self.owner);
        // The public prompt has a receipt already. A rejected grant must
        // neither leave a running lease nor invite a duplicate submission.
        let cancellation = CommandRequest::new(Command::SetRunState {
            lease: run.lease(),
            state: RunState::Cancelled,
            reason: Some("Private access was unavailable before the model started.".into()),
        });
        let message = match store.execute(&cancellation, crate::now_ms()) {
            Ok(_) => {
                "Your prompt was saved. Private access was lost and the turn was cancelled before the model started. Check the chat before sending again."
            }
            Err(_) => {
                "Your prompt was saved. The model did not start and Quip could not confirm cancellation. Check the chat before sending again."
            }
        };
        Err(protocol(ErrorCode::Internal, message))
    }

    pub(super) fn applied(
        self,
        run: &Run,
        coordination: &Arc<Coordination>,
    ) -> Option<(Owner, bool)> {
        if !self.matches_run(run) {
            return None;
        }
        match self.phase {
            #[cfg(test)]
            StartPhase::Fixture => Some((self.owner, false)),
            StartPhase::Promoted(lease)
                if lease == run.lease()
                    && self.coordination.ptr_eq(&Arc::downgrade(coordination)) =>
            {
                Some((self.owner, true))
            }
            _ => None,
        }
    }
}

impl Attachment {
    fn live(&self) -> bool {
        self.coordination
            .reviews
            .lock()
            .is_some_and(|mut state| state.terminal(self.owner).is_some())
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        self.coordination.reviews.retire(self.owner);
    }
}

impl SecretConnection {
    /// Polling, inspection and unrelated sockets cannot supply a start.
    /// Consume even a refused or replayed start on this attachment.
    #[cfg(test)]
    pub(crate) fn take_start(
        &mut self,
        daemon: Option<CommandId>,
        bound: Option<ReviewRoot>,
        action: &ClientAction,
    ) -> Option<Box<ReviewStart>> {
        let binding = self.attachment.as_mut()?;
        let ClientAction::StartTurn(request) = action else {
            // Before the first submission this dedicated socket only
            // exchanges review frames. Other uses retire its opt-in.
            if !matches!(action, ClientAction::SecretReview(_)) {
                binding.attempted = true;
            }
            return None;
        };
        if std::mem::replace(&mut binding.attempted, true)
            || Some(binding.daemon) != daemon
            || !binding.owner.matches(bound?)
        {
            return None;
        }
        let Command::BeginTurn {
            id, user_node_id, ..
        } = request.command
        else {
            return None;
        };
        // Preserve the intent even if the primary just left. Returning None
        // would dispatch an ordinary turn. ready() rejects it in the journal.
        let start = ReviewStart {
            coordination: Arc::downgrade(&binding.coordination),
            owner: binding.owner,
            command: request.id,
            run: id,
            prompt: user_node_id,
            phase: StartPhase::Fixture,
        };
        start.accepts(request).then(|| Box::new(start))
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// Activate filtering only. Neither permission to use the value nor
    /// an assignment can be obtained by knowing its public reference.
    #[cfg(test)]
    pub(crate) async fn protect(
        &self,
        attachment: CommandId,
        reference: quip_types::secret_use::Reference,
        value: quip_secrets::active::ProtectedBytes,
    ) -> Option<()> {
        let binding = self.attachment.as_ref()?;
        let owner = binding.owner;
        if attachment != owner.attachment {
            return None;
        }
        let coordination = binding.coordination.clone();
        let journal = coordination.journal.clone();
        journal
            .call(move |store| {
                if !owner.current(store) || coordination.review_policy().is_none() {
                    return Ok(None);
                }
                Ok(coordination.reviews.lock().and_then(|mut state| {
                    let terminal = state.terminal(owner)?;
                    if !terminal.native.remember(&reference) {
                        return None;
                    }
                    terminal.vault.insert(reference, value).ok()
                }))
            })
            .await
            .ok()?
    }

    /// A body is retained only for this prompt. No grant exists before
    /// the separate, correlated commit from the same attached connection.
    pub(crate) async fn stage_answer(
        &self,
        ask: quip_types::secret_use::NativeAsk,
        value: quip_secrets::active::ProtectedBytes,
    ) -> Option<()> {
        #[cfg(not(any(test, feature = "native-secrets")))]
        {
            let _ = (ask, value);
            None
        }
        #[cfg(any(test, feature = "native-secrets"))]
        {
            let binding = self.attachment.as_ref()?;
            let owner = binding.owner;
            if !binding.native
                || binding.ticket.is_some()
                || !ask.valid()
                || ask.attachment != owner.attachment
            {
                return None;
            }
            let coordination = binding.coordination.clone();
            let journal = coordination.journal.clone();
            journal
                .call(move |store| Ok(coordination.stage_answer(store, owner, ask, value)))
                .await
                .ok()?
        }
    }

    pub(crate) async fn exchange(
        &mut self,
        views: &MailViews,
        daemon: CommandId,
        bound: ReviewRoot,
        message: Exchange,
    ) -> Option<Reply> {
        let session = bound.session;
        let coordination = views.0.clone();
        let journal = coordination.journal.clone();
        if matches!(message, Exchange::Register { .. } | Exchange::Attach { .. }) {
            let reply = if !NATIVE_ENABLED || daemon.0.is_nil() || !bound.accepts(&message) {
                None
            } else {
                match message {
                    Exchange::Register { revision, .. } => {
                        self.register(coordination, daemon, bound, revision).await
                    }
                    Exchange::Attach { registration, .. } if !registration.0.is_nil() => {
                        self.attach(coordination, daemon, bound, registration).await
                    }
                    _ => None,
                }
            };
            if reply.is_none() {
                self.reset();
            }
            return reply;
        }
        let binding = self.attachment.as_ref()?;
        let owner = binding.owner;
        if binding.daemon != daemon
            || session != owner.root
            || !owner.matches(bound)
            || !Arc::ptr_eq(&binding.coordination, &coordination)
        {
            self.reset();
            return None;
        }
        let native = NATIVE_ENABLED && binding.native && binding.ticket.is_none();
        let attachment = match message {
            Exchange::StageNative { batch } => return self.stage(batch).await,
            Exchange::SubmitNative { .. } | Exchange::Register { .. } | Exchange::Attach { .. } => {
                return None;
            }
            Exchange::InspectUse { attachment } | Exchange::InspectAsk { attachment } if native => {
                attachment
            }
            Exchange::ApproveUse { ref review } | Exchange::DeclineUse { ref review }
                if native && review.valid() =>
            {
                review.attachment
            }
            Exchange::ApproveUse { .. }
            | Exchange::DeclineUse { .. }
            | Exchange::InspectUse { .. } => return None,
            Exchange::AnswerAsk { ask, .. }
            | Exchange::DeclineAsk { ask }
            | Exchange::CommitAsk { ask }
                if native && ask.valid() =>
            {
                ask.attachment
            }
            Exchange::InspectAsk { .. }
            | Exchange::AnswerAsk { .. }
            | Exchange::DeclineAsk { .. }
            | Exchange::CommitAsk { .. } => return None,
            Exchange::Protect { attachment, .. }
            | Exchange::Publish { attachment, .. }
            | Exchange::Poll { attachment, .. }
            | Exchange::Check { attachment, .. }
            | Exchange::Claim { attachment, .. }
            | Exchange::Decline { attachment, .. }
            | Exchange::Finish { attachment, .. } => {
                if !cfg!(test) {
                    return None;
                }
                attachment
            }
            Exchange::Detach { attachment } => attachment,
        };
        if attachment != owner.attachment {
            return None;
        }
        if matches!(message, Exchange::Detach { .. }) {
            self.reset();
            return Some(Reply::Recorded);
        }
        match journal
            .call(move |store| {
                Ok(if owner.current(store) {
                    if let Exchange::Protect {
                        attachment,
                        reference,
                        length,
                    } = message
                    {
                        return Ok(Some(
                            (cfg!(test)
                                && (1..=quip_secrets::active::MAX_BYTES)
                                    .contains(&(length as usize))
                                && coordination.review_policy().is_some()
                                && coordination
                                    .reviews
                                    .lock()
                                    .is_some_and(|mut state| state.terminal(owner).is_some()))
                            .then_some(Reply::Receive {
                                attachment,
                                reference,
                                length,
                            }),
                        ));
                    }
                    Some(coordination.respond(store, owner, message))
                } else {
                    None
                })
            })
            .await
        {
            Ok(Some(reply)) => reply,
            _ => {
                self.reset();
                None
            }
        }
    }
}

impl Owner {
    fn matches(self, bound: ReviewRoot) -> bool {
        self.root == bound.session
            && self.branch == bound.branch
            && self.metadata == bound.revision
            && self.environment == bound.environment
    }
}
