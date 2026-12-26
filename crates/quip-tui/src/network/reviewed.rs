//! A reviewed start goes directly to the opted-in terminal, outside the
//! worker's retry queue. Its ordinary prompt is the only data sent here.
use super::*;
#[cfg(test)]
use crate::terminal::input::{TurnSender, TurnStart};
#[cfg(feature = "review-installed")]
use quip_runtime::service::InstalledDaemon;
use quip_types::secret_use::{Exchange, NativeUse, Reply};
use std::sync::{Arc, Weak};
use tokio::{
    sync::oneshot,
    time::{self, timeout},
};

const VERIFY_TIME: Duration = Duration::from_secs(3);

enum Evidence {
    #[cfg(feature = "review-installed")]
    Installed(Box<InstalledDaemon>),
    #[cfg(test)]
    Fixture,
}

struct Daemon {
    paths: RuntimePaths,
    identity: DaemonIdentity,
    generation: u64,
    evidence: Evidence,
}

impl Daemon {
    fn accepts(&self, status: &LifecycleStatus) -> bool {
        status.admission_open
            && self.identity == status.identity
            && self.generation == status.generation
    }

    async fn recheck(&self, pid: u32, status: &LifecycleStatus) -> bool {
        if pid != self.identity.pid || !self.accepts(status) {
            return false;
        }
        match &self.evidence {
            #[cfg(feature = "review-installed")]
            Evidence::Installed(original) => {
                original.recheck(&self.paths, pid, status).await.is_ok()
            }
            #[cfg(test)]
            Evidence::Fixture => status.identity.service_id.is_none(),
        }
    }
}

/// The receipt belongs to this exchange only. Between a receive reply
/// and its binary body (or stage and submit), no frames can be inserted.
/// Recheck the installation using the immediately preceding inspection.
/// The runtime checks this socket's kernel peer again after the callback.
pub(crate) struct Inspection<'a> {
    binding: &'a ReviewBinding,
    pid: u32,
    status: Box<LifecycleStatus>,
}

impl Inspection<'_> {
    pub(crate) async fn confirm(&self) -> bool {
        let lost = &self.binding.cancelled;
        let revoke = lost.clone().drop_guard();
        let valid = tokio::select! {
            biased;
            () = lost.cancelled() => false,
            valid = timeout(VERIFY_TIME, self.binding.original.daemon.recheck(self.pid, &self.status)) => {
                matches!(valid, Ok(true)) && !lost.is_cancelled()
            }
        };
        if valid {
            let _ = revoke.disarm();
        }
        valid
    }
}

// Only the terminal retains this capture. Even if another registration
// repeats every public ID, it cannot answer for this local witness.
struct Original {
    daemon: Box<Daemon>,
    witness: CommandId,
    branch: Branch,
    registration: CommandId,
    metadata: Revision,
    environment: Revision,
    cancelled: CancellationToken,
}

/// One snapshot of the original chat socket. A later connection cannot
/// supply or refresh this witness, even when the session has not changed.
pub(crate) struct ReviewBinding {
    original: Arc<Original>,
    pub(crate) identity: DaemonIdentity,
    pub(crate) branch: Branch,
    pub(crate) registration: CommandId,
    pub(crate) metadata: Revision,
    pub(crate) environment: Revision,
    pub(crate) cancelled: CancellationToken,
}

impl ReviewBinding {
    fn from_original(original: Arc<Original>) -> Self {
        Self {
            identity: original.daemon.identity.clone(),
            branch: original.branch.clone(),
            registration: original.registration,
            metadata: original.metadata,
            environment: original.environment,
            cancelled: original.cancelled.clone(),
            original,
        }
    }

    async fn inspect(
        client: &mut Client,
        paths: &RuntimePaths,
    ) -> Option<(u32, Box<LifecycleStatus>)> {
        let pid = client.local_review_peer()?;
        let ServerResult::Lifecycle(status) = client
            .request(ClientAction::Lifecycle(LifecycleCommand::Inspect))
            .await
            .ok()?
        else {
            return None;
        };
        let identity = &status.identity;
        (status.admission_open
            && !paths.is_remote()
            && identity.pid == pid
            && client.local_review_peer()? == pid
            && !identity.instance_id.0.is_nil()
            && identity.state_dir == paths.state.canonicalize().ok()?
            && identity.config_dir == paths.config.canonicalize().ok()?)
        .then(|| (pid, Box::new(status)))
    }

