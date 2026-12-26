//! A native Gent review belongs to one live terminal and one newly
//! committed user turn. A command receipt, mailbox reader or reattachment
//! alone never confers that authority.
use crate::{SettingsStore, journal::JournalHandle, settings::AgentsRead};
use quip_types::{
    AgentPermissions, BranchId, ClientAction, Command, CommandId, CommandRequest,
    GentSecretDecision as Decision, GentSecretLaunch, GentSecretReview, NodeId, Role, Run, RunId,
    RunLease, RunState, ServerResult, SessionId, ToolFilter,
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};

#[cfg(test)]
mod tests;

const POLL_LIMIT: Duration = Duration::from_secs(15);

/// Only opted-in terminal connections have a row. Every connection drops
/// its own row, closing any pending exchange, even on IO failure.
#[derive(Clone, Default)]
pub(crate) struct Reviews(Arc<Mutex<HashMap<CommandId, Reader>>>);

struct Reader {
    session: SessionId,
    last_poll: Instant,
    submission: Option<Submission>,
}

struct Submission {
    ticket: CommandId,
    command: CommandId,
    run: RunId,
    branch: BranchId,
    user: NodeId,
    lease: Option<RunLease>,
    waiting: Option<Waiting>,
}

struct Waiting {
    review: GentSecretReview,
    stage: Stage,
    answers: mpsc::Sender<Answer>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    New,
    Offered,
    Opened,
    Finished,
}

impl Waiting {
    fn advance(
        &mut self,
        decision: Decision,
    ) -> Option<oneshot::Receiver<Option<Box<GentSecretLaunch>>>> {
        self.stage = match (self.stage, self.review.authorize, decision) {
            (Stage::Offered, false, Decision::Open) => Stage::Opened,
            (Stage::Offered, true, Decision::Allow)
            | (Stage::Offered | Stage::Opened, false, Decision::Done)
            | (Stage::Offered | Stage::Opened, _, Decision::Skip) => Stage::Finished,
            _ => return None,
        };
        let (reply, receive) = oneshot::channel();
        self.answers.try_send(Answer { decision, reply }).ok()?;
        Some(receive)
    }
}

pub(in crate::mcp) struct Answer {
    pub decision: Decision,
    pub reply: oneshot::Sender<Option<Box<GentSecretLaunch>>>,
}

pub(in crate::mcp) struct Pending {
    reviews: Reviews,
    connection: CommandId,
    id: CommandId,
    receive: mpsc::Receiver<Answer>,
}

impl Pending {
    fn remaining(&self) -> Option<Duration> {
        let readers = self.reviews.0.lock().expect("Gent reviews");
        let reader = readers.get(&self.connection)?;
        let waiting = reader.submission.as_ref()?.waiting.as_ref()?;
        if waiting.review.id != self.id || waiting.review.expires_at <= crate::now_ms() / 1000 {
            return None;
        }
        POLL_LIMIT
            .checked_sub(reader.last_poll.elapsed())
            .filter(|left| !left.is_zero())
    }

    /// Recheck after any identity query. A second reader can arrive while
    /// the provider verifies the binding of an already received decision.
    pub(in crate::mcp) fn active(&self) -> bool {
        self.remaining().is_some()
    }

    pub(in crate::mcp) async fn next(&mut self) -> Option<Answer> {
        // Fail closed if the connection stays open but stops polling.
        loop {
            let window = self.remaining()?;
            if let Ok(result) = tokio::time::timeout(window, self.receive.recv()).await {
                let answer = result?;
                return (self.active() && !answer.reply.is_closed()).then_some(answer);
            }
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        let mut readers = self.reviews.0.lock().expect("Gent reviews");
        if let Some(submission) = readers
            .get_mut(&self.connection)
            .and_then(|r| r.submission.as_mut())
        {
            submission.waiting.take_if(|w| w.review.id == self.id);
        }
    }
}

pub(crate) struct Connection {
    reviews: Reviews,
    id: CommandId,
    journal: JournalHandle,
    settings: SettingsStore,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.disconnect();
    }
}

impl Reviews {
    pub(crate) fn connection(
        &self,
        journal: &JournalHandle,
        settings: &SettingsStore,
    ) -> Connection {
        Connection {
            reviews: self.clone(),
            id: CommandId::new(),
            journal: journal.clone(),
            settings: settings.clone(),
        }
    }

