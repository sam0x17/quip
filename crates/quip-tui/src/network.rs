//! The UI owns this client worker; accepted inference remains in the daemon.

mod goals;
mod tree;

use crate::{LaunchMode, TuiError, goal};
use base64::Engine;
use quip_runtime::{Client, EnvironmentStore, RuntimeError, RuntimePaths};
use quip_types::*;
use std::{
    collections::HashMap,
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

const GOAL_REFRESH_INTERVAL: Duration = Duration::from_secs(2);

pub(crate) enum Action {
    New {
        cwd: PathBuf,
        prompt: Option<String>,
    },
    Attach(SessionId),
    Picker,
    ReadTree {
        session_id: SessionId,
        after: Option<NodeId>,
    },
    CopyTreeEntry {
        session_id: SessionId,
        node_id: NodeId,
    },
    SetTreeLabel {
        session_id: SessionId,
        expected_revision: Revision,
        expected_context_revision: Revision,
        node_id: NodeId,
        label: Option<String>,
    },
    ApplyTree {
        session: Session,
        branch: Branch,
        mutation: TreeMutation,
    },
    SummarizeBranch(BranchSummaryRequest),
    CancelBranchSummary(CommandId),
    Submit {
        session: Session,
        branch: Branch,
        text: String,
    },
    Rename {
        session: Session,
        name: String,
    },
    Goal {
        session_id: SessionId,
        action: goal::Action,
        draft: String,
    },
    Pause(RunLease),
    Resume(Run),
    Older(NodeId),
    Latest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TreeMutation {
    Navigate(NodeId),
    Fork(NodeId),
    Clone,
}

pub(crate) enum SummaryUpdate {
    Running,
    Reconnecting,
    Opening,
    Cancelled,
    Failed(String),
    Interrupted,
}

pub(crate) struct PickerRow {
    pub session: Session,
    pub run: Option<Run>,
    pub goal: Option<GoalCard>,
    pub first_prompt: Option<String>,
    pub message_count: u64,
}

pub(crate) enum Update {
    Attached {
        session: Session,
        branch: Branch,
        nodes: Vec<ConversationNode>,
        run: Option<Run>,
    },
    History {
        branch: Branch,
        nodes: Vec<ConversationNode>,
        older: bool,
    },
    Session(Session),
    Renamed(Session),
    Branch(Branch),
    Run(Option<Run>),
    Preview(TurnPreview),
    Picker(Vec<PickerRow>),
    GoalCard {
        session_id: SessionId,
        goal: Option<GoalCard>,
    },
    GoalNotice(String),
    TreePage {
        page: Box<SessionTreePage>,
        after: Option<NodeId>,
    },
    TreeApplied {
        session_id: SessionId,
        mutation: TreeMutation,
        draft: Option<String>,
    },
    TreeClipboard(Option<String>),
    TreeLabelSaved {
        node: Box<ConversationNode>,
        branch: Branch,
    },
    BranchSummary {
        id: CommandId,
        state: SummaryUpdate,
    },
    Accepted,
    Error {
        message: String,
        draft: Option<String>,
    },
    Status(String),
}

struct Pending {
    action: ClientAction,
    after: After,
}

enum After {
    Create {
        prompt: Option<String>,
    },
    Submit {
        draft: String,
    },
    Rename,
    Goal {
        draft: String,
        uncertain: bool,
    },
    RunControl,
    Tree {
        mutation: TreeMutation,
        draft: Option<String>,
    },
    TreeLabel,
    Upload {
        session: Box<Session>,
        branch: Branch,
        draft: String,
    },
}

fn prompt_pending(session: Session, branch: Branch, text: String) -> Pending {
    if text.len() > 256 * 1024 {
        return Pending {
            action: ClientAction::StoreTextBlob {
                base64: base64::engine::general_purpose::STANDARD.encode(text.as_bytes()),
            },
            after: After::Upload {
                session: Box::new(session),
                branch,
                draft: text,
            },
        };
    }
    start_pending(session, branch, Message::text(Role::User, &text), text)
}

fn start_pending(session: Session, branch: Branch, message: Message, draft: String) -> Pending {
    Pending {
        action: ClientAction::StartTurn(Box::new(CommandRequest::new(Command::BeginTurn {
            id: RunId::new(),
            session_id: session.id,
            branch_id: branch.id,
            expected_revision: branch.context_revision,
            user_node_id: NodeId::new(),
            message,
        }))),
        after: After::Submit { draft },
    }
}

pub(crate) async fn work(
    paths: RuntimePaths,
    mode: LaunchMode,
    mut actions: mpsc::Receiver<Action>,
    updates: mpsc::Sender<Update>,
) {
    let mut worker = Worker {
        paths,
        client: None,
        updates,
        attached: None,
        branch: None,
        run: None,
        goal_card: None,
        goal_refresh: None,
        preview: None,
        pending: None,
        pending_attach: None,
        deferred_prompt: None,
        deferred_tree: None,
        branch_summary: None,
        viewing_older: false,
    };
    let initial = match mode {
        LaunchMode::New {
            cwd,
            initial_prompt,
        } => {
            worker
                .handle(Action::New {
                    cwd,
                    prompt: initial_prompt,
                })
                .await
        }
        LaunchMode::Resume { session: Some(id) } => worker.attach(id).await,
        LaunchMode::Resume { session: None } => worker.picker().await,
        LaunchMode::Continue { cwd } => worker.continue_at(cwd).await,
    };
    if let Err(error) = initial {
        worker.error(error, None).await;
    }
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let result = tokio::select! {
            biased;
            action = actions.recv() => match action { Some(action) => worker.handle(action).await, None => break },
            _ = tick.tick() => {
                if worker.branch_summary.is_some() {
                    worker.poll_branch_summary().await
                } else if worker.pending.is_some() {
                    worker.finish_pending().await
                } else {
                    worker.refresh().await
                }
            },
        };
        if let Err(error) = result {
            worker.error(error, None).await;
        }
        if worker.updates.is_closed() {
            break;
        }
    }
}

struct Worker {
    paths: RuntimePaths,
    client: Option<Client>,
    updates: mpsc::Sender<Update>,
    attached: Option<Session>,
    branch: Option<Branch>,
    run: Option<Run>,
    goal_card: Option<GoalCard>,
    goal_refresh: Option<Instant>,
    preview: Option<PreviewCursor>,
    pending: Option<Pending>,
    pending_attach: Option<SessionId>,
    deferred_prompt: Option<(SessionId, String)>,
    deferred_tree: Option<(SessionId, TreeMutation, Option<String>)>,
    branch_summary: Option<tree::SummaryJob>,
    viewing_older: bool,
}

impl Worker {
    async fn ask(&mut self, action: ClientAction) -> Result<ServerResult, TuiError> {
        if self.client.is_none() {
            self.client = Some(
                tokio::time::timeout(Duration::from_secs(2), Client::connect(&self.paths))
                    .await
                    .map_err(|_| TuiError::Message("daemon connection timed out".into()))??,
            );
        }
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            self.client.as_mut().expect("connected").request(action),
        )
        .await;
        match result {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(error @ RuntimeError::Remote(_))) => Err(error.into()),
            Ok(Err(error)) => {
                self.client = None;
                Err(error.into())
            }
            Err(_) => {
                self.client = None;
                Err(TuiError::Message(
                    "daemon response timed out; reconnecting".into(),
                ))
            }
        }
    }

    async fn emit(&self, update: Update) {
        let _ = self.updates.send(update).await;
    }
    async fn error(&self, error: TuiError, draft: Option<String>) {
        self.emit(Update::Error {
            message: error.to_string(),
            draft,
        })
        .await;
    }

    async fn handle(&mut self, action: Action) -> Result<(), TuiError> {
        if let Action::CancelBranchSummary(id) = action {
            return self.cancel_branch_summary(id).await;
        }
        if self.pending.is_some() || self.pending_attach.is_some() || self.branch_summary.is_some()
        {
            let draft = match action {
                Action::Submit { text, .. } => Some(text),
                Action::Goal { draft, .. } => Some(draft),
                _ => None,
            };
            self.emit(Update::Error {
                message:
                    "Waiting for the previous command's receipt. This new action was not submitted."
                        .into(),
                draft,
            })
            .await;
            return Ok(());
        }
        match action {
            Action::New { cwd, prompt } => {
                let cwd = std::fs::canonicalize(cwd)?;
                let environment = EnvironmentStore::open(&self.paths.state)?.capture_current()?;
                let request = CommandRequest::new(Command::CreateSession {
                    id: SessionId::new(),
                    branch_id: BranchId::new(),
                    parent_id: None,
                    cwd: cwd
                        .to_str()
                        .ok_or_else(|| TuiError::Message("project path must be UTF-8".into()))?
                        .into(),
                    name: String::new(),
                    environment: Some(environment),
                });
                self.pending = Some(Pending {
                    action: ClientAction::Execute(Box::new(request)),
                    after: After::Create { prompt },
                });
                self.finish_pending().await?;
            }
            Action::Attach(id) => self.attach(id).await?,
            Action::Picker => self.picker().await?,
            Action::ReadTree { session_id, after } => {
                let ServerResult::SessionTree(page) = self
                    .ask(ClientAction::ReadSessionTree {
                        session_id,
                        after,
                        limit: 256,
                    })
                    .await?
                else {
                    return Err(TuiError::Message("unexpected session tree response".into()));
                };
                self.emit(Update::TreePage { page, after }).await;
            }
            Action::CopyTreeEntry {
                session_id,
                node_id,
            } => {
                let entry = self.tree_entry(session_id, node_id).await?;
                let text = match entry.payload {
                    NodePayload::Message(message) => self.tree_text(message.content).await?,
                    NodePayload::CustomMessage { content, .. } => self.tree_text(content).await?,
                    NodePayload::InterruptedAssistant {
                        content, reason, ..
                    } => self.tree_text(content).await?.or(Some(reason)),
                    NodePayload::Compaction { summary, .. }
                    | NodePayload::BranchSummary { summary, .. } => Some(summary),
                    _ => None,
                };
                self.emit(Update::TreeClipboard(
                    text.filter(|text| !text.trim().is_empty()),
                ))
                .await;
            }
            Action::SetTreeLabel {
                session_id,
                expected_revision,
                expected_context_revision,
                node_id,
                label,
            } => {
                self.pending = Some(Pending {
                    action: ClientAction::Execute(Box::new(CommandRequest::new(
                        Command::SetTreeLabel {
                            session_id,
                            expected_revision,
                            expected_context_revision,
                            node_id,
                            label,
                        },
                    ))),
                    after: After::TreeLabel,
                });
                self.finish_pending().await?;
            }
            Action::ApplyTree {
                session,
                branch,
                mutation,
            } => {
                self.apply_tree(session, branch, mutation).await?;
            }
            Action::SummarizeBranch(request) => self.start_branch_summary(request).await?,
            Action::CancelBranchSummary(_) => unreachable!("handled before action admission"),
            Action::Submit {
                session,
                branch,
                text,
            } => {
                self.pending = Some(prompt_pending(session, branch, text));
                self.finish_pending().await?;
            }
            Action::Rename { session, name } => {
                self.pending = Some(Pending {
                    action: ClientAction::Execute(Box::new(CommandRequest::new(
                        Command::RenameSession {
                            session_id: session.id,
                            expected_revision: session.metadata_revision,
                            name,
                        },
                    ))),
                    after: After::Rename,
                });
                self.finish_pending().await?;
            }
            Action::Goal {
                session_id,
                action,
                draft,
            } => self.goal_action(session_id, action, draft).await?,
            Action::Pause(lease) => {
                self.pending = Some(Pending {
                    action: ClientAction::CancelTurn(Box::new(CommandRequest::new(
                        Command::RequestRunPause { lease },
                    ))),
                    after: After::RunControl,
                });
                self.finish_pending().await?;
            }
            Action::Resume(run) => {
                self.pending = Some(Pending {
                    action: ClientAction::ResumeTurn(Box::new(CommandRequest::new(
                        Command::ResumeRun {
                            run_id: run.id,
                            expected_epoch: run.epoch,
                        },
                    ))),
                    after: After::RunControl,
                });
                self.finish_pending().await?;
            }
            Action::Older(before) => {
                if let Some(branch) = self.branch.clone() {
                    let nodes = self.history(branch.id, Some(before)).await?;
                    if nodes.is_empty() {
                        self.emit(Update::Status("Beginning of this branch.".into()))
                            .await;
                    } else {
                        self.viewing_older = true;
                        self.emit(Update::History {
                            branch,
                            nodes,
                            older: true,
                        })
                        .await;
                    }
                }
            }
            Action::Latest => {
                self.viewing_older = false;
                self.branch = None;
                self.refresh().await?;
            }
        }
        Ok(())
    }

    async fn finish_pending(&mut self) -> Result<(), TuiError> {
        let Some(mut pending) = self.pending.take() else {
            return Ok(());
        };
        let reply = match self.ask(pending.action.clone()).await {
            Ok(reply) => reply,
            Err(TuiError::Runtime(RuntimeError::Remote(error)))
                if error.code != ErrorCode::Busy
                    || matches!(
                        pending.after,
                        After::Goal {
                            uncertain: false,
                            ..
                        }
                    ) =>
            {
                let draft = match pending.after {
                    After::Submit { draft }
                    | After::Upload { draft, .. }
                    | After::Goal { draft, .. } => Some(draft),
                    After::Create { prompt } => prompt,
                    _ => None,
                };
                self.error(error.into(), draft).await;
                return Ok(());
            }
            Err(error) => {
                if let After::Goal { uncertain, .. } = &mut pending.after {
                    *uncertain = true;
                }
                self.pending = Some(pending);
                self.emit(Update::Status(format!(
                    "{error}. Command receipt pending; reconnecting."
                )))
                .await;
                return Ok(());
            }
        };
        if let ClientAction::GoalCommand(request) = &pending.action {
            if let ServerResult::GoalCommand(receipt) = reply
                && receipt.command_id == request.id
            {
                self.emit(Update::GoalNotice(goals::goal_receipt(request)))
                    .await;
                self.goal_refresh = Some(Instant::now());
            } else {
                self.client = None;
                if let After::Goal { uncertain, .. } = &mut pending.after {
                    *uncertain = true;
                }
                self.pending = Some(pending);
                self.emit(Update::Status(
                    "Goal receipt did not match the request. Reconnecting to retry the same command."
                        .into(),
                ))
                .await;
            }
            return Ok(());
        }
        if let After::Upload {
            session,
            branch,
            draft,
        } = pending.after
        {
            let ServerResult::StoredBlob(source) = reply else {
                self.error(
                    TuiError::Message("daemon returned an unexpected text upload receipt".into()),
                    Some(draft),
                )
                .await;
                return Ok(());
            };
            let mut end = draft.len().min(16 * 1024);
            while !draft.is_char_boundary(end) {
                end -= 1;
            }
            let mut message = Message::text(Role::User, "");
            message.content = vec![ContentBlock::TextBlob {
                source,
                preview: draft[..end].to_owned(),
                kind: TextBlobKind::Text,
            }];
            self.pending = Some(start_pending(*session, branch, message, draft));
            return Ok(());
        }
        let ServerResult::Command(receipt) = reply else {
            return Err(TuiError::Message(
                "daemon returned an unexpected command receipt".into(),
            ));
        };
        match (pending.after, receipt.result) {
            (After::Create { prompt }, CommandResult::Session(session)) => {
                self.deferred_prompt = prompt.map(|text| (session.id, text));
                self.attach(session.id).await?;
            }
            (After::Rename, CommandResult::Session(session)) => {
                if self
                    .attached
                    .as_ref()
                    .is_some_and(|current| current.id == session.id)
                {
                    self.attached = Some(session.clone());
                }
                self.emit(Update::Renamed(session)).await;
                self.emit(Update::Accepted).await;
            }
            (After::Tree { mutation, draft }, CommandResult::Session(session)) => {
                self.deferred_tree = Some((session.id, mutation, draft));
                self.attach(session.id).await?;
            }
            (After::TreeLabel, CommandResult::Node { node, branch }) => {
                self.emit(Update::TreeLabelSaved {
                    node: Box::new(node),
                    branch,
                })
                .await;
                self.refresh().await?;
            }
            (After::Submit { .. } | After::RunControl, CommandResult::Run(run)) => {
                self.viewing_older = false;
                self.branch = None;
                self.run = Some(run.clone());
                self.preview = None;
                self.emit(Update::Run(Some(run))).await;
                self.emit(Update::Accepted).await;
                self.refresh().await?;
            }
            _ => {
                return Err(TuiError::Message(
                    "daemon receipt does not match the requested operation".into(),
                ));
            }
        }
        Ok(())
    }

    async fn session(&mut self, id: SessionId) -> Result<Session, TuiError> {
        match self
            .ask(ClientAction::GetSession { session_id: id })
            .await?
        {
            ServerResult::Session(value) => Ok(value),
            _ => Err(TuiError::Message("unexpected session response".into())),
        }
    }
    async fn branch(&mut self, id: BranchId) -> Result<Branch, TuiError> {
        match self.ask(ClientAction::GetBranch { branch_id: id }).await? {
            ServerResult::Branch(value) => Ok(value),
            _ => Err(TuiError::Message("unexpected branch response".into())),
        }
    }
    async fn history(
        &mut self,
        id: BranchId,
        before: Option<NodeId>,
    ) -> Result<Vec<ConversationNode>, TuiError> {
        match self
            .ask(ClientAction::ReadBranch {
                branch_id: id,
                before,
                limit: 100,
            })
            .await?
        {
            ServerResult::Nodes(mut nodes) => {
                nodes.reverse();
                Ok(nodes)
            }
            _ => Err(TuiError::Message("unexpected history response".into())),
        }
    }
    async fn active_run(&mut self, session_id: SessionId) -> Result<Option<Run>, TuiError> {
        match self.ask(ClientAction::GetActiveRun { session_id }).await? {
            ServerResult::ActiveRun(run) => Ok(run),
            _ => Err(TuiError::Message("unexpected active-run response".into())),
        }
    }

    async fn attach(&mut self, id: SessionId) -> Result<(), TuiError> {
        self.pending_attach = Some(id);
        let session = self.session(id).await?;
        let branch = self.branch(session.active_branch).await?;
        let nodes = self.history(branch.id, None).await?;
        self.attached = Some(session.clone());
        self.branch = Some(branch.clone());
        self.run = None;
        self.goal_card = None;
        self.preview = None;
        self.viewing_older = false;
        self.refresh_runs().await?;
        self.pending_attach = None;
        self.emit(Update::Attached {
            session,
            branch,
            nodes,
            run: self.run.clone(),
        })
        .await;
        self.goal_refresh = Some(Instant::now());
        if self
            .deferred_tree
            .as_ref()
            .is_some_and(|(session_id, ..)| *session_id == id)
            && let Some((session_id, mutation, draft)) = self.deferred_tree.take()
        {
            self.emit(Update::TreeApplied {
                session_id,
                mutation,
                draft,
            })
            .await;
        }
        if self
            .deferred_prompt
            .as_ref()
            .is_some_and(|(session_id, _)| *session_id == id)
            && let Some((_, text)) = self.deferred_prompt.take()
        {
            self.pending = Some(prompt_pending(
                self.attached.clone().expect("attached session"),
                self.branch.clone().expect("attached branch"),
                text,
            ));
        }
        Ok(())
    }

    async fn refresh_runs(&mut self) -> Result<(), TuiError> {
        let Some(session) = &self.attached else {
            return Ok(());
        };
        let id = session.id;
        let branch_id = session.active_branch;
        let run = self.active_run(id).await?;
        if run.as_ref().is_some_and(|run| run.branch_id != branch_id) {
            self.emit(Update::Status("An unfinished turn belongs to another branch of this chat. Select that branch before resuming it.".into())).await;
        }
        self.run = run.filter(|run| run.branch_id == branch_id);
        Ok(())
    }

    async fn refresh(&mut self) -> Result<(), TuiError> {
        if let Some(id) = self.pending_attach {
            return self.attach(id).await;
        }
        let Some(session) = &self.attached else {
            return Ok(());
        };
        let session = self.session(session.id).await?;
        if self
            .attached
            .as_ref()
            .is_some_and(|old| old.active_branch != session.active_branch)
        {
            self.run = None;
            self.preview = None;
            self.branch = None;
            self.viewing_older = false;
        }
        if self.attached.as_ref() != Some(&session) {
            self.attached = Some(session.clone());
            self.emit(Update::Session(session.clone())).await;
        }
        let branch = self.branch(session.active_branch).await?;
        if self
            .branch
            .as_ref()
            .map(|old| (old.id, old.context_revision))
            != Some((branch.id, branch.context_revision))
        {
            if !self.viewing_older {
                let nodes = self.history(branch.id, None).await?;
                self.emit(Update::History {
                    branch: branch.clone(),
                    nodes,
                    older: false,
                })
                .await;
            }
            self.emit(Update::Branch(branch.clone())).await;
            self.branch = Some(branch);
        }
        let previous_run = self.run.clone();
        self.refresh_runs().await?;
        if self.run != previous_run {
            self.emit(Update::Run(self.run.clone())).await;
        }
        if let Some(run) = &self.run
            && matches!(run.state, RunState::Running | RunState::Waiting)
        {
            let run_id = run.id;
            if let ServerResult::TurnPreview(Some(preview)) = self
                .ask(ClientAction::GetTurnPreview {
                    run_id,
                    after: self.preview.clone(),
                })
                .await?
            {
                self.preview = Some(PreviewCursor {
                    stream_id: preview.stream_id.clone(),
                    revision: preview.revision,
                });
                self.emit(Update::Preview(preview)).await;
            }
        }
        if self.goal_refresh.is_some_and(|at| Instant::now() >= at) {
            self.refresh_goal_card(session.id).await;
        }
        Ok(())
    }

    async fn sessions(&mut self, before: Option<SessionCursor>) -> Result<Vec<Session>, TuiError> {
        match self
            .ask(ClientAction::ListSessionPage { before, limit: 100 })
            .await?
        {
            ServerResult::Sessions(value) => Ok(value),
            _ => Err(TuiError::Message("unexpected sessions response".into())),
        }
    }
    async fn continue_at(&mut self, cwd: PathBuf) -> Result<(), TuiError> {
        let cwd = std::fs::canonicalize(cwd)?;
        let mut before = None;
        loop {
            let page = self.sessions(before).await?;
            if page.is_empty() {
                return self.handle(Action::New { cwd, prompt: None }).await;
            }
            if let Some(session) = page.iter().find(|session| {
                !session.archived
                    && session.parent_id.is_none()
                    && std::path::Path::new(&session.cwd) == cwd
            }) {
                return self.attach(session.id).await;
            }
            before = page.last().map(|session| SessionCursor {
                updated_at: session.updated_at,
                id: session.id,
            });
        }
    }
    async fn picker(&mut self) -> Result<(), TuiError> {
        let mut rows: HashMap<SessionId, PickerRow> = HashMap::new();
        let mut before = None;
        loop {
            let sessions = self.sessions(before).await?;
            if sessions.is_empty() {
                break;
            }
            before = sessions.last().map(|session| SessionCursor {
                updated_at: session.updated_at,
                id: session.id,
            });
            for session in sessions {
                if !session.archived {
                    rows.entry(session.id).or_insert(PickerRow {
                        session,
                        run: None,
                        goal: None,
                        first_prompt: None,
                        message_count: 0,
                    });
                }
            }
            if rows.len() >= 4096 {
                self.emit(Update::Status(
                    "Picker shows the 4096 most recent chats; use /resume ID for an older chat."
                        .into(),
                ))
                .await;
                break;
            }
        }
        let mut cards = true;
        for row in rows.values_mut() {
            if cards {
                match self
                    .ask(ClientAction::GetSessionCard {
                        session_id: row.session.id,
                    })
                    .await
                {
                    Ok(ServerResult::SessionCard(card)) => {
                        row.run = card.active_run;
                        row.goal = card.goal;
                        row.first_prompt = card.first_prompt;
                        row.message_count = card.message_count;
                        continue;
                    }
                    _ => cards = false,
                }
            }
            row.run = self.active_run(row.session.id).await?;
        }
        let mut rows: Vec<_> = rows
            .into_values()
            .filter(|row| {
                !cards
                    || row.message_count > 0
                    || row.run.is_some()
                    || row.goal.is_some()
                    || !row.session.name.is_empty()
            })
            .collect();
        rows.sort_by_key(|row| {
            (
                row.rank(),
                std::cmp::Reverse(row.session.updated_at),
                row.session.id,
            )
        });
        self.emit(Update::Picker(rows)).await;
        Ok(())
    }
}

impl PickerRow {
    pub(crate) fn rank(&self) -> u8 {
        let run_rank = match self.run.as_ref().map(|run| run.state) {
            Some(RunState::Running) => 0,
            Some(RunState::Waiting) => 1,
            Some(RunState::Blocked | RunState::Interrupted) => 2,
            Some(RunState::Paused) => 3,
            _ => 4,
        };
        let goal_rank = match self.goal.as_ref().map(|goal| goal.status) {
            Some(GoalStatusKind::Running) => 0,
            Some(GoalStatusKind::Waiting) => 1,
            Some(GoalStatusKind::Blocked) => 2,
            Some(GoalStatusKind::Paused) => 3,
            _ => 4,
        };
        run_rank.min(goal_rank)
    }
}

#[cfg(test)]
#[path = "network_tests.rs"]
mod tests;