    pub(crate) fn matches_paths(&self, paths: &RuntimePaths) -> bool {
        !paths.is_remote()
            && self.original.daemon.paths.state == paths.state
            && self.original.daemon.paths.config == paths.config
    }

    pub(crate) fn current(&self, socket: &Client) -> bool {
        !self.cancelled.is_cancelled()
            && self.identity == self.original.daemon.identity
            && socket.local_review_peer() == Some(self.original.daemon.identity.pid)
    }

    /// One probe at a transfer boundary, never on the idle poll path.
    pub(crate) async fn checkpoint(&self, socket: &mut Client) -> Option<Inspection<'_>> {
        if !self.current(socket) {
            return None;
        }
        let revoke = self.cancelled.clone().drop_guard();
        let (pid, status) = tokio::select! {
            biased;
            () = self.cancelled.cancelled() => return None,
            result = timeout(VERIFY_TIME, Self::inspect(socket, &self.original.daemon.paths)) => result.ok()??,
        };
        let check = Inspection {
            binding: self,
            pid,
            status,
        };
        if !check.confirm().await || !self.current(socket) {
            return None;
        }
        let _ = revoke.disarm();
        Some(check)
    }

    pub(crate) async fn capture(
        client: &mut Client,
        paths: &RuntimePaths,
        session: &Session,
    ) -> Option<Self> {
        #[cfg(feature = "review-installed")]
        {
            Self::capture_with(client, paths, session, async |paths, pid, status| {
                let proof = InstalledDaemon::verify(paths, pid, status).await.ok()?;
                Some(Evidence::Installed(Box::new(proof)))
            })
            .await
        }

        #[cfg(all(test, not(feature = "review-installed")))]
        Self::capture_fixture(client, paths, session).await
    }

    #[cfg(test)]
    pub(super) async fn capture_fixture(
        client: &mut Client,
        paths: &RuntimePaths,
        session: &Session,
    ) -> Option<Self> {
        Self::capture_with(client, paths, session, async |_, _, status| {
            status
                .identity
                .service_id
                .is_none()
                .then_some(Evidence::Fixture)
        })
        .await
    }

    async fn capture_with(
        client: &mut Client,
        paths: &RuntimePaths,
        session: &Session,
        verify: impl AsyncFnOnce(&RuntimePaths, u32, &LifecycleStatus) -> Option<Evidence>,
    ) -> Option<Self> {
        if session.archived
            || session.parent_id.is_some()
            || session.root_id != session.id
            || paths.is_remote()
        {
            return None;
        }
        let (daemon, branch, registration) = timeout(VERIFY_TIME, async {
            let (pid, status) = Self::inspect(client, paths).await?;
            let paths = RuntimePaths {
                launch: Default::default(),
                ..paths.clone()
            };
            let evidence = verify(&paths, pid, &status).await?;
            if client.local_review_peer()? != pid {
                return None;
            }
            let original = Box::new(Daemon {
                paths,
                identity: status.identity,
                generation: status.generation,
                evidence,
            });
            let ServerResult::Branch(branch) = client
                .request(ClientAction::GetBranch {
                    branch_id: session.active_branch,
                })
                .await
                .ok()?
            else {
                return None;
            };
            if branch.id != session.active_branch
                || branch.session_id != session.id
                || client.local_review_peer()? != pid
            {
                return None;
            }
            // Register once on the original socket. The worker must never
            // queue or replay this exchange on a replacement connection.
            let register = Exchange::Register {
                root: session.id,
                branch: branch.id,
                revision: branch.context_revision,
            };
            let ServerResult::SecretReview(reply) = client
                .request(ClientAction::SecretReview(Box::new(register)))
                .await
                .ok()?
            else {
                return None;
            };
            let Reply::Registered {
                daemon,
                registration,
            } = *reply
            else {
                return None;
            };
            if daemon != original.identity.instance_id
                || registration.0.is_nil()
                || client.local_review_peer()? != pid
            {
                return None;
            }
            let (peer, latest) = Self::inspect(client, &original.paths).await?;
            (original.recheck(peer, &latest).await && client.local_review_peer()? == pid)
                .then_some((original, branch, registration))
        })
        .await
        .ok()??;
        let cancelled = CancellationToken::new();
        client.hold_review_binding(cancelled.clone().drop_guard());
        Some(Self::from_original(Arc::new(Original {
            daemon,
            witness: CommandId::new(),
            branch,
            registration,
            metadata: session.metadata_revision,
            environment: session.environment_revision(),
            cancelled,
        })))
    }
}