    /// Only the supervisor sees whether this exact submission was applied.
    /// The private ticket is carried on the control queue, never in IPC.
    pub(crate) fn applied(&self, ticket: CommandId, command: CommandId, run: &Run) {
        let mut readers = self.0.lock().expect("Gent reviews");
        for reader in readers.values_mut().filter(|r| r.session == run.session_id) {
            if let Some(s) = &mut reader.submission
                && s.ticket == ticket
                && s.command == command
                && s.branch == run.branch_id
                && s.run == run.id
                && s.lease.is_none()
                && reader.last_poll.elapsed() < POLL_LIMIT
            {
                s.lease = Some(run.lease());
            }
        }
    }

    pub(in crate::mcp) fn ask(
        &self,
        session: SessionId,
        lease: RunLease,
        review: GentSecretReview,
    ) -> Option<Pending> {
        let mut readers = self.0.lock().expect("Gent reviews");
        let mut attached = readers.iter_mut().filter(|(_, r)| r.session == session);
        let (&connection, reader) = attached.next()?;
        if attached.next().is_some()
            || reader.last_poll.elapsed() >= POLL_LIMIT
            || review.expires_at <= crate::now_ms() / 1000
        {
            return None;
        }
        let s = reader.submission.as_mut()?;
        if s.lease != Some(lease) || s.waiting.is_some() {
            return None;
        }
        let (answers, receive) = mpsc::channel(1);
        let id = review.id;
        s.waiting = Some(Waiting {
            review,
            answers,
            stage: Stage::New,
        });
        Some(Pending {
            reviews: self.clone(),
            connection,
            id,
            receive,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Scope {
    session: SessionId,
    branch: BranchId,
    user: NodeId,
    lease: RunLease,
    review: CommandId,
}

impl Connection {
    pub(crate) fn disconnect(&self) {
        self.reviews
            .0
            .lock()
            .expect("Gent reviews")
            .remove(&self.id);
    }

    /// Invalidate before parsing the outcome. A failed rebind must be as
    /// final as a successful one. The first save of a blank chat uses a
    /// different socket from subsequent polling, so it stays manual.
    pub(crate) fn observe(&self, action: &ClientAction) {
        match action {
            ClientAction::BindSession { .. }
            | ClientAction::BindEphemeral { .. }
            | ClientAction::OpenAnonymous { .. }
            | ClientAction::OpenEphemeral { .. }
            | ClientAction::StartFirstTurn(_)
            | ClientAction::StartFirstGoal(_)
            | ClientAction::StartFirstShell(_) => self.disconnect(),
            ClientAction::GetMailboxSummary {
                session_id,
                gent_secrets: true,
            } => {
                let mut readers = self.reviews.0.lock().expect("Gent reviews");
                if readers
                    .get(&self.id)
                    .is_some_and(|reader| reader.session != *session_id)
                {
                    readers.remove(&self.id);
                }
            }
            ClientAction::StartTurn(_)
            | ClientAction::StartHeldTurn { .. }
            | ClientAction::ResumeTurn(_)
            | ClientAction::SteerTurn(_)
            | ClientAction::CancelTurn(_)
            | ClientAction::GoalCommand(_) => self.revoke(),
            ClientAction::Execute(command)
                if matches!(
                    command.command,
                    Command::QueueInput { .. }
                        | Command::QueueWorkspaceInput { .. }
                        | Command::QueueGoalInput { .. }
                        | Command::NavigateTree { .. }
                        | Command::SelectBranch { .. }
                        | Command::SetChatTools { .. }
                        | Command::ArchiveSession { .. }
                ) =>
            {
                self.revoke()
            }
            _ => {}
        }
    }

    fn revoke(&self) {
        if let Some(reader) = self
            .reviews
            .0
            .lock()
            .expect("Gent reviews")
            .get_mut(&self.id)
        {
            reader.submission = None;
        }
    }

    pub(crate) fn submit(&self, request: &CommandRequest) -> Option<CommandId> {
        let Command::BeginTurn {
            session_id,
            branch_id,
            user_node_id,
            id,
            from_queue: None,
            ref message,
            ..
        } = request.command
        else {
            return None;
        };
        let mut readers = self.reviews.0.lock().expect("Gent reviews");
        if message.role != Role::User
            || readers
                .iter()
                .any(|(key, r)| *key != self.id && r.session == session_id)
        {
            return None;
        }
        let reader = readers.get_mut(&self.id)?;
        if reader.session != session_id || reader.last_poll.elapsed() >= POLL_LIMIT {
            return None;
        }
        let ticket = CommandId::new();
        reader.submission = Some(Submission {
            ticket,
            command: request.id,
            run: id,
            branch: branch_id,
            user: user_node_id,
            lease: None,
            waiting: None,
        });
        Some(ticket)
    }

    fn attach(&self, session: SessionId) {
        let mut readers = self.reviews.0.lock().expect("Gent reviews");
        let reader = readers.entry(self.id).or_insert_with(|| Reader {
            session,
            last_poll: Instant::now(),
            submission: None,
        });
        if reader.session != session || reader.last_poll.elapsed() >= POLL_LIMIT {
            reader.submission = None;
        }
        reader.session = session;
        reader.last_poll = Instant::now();
        // A second interactive reader irrevocably cancels this turn's
        // authority, even if that reader disconnects a moment later.
        if readers
            .iter()
            .any(|(key, r)| *key != self.id && r.session == session)
        {
            for reader in readers.values_mut().filter(|r| r.session == session) {
                reader.submission = None;
            }
        }
    }

    fn waiting<T>(
        &self,
        session: SessionId,
        f: impl FnOnce(Scope, &mut Waiting) -> T,
    ) -> Option<T> {
        let mut readers = self.reviews.0.lock().expect("Gent reviews");
        let reader = readers.get_mut(&self.id)?;
        if reader.session != session || reader.last_poll.elapsed() >= POLL_LIMIT {
            return None;
        }
        let s = reader.submission.as_mut()?;
        let waiting = s.waiting.as_mut()?;
        if waiting.review.expires_at <= crate::now_ms() / 1000 {
            s.waiting = None;
            return None;
        }
        let scope = Scope {
            session,
            branch: s.branch,
            user: s.user,
            lease: s.lease?,
            review: waiting.review.id,
        };
        Some(f(scope, waiting))
    }

    async fn live(&self, scope: Scope, check_path: bool) -> bool {
        let Ok(Some(chain)) = self
            .journal
            .call(move |store| {
                let chat = store.get_session(scope.session)?;
                if chat.archived
                    || chat.parent_id.is_some()
                    || chat.active_branch != scope.branch
                    || !store.active_run(scope.session)?.is_some_and(|run| {
                        run.lease() == scope.lease
                            && run.branch_id == scope.branch
                            && run.state == RunState::Running
                            && !run.pause_requested
                    })
                {
                    return Ok(None);
                }
                if check_path {
                    store.read_branch_after(scope.branch, scope.user, 1)?;
                }
                store.tool_flag_chain(scope.session).map(Some)
            })
            .await
        else {
            return false;
        };
        let Ok(tools) = self.settings.load_tools() else {
            return false;
        };
        let full = match self.settings.load_agents() {
            AgentsRead::Ready {
                tables,
                unread: None,
                newer: None,
            } => tables.agents.permissions == AgentPermissions::FULL,
            AgentsRead::Missing => true,
            _ => false,
        };
        let filter = ToolFilter::resolve(&tools, &chain);
        full && filter.enables("mcp__gent__gent_identity")
            && filter.enables("mcp__gent__gent_secret_request")
    }

    pub(crate) async fn poll(&self, session: SessionId) -> Option<Box<GentSecretReview>> {
        self.attach(session);
        let (expected, stage) = self.waiting(session, |scope, w| (scope, w.stage))?;
        if stage == Stage::Finished {
            return None;
        }
        if !self.live(expected, stage == Stage::New).await {
            self.revoke();
            return None;
        }
        self.waiting(session, |scope, w| {
            if scope != expected {
                return None;
            }
            if w.stage == Stage::New {
                w.stage = Stage::Offered;
            }
            Some(Box::new(w.review.clone()))
        })?
    }

    pub(crate) async fn decide(
        &self,
        session: SessionId,
        id: CommandId,
        decision: Decision,
    ) -> Option<ServerResult> {
        let scope = self.waiting(session, |scope, w| {
            (matches!(w.stage, Stage::Offered | Stage::Opened) && scope.review == id)
                .then_some(scope)
        })??;
        if !self.live(scope, true).await {
            self.revoke();
            return None;
        }
        let receive = self.waiting(session, |current, w| {
            if scope != current {
                return None;
            }
            w.advance(decision)
        })??;
        let launch = receive.await.ok()?;
        if let Some(launch) = &launch {
            if decision != Decision::Open || !self.live(scope, true).await {
                return None;
            }
            let valid = self.waiting(session, |current, w| {
                let r = &w.review;
                scope == current
                    && w.stage == Stage::Opened
                    && launch.request_id == r.request_id
                    && launch.chat_id == r.chat_id
                    && launch.node_id == r.node_id
                    && launch.registration_generation == r.registration_generation
                    && launch.expires_at == r.expires_at
            })?;
            if !valid {
                return None;
            }
        }
        Some(ServerResult::GentSecretReviewed { launch })
    }
}