/// The worker forgets this pin on any attachment change. The separate
/// guard held by Client expires on rebind or interrupted I/O.
pub(super) struct Primary {
    original: Weak<Original>,
    _lifetime: tokio_util::sync::DropGuard,
}

impl Primary {
    pub(super) fn new(binding: &ReviewBinding) -> Self {
        Self {
            original: Arc::downgrade(&binding.original),
            _lifetime: binding.original.cancelled.clone().drop_guard(),
        }
    }
}

/// The local witness identifies a capture without forwarding the
/// registration used to attach the dedicated socket. The private reply
/// acknowledges just this probe, with no session or error text.
pub(crate) struct PrimaryCheck {
    ask: Option<ActiveAsk>,
    witness: CommandId,
    expected: Branch,
    deadline: time::Instant,
    reply: oneshot::Sender<()>,
    hold: Option<ReceiptWait>,
}

struct ActiveAsk {
    lease: RunLease,
    invocation: ToolInvocationId,
    review: Option<Box<NativeUse>>,
}

impl ActiveAsk {
    fn running(&self, run: &Run, branch: &Branch) -> bool {
        run.lease() == self.lease
            && self.lease.epoch == 1
            && run.state == RunState::Running
            && run.session_id == branch.session_id
            && run.branch_id == branch.id
            && !run.pause_requested
            && run.final_response.is_none()
    }

    async fn check(&self, socket: &mut Client, branch: &Branch) -> bool {
        let Ok(ServerResult::ActiveRun(Some(run))) = socket
            .request(ClientAction::GetActiveRun {
                session_id: branch.session_id,
            })
            .await
        else {
            return false;
        };
        if !self.running(&run, branch) {
            return false;
        }
        // The user is attached to the root even when the child requested
        // the command. Re-read both sides on this exact primary each time.
        if let Some(review) = &self.review
            && (!review.valid()
                || review.parent().session != branch.session_id
                || review.parent().branch != branch.id
                || review.parent().lease != self.lease
                || review.invocation != self.invocation
                || !live_child(socket, review.child()).await)
        {
            return false;
        }
        let Ok(ServerResult::Tool(tool)) = socket
            .request(ClientAction::GetTool {
                tool_id: self.invocation,
            })
            .await
        else {
            return false;
        };
        tool.id == self.invocation
            && tool.state == ToolState::Started
            && tool.process.is_none()
            && tool.result_node_id.is_none()
            && tool.outcome.is_none()
            && match &self.review {
                None => {
                    tool.run_id == self.lease.run_id
                        && tool.session_id == branch.session_id
                        && tool.name == secret_use::ASK
                        && tool
                            .arguments
                            .as_object()
                            .is_some_and(|args| args.is_empty())
                }
                Some(review) => {
                    tool.run_id == review.selection.recipient.lease.run_id
                        && tool.session_id == review.selection.recipient.session
                        && tool.name == secret_use::RUN
                        && tool.arguments
                            == secret_use::Call::Run(review.operation.clone()).arguments()
                }
            }
    }
}

async fn live_child(socket: &mut Client, actor: secret_use::Actor) -> bool {
    use quip_types::{AgentPermissions, AgentState, AgentWorkspace};
    let Ok(ServerResult::Agent(agent)) = socket
        .request(ClientAction::GetAgent {
            agent_id: actor.session,
        })
        .await
    else {
        return false;
    };
    if agent.id != actor.session
        || agent.branch_id != actor.branch
        || agent.root_id != actor.root
        || agent.parent_id != actor.root
        || agent.depth != 1
        || agent.assignment_event != actor.assignment
        || agent.state != AgentState::Running
        || agent.permissions != AgentPermissions::FULL
        || agent.parent_goal.is_some()
        || !matches!(
            agent.workspace,
            AgentWorkspace::Shared | AgentWorkspace::Worktree { .. }
        )
    {
        return false;
    }
    matches!(socket.request(ClientAction::GetActiveRun { session_id: actor.session }).await,
        Ok(ServerResult::ActiveRun(Some(run)))
            if run.session_id == actor.session && run.branch_id == actor.branch
                && run.lease() == actor.lease && run.state == RunState::Running
                && !run.pause_requested && run.final_response.is_none())
}

impl ReviewBinding {
    pub(crate) async fn verify_ask(
        &self,
        sender: &mpsc::Sender<Action>,
        branch: &Branch,
        lease: RunLease,
        invocation: ToolInvocationId,
        review: Option<&NativeUse>,
    ) -> bool {
        probe_primary(
            sender,
            self,
            branch,
            Some(ActiveAsk {
                lease,
                invocation,
                review: review.map(|item| Box::new(item.clone())),
            }),
            None,
        )
        .await
    }

    pub(crate) async fn hold_ask(
        &self,
        sender: &mpsc::Sender<Action>,
        branch: &Branch,
        lease: RunLease,
        invocation: ToolInvocationId,
        review: Option<&NativeUse>,
    ) -> Option<PrimaryHold> {
        hold_for(
            sender,
            self,
            branch,
            Some(ActiveAsk {
                lease,
                invocation,
                review: review.map(|item| Box::new(item.clone())),
            }),
        )
        .await
    }
}

// Only the final check, after the fresh decision, may keep the worker
// between actions. No refresh can publish this turn ahead of its receipt.
struct ReceiptWait {
    deadline: time::Instant,
    released: oneshot::Receiver<()>,
}

pub(crate) struct PrimaryHold {
    deadline: time::Instant,
    release: oneshot::Sender<()>,
    revoke: tokio_util::sync::DropGuard,
}

impl PrimaryHold {
    pub(crate) fn finish(self) -> bool {
        if time::Instant::now() >= self.deadline || self.release.send(()).is_err() {
            return false;
        }
        let _ = self.revoke.disarm();
        true
    }
}

pub(crate) async fn hold_primary(
    sender: &mpsc::Sender<Action>,
    binding: &ReviewBinding,
    expected: &Branch,
) -> Option<PrimaryHold> {
    hold_for(sender, binding, expected, None).await
}

async fn hold_for(
    sender: &mpsc::Sender<Action>,
    binding: &ReviewBinding,
    expected: &Branch,
    ask: Option<ActiveAsk>,
) -> Option<PrimaryHold> {
    // Bound the entire hold, including time in the action queue. The
    // daemon's staged ticket also lasts at most ten seconds.
    let deadline = time::Instant::now() + Duration::from_secs(10);
    let (release, released) = oneshot::channel();
    let wait = ReceiptWait { deadline, released };
    probe_primary(sender, binding, expected, ask, Some(wait))
        .await
        .then(|| PrimaryHold {
            deadline,
            release,
            revoke: binding.original.cancelled.clone().drop_guard(),
        })
}

pub(crate) async fn verify_primary(
    sender: &mpsc::Sender<Action>,
    binding: &ReviewBinding,
    expected: &Branch,
) -> bool {
    probe_primary(sender, binding, expected, None, None).await
}

async fn probe_primary(
    sender: &mpsc::Sender<Action>,
    binding: &ReviewBinding,
    expected: &Branch,
    ask: Option<ActiveAsk>,
    hold: Option<ReceiptWait>,
) -> bool {
    let original = &binding.original;
    let revoke = original.cancelled.clone().drop_guard();
    if binding.cancelled.is_cancelled()
        || original.cancelled.is_cancelled()
        || binding.identity != original.daemon.identity
        || binding.registration != original.registration
        || binding.metadata != original.metadata
        || binding.environment != original.environment
        || binding.branch != original.branch
        || expected.session_id != original.branch.session_id
        || expected.id != original.branch.id
        || (expected != &original.branch
            && expected.context_revision <= original.branch.context_revision)
    {
        return false;
    }

    let deadline = time::Instant::now() + VERIFY_TIME;
    let (reply, receipt) = oneshot::channel();
    let check = PrimaryCheck {
        ask,
        witness: original.witness,
        expected: expected.clone(),
        deadline,
        reply,
        hold,
    };
    if sender
        .try_send(Action::VerifyPrimary(Box::new(check)))
        .is_err()
    {
        return false;
    }
    let valid = tokio::select! {
        biased;
        () = original.cancelled.cancelled() => false,
        () = sender.closed() => false,
        () = time::sleep_until(deadline) => false,
        result = receipt => result.is_ok()
            && time::Instant::now() < deadline
            && !sender.is_closed()
            && !binding.cancelled.is_cancelled()
            && !original.cancelled.is_cancelled(),
    };
    if valid {
        let _ = revoke.disarm();
    }
    valid
}

impl ReviewBinding {
    // Never use Worker::ask here. A replacement connection, even to
    // the same process, cannot validate the original registration.
    async fn read_session(&self, socket: &mut Client, expected: &Branch) -> bool {
        if !self.current(socket) {
            return false;
        }
        let Ok(ServerResult::Session(chat)) = socket
            .request(ClientAction::GetSession {
                session_id: expected.session_id,
            })
            .await
        else {
            return false;
        };
        chat.id == expected.session_id
            && chat.active_branch == expected.id
            && chat.root_id == chat.id
            && !chat.archived
            && chat.parent_id.is_none()
            && chat.metadata_revision == self.metadata
            && chat.environment_revision() == self.environment
            && self.current(socket)
    }

    async fn read_primary(
        &self,
        socket: &mut Client,
        expected: &Branch,
        ask: Option<ActiveAsk>,
    ) -> bool {
        if self.checkpoint(socket).await.is_none() || !self.read_session(socket, expected).await {
            return false;
        }
        let Ok(ServerResult::Branch(branch)) = socket
            .request(ClientAction::GetBranch {
                branch_id: expected.id,
            })
            .await
        else {
            return false;
        };
        if let Some(ask) = ask
            && !ask.check(socket, expected).await
        {
            return false;
        }
        &branch == expected && self.checkpoint(socket).await.is_some()
    }

    // Keep checking the original socket and destination at the normal
    // poll interval. Finish any in-flight read even on release. Aborting a
    // framed read would lose the primary. Leave all worker caches untouched
    // so the next refresh reports the latest state in the usual order.
    async fn wait_for_receipt(
        &self,
        socket: &mut Client,
        expected: &Branch,
        mut hold: ReceiptWait,
    ) -> bool {
        loop {
            tokio::select! {
                biased;
                done = &mut hold.released => return done.is_ok() && self.current(socket),
                () = time::sleep(Duration::from_millis(250)) => {
                    if !matches!(timeout(REQUEST_TIMEOUT, self.read_session(socket, expected)).await, Ok(true)) {
                        return false;
                    }
                }
            }
        }
    }
}

impl Worker {
    pub(super) async fn check_primary(&mut self, check: PrimaryCheck) {
        let PrimaryCheck {
            ask,
            witness,
            expected,
            deadline,
            mut reply,
            hold,
        } = check;
        let Some(original) = self
            .review_lifetime
            .as_ref()
            .and_then(|pin| pin.original.upgrade())
        else {
            return;
        };
        let Some(session) = &self.attached else {
            return;
        };
        if original.witness != witness
            || original.registration.0.is_nil()
            || original.cancelled.is_cancelled()
            || reply.is_closed()
            || self.updates.is_closed()
            || time::Instant::now() >= deadline
            || self.command_pending()
            || !self.review_destination_for(session, &expected, ask.as_ref())
            || session.metadata_revision != original.metadata
            || session.environment_revision() != original.environment
        {
            return;
        }
        let binding = ReviewBinding::from_original(original);
        if !binding.matches_paths(&self.paths) {
            return;
        }
        let Some(socket) = self.client.as_mut() else {
            return;
        };
        let valid = tokio::select! {
            biased;
            () = binding.cancelled.cancelled() => false,
            () = reply.closed() => false,
            () = self.updates.closed() => false,
            () = time::sleep_until(deadline) => false,
            valid = binding.read_primary(socket, &expected, ask) => valid,
        };
        if socket.needs_reconnect() {
            self.client = None;
            return;
        }
        if !valid
            || time::Instant::now() >= deadline
            || self.updates.is_closed()
            || !binding.current(socket)
            || reply.send(()).is_err()
        {
            return;
        }
        let Some(hold) = hold else { return };
        let revoke = binding.cancelled.clone().drop_guard();
        let finished = tokio::select! {
            biased;
            () = binding.cancelled.cancelled() => false,
            () = self.updates.closed() => false,
            () = time::sleep_until(hold.deadline) => false,
            done = binding.wait_for_receipt(socket, &expected, hold) => done,
        };
        if finished {
            let _ = revoke.disarm();
        }
        if socket.needs_reconnect() {
            self.client = None;
        }
    }

    #[cfg(test)]
    pub(super) fn review_destination(&self, session: &Session, branch: &Branch) -> bool {
        self.review_destination_for(session, branch, None)
    }

    fn review_destination_for(
        &self,
        session: &Session,
        branch: &Branch,
        ask: Option<&ActiveAsk>,
    ) -> bool {
        !self.paths.is_remote()
            && self.private_scope.is_none()
            && self.anonymous.is_none()
            && self.fresh.id.is_none()
            && self.agent_card.is_none()
            && !session.archived
            && session.parent_id.is_none()
            && session.root_id == session.id
            && session.active_branch == branch.id
            && session.id == branch.session_id
            && self.attached.as_ref() == Some(session)
            && self.branch.as_ref() == Some(branch)
            && match ask {
                Some(ask) => self
                    .run
                    .as_ref()
                    .is_some_and(|run| ask.running(run, branch)),
                None => self.run.as_ref().is_none_or(|run| run.state.is_terminal()),
            }
            && matches!(self.goal_card, Some(None))
            && self
                .input_queue
                .as_ref()
                .is_some_and(|(id, rows)| *id == branch.id && rows.is_empty())
    }

    #[cfg(test)]
    pub(super) async fn review_refused(&self, draft: String) {
        self.emit(Update::Error {
            message: "Secret review could not start. Your draft is preserved.".into(),
            draft: Some(draft),
        })
        .await;
    }

    #[cfg(test)]
    pub(super) async fn submit_reviewed(
        &mut self,
        sender: TurnSender,
        pending: Pending,
    ) -> Result<(), TuiError> {
        let Pending {
            action: ClientAction::StartTurn(request),
            after: After::Submit { draft, .. },
        } = pending
        else {
            self.emit(Update::Error {
                message: "Secret review needs a fresh text prompt.".into(),
                draft: pending.rejected_draft(),
            })
            .await;
            return Ok(());
        };
        let (reply, receipt) = oneshot::channel();
        if sender.send(TurnStart { request, reply }).is_err() {
            self.review_refused(draft).await;
            return Ok(());
        }
        // Only the terminal validates a receipt against its original socket,
        // request, actor and epoch. It drops the channel on uncertainty.
        let response = receipt.await;
        if let Ok(Ok(ServerResult::Command(outcome))) = response {
            if let CommandResult::Run(run) = outcome.result {
                return self.accept_run(run).await;
            }
        } else if matches!(response, Ok(Err(RuntimeError::Remote(error))) if error.code != ErrorCode::Internal)
        {
            self.review_refused(draft).await;
            return Ok(());
        }
        self.emit(Update::Error {
            message:
                "Turn start outcome unknown. Check the chat before retrying. No automatic retry."
                    .into(),
            draft: None,
        })
        .await;
        Ok(())
    }
}
