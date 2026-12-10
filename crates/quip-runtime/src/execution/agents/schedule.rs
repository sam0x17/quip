//! Child admission, terminal settlement, and executor recovery.

use super::*;
use quip_store::{AgentTurnClaim, AgentTurnTrigger};

impl Supervisor {
    pub(crate) fn notify_agent_scheduler(&self) {
        self.coordination.signal();
    }

    pub(in crate::execution) fn workspace_busy(&self, prepared: &PreparedExecution) -> bool {
        let directory = &prepared.tool_context.cwd;
        let shared_writer = prepared.child.as_ref().is_some_and(|child| {
            matches!(child.workspace, AgentWorkspace::Shared)
                && child.permissions.files == AgentFileAccess::ReadWrite
        });
        (shared_writer && self.user_shells.overlaps_directory(directory))
            || self.active.values().any(|active| {
                (shared_writer || active.shared_writer)
                    && (active.directory.starts_with(directory)
                        || directory.starts_with(&active.directory))
            })
    }

    pub(crate) async fn recover_agents(&mut self) -> Result<()> {
        let mut after = None;
        loop {
            let page = self
                .journal
                .call(move |store| store.unfinished_agent_turns(after, PAGE))
                .await
                .map_err(runtime_error)?;
            if page.is_empty() {
                break;
            }
            for claim in page {
                after = Some(claim.run.id);
                self.finish_agent_turn(claim.run.id, true).await?;
            }
        }
        self.notify_agent_scheduler();
        Ok(())
    }

    pub(crate) async fn schedule_agents(&mut self) -> Result<()> {
        self.stop_ineligible_children().await?;
        if !self.engine_available() {
            return Ok(());
        }
        let mut after = None;
        loop {
            let page = self
                .journal
                .call(move |store| store.agent_candidates(after, PAGE))
                .await
                .map_err(runtime_error)?;
            if page.is_empty() {
                break;
            }
            for id in page {
                after = Some(id);
                if self.branch_summaries.owns_session(id) || self.wake_agent_goal(id).await? {
                    continue;
                }
                if self.at_active_work_limit()
                    || self.active.values().any(|run| run.session_id == id)
                {
                    continue;
                }
                let session = self.journal.get_session(id).await.map_err(runtime_error)?;
                let child = self
                    .coordination
                    .registered(id)
                    .await
                    .map_err(runtime_error)?;
                let mut prepared = match self.prepare_execution(session) {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        if let Some(child) =
                            child.filter(|child| child.state == AgentState::Pending)
                        {
                            self.coordination
                                .apply(
                                    AgentActor::Controller,
                                    child_update(
                                        &child,
                                        AgentState::Failed,
                                        Some(error.message),
                                        None,
                                    ),
                                )
                                .await
                                .map_err(runtime_error)?;
                        }
                        continue;
                    }
                };
                prepared.child = child;
                if self.workspace_busy(&prepared) {
                    continue;
                }
                let model = self.coordination.model.clone();
                match self
                    .journal
                    .call(move |store| store.claim_agent_turn(id, &model, crate::now_ms()))
                    .await
                {
                    Ok(Some(claim)) => {
                        let prompt = self.agent_wake_prompt(&claim).await?;
                        prepared.child = claim.agent;
                        self.spawn_run(&claim.run, prepared, None, prompt, true);
                    }
                    Ok(None) | Err(StoreError::Conflict(_) | StoreError::Busy(_)) => {}
                    Err(error) => return Err(runtime_error(error)),
                }
            }
        }
        Ok(())
    }

    async fn agent_wake_prompt(&self, claim: &AgentTurnClaim) -> Result<Option<String>> {
        self.coordination
            .wake_prompt(&claim.trigger)
            .await
            .map_err(runtime_error)
    }

    async fn stop_ineligible_children(&self) -> Result<()> {
        for active in self.active.values() {
            if !active.coordinated_turn || active.cancellation.is_cancelled() {
                continue;
            }
            let id = active.session_id;
            let branch = active.branch_id;
            let lease = active.lease;
            let cancel = self
                .journal
                .call(move |store| {
                    if !store.agent_turn_permitted(id, branch)? {
                        let run = store.get_run(lease.run_id)?;
                        if matches!(run.state, RunState::Running | RunState::Waiting)
                            && run.lease() == lease
                        {
                            store.execute(
                                &CommandRequest::new(Command::RequestRunPause { lease }),
                                crate::now_ms(),
                            )?;
                            return Ok(true);
                        }
                    }
                    Ok(false)
                })
                .await
                .map_err(runtime_error)?;
            if cancel {
                active.cancellation.cancel();
            }
        }
        Ok(())
    }

    pub(in crate::execution) async fn finish_agent_turn(
        &self,
        run_id: RunId,
        recover: bool,
    ) -> Result<()> {
        let coordination = &self.coordination;
        let policy = coordination.policy(coordination.settings());
        let blobs = self.blobs.clone();
        let git_result = self.inspect_agent_result(run_id).await?;
        self.journal
            .call(move |store| {
                let Some(claim) = store.agent_turn(run_id)? else {
                    return Ok(());
                };
                let AgentTurnClaim { run, agent, .. } = claim;
                let now = crate::now_ms();
                let unknown = store.session_has_unknown_tool_effects(run.session_id)?;
                if agent
                    .as_ref()
                    .is_some_and(|child| child.state == AgentState::Cancelled)
                    && !run.state.is_terminal()
                {
                    store.execute(
                        &CommandRequest::new(Command::SetRunState {
                            lease: run.lease(),
                            state: RunState::Cancelled,
                            reason: Some("child assignment was cancelled".into()),
                        }),
                        now,
                    )?;
                    return store.settle_agent_turn(run_id);
                }
                if !unknown && !run.pause_requested {
                    let parent_ready = match &agent {
                        Some(agent) if agent.state == AgentState::Running => {
                            store.agent_parent_ready(agent)?
                        }
                        _ => true,
                    };
                    if run.state == RunState::Interrupted && (recover || !parent_ready) {
                        return Ok(());
                    }
                    if run.state == RunState::Paused && recover {
                        store.execute(
                            &CommandRequest::new(Command::SetRunState {
                                lease: run.lease(),
                                state: RunState::Interrupted,
                                reason: Some("daemon stopped during coordinated work".into()),
                            }),
                            now,
                        )?;
                        return Ok(());
                    }
                }
                if let Some(child) = agent.filter(|child| child.state == AgentState::Running) {
                    let (state, reason, result) = match run.state {
                        RunState::Completed
                            if store.agent_wait(run.session_id)?.is_some()
                                || store.agent_wake_pending(run.session_id)? =>
                        {
                            (AgentState::Waiting, None, None)
                        }
                        RunState::Completed if store.has_pending_agent_children(child.id)? => (
                            AgentState::Waiting,
                            Some("awaiting delegated work".into()),
                            None,
                        ),
                        // A child that ends its turn with an unanswered question
                        // waits until the answer, or another reply it reads.
                        // Either arrives as mail that wakes it.
                        RunState::Completed if store.agent_awaits_answer(child.id)? => {
                            (AgentState::Waiting, Some("awaiting answer".into()), None)
                        }
                        RunState::Completed => match child_result(store, &run, &child)? {
                            Some(mut result) => {
                                match git_result {
                                    Ok(Some(git)) => {
                                        result.commit = Some(git.commit);
                                        result.diff = git.diff;
                                        result.changed_paths = git.changed_paths;
                                        result.unresolved = git.unresolved;
                                    }
                                    Ok(None) => {}
                                    Err(reason) => result.unresolved.push(format!(
                                        "Worktree inspection failed: {}",
                                        reason.chars().take(512).collect::<String>()
                                    )),
                                }
                                (AgentState::Complete, None, Some(result))
                            }
                            None => (
                                AgentState::Failed,
                                Some("child turn finished without a report".into()),
                                None,
                            ),
                        },
                        RunState::Cancelled => (AgentState::Cancelled, run.reason.clone(), None),
                        RunState::Paused => (AgentState::Paused, run.reason.clone(), None),
                        RunState::Interrupted | RunState::Blocked => {
                            let state = if unknown {
                                AgentState::Paused
                            } else {
                                AgentState::Failed
                            };
                            (state, run.reason.clone(), None)
                        }
                        RunState::Running | RunState::Waiting => {
                            return Err(StoreError::Busy(
                                "coordinated run still owns execution".into(),
                            ));
                        }
                    };
                    let update = child_update(&child, state, reason, result);
                    store.execute_agent(&update, AgentActor::Controller, &policy, &blobs, now)?;
                }
                store.settle_agent_turn(run_id)
            })
            .await
            .map_err(runtime_error)
    }
    async fn inspect_agent_result(
        &self,
        run_id: RunId,
    ) -> Result<std::result::Result<Option<quip_tools::GitWorktreeResult>, String>> {
        let report = self
            .journal
            .call(move |store| {
                let Some(AgentTurnClaim {
                    run,
                    agent: Some(child),
                    ..
                }) = store.agent_turn(run_id)?
                else {
                    return Ok(None);
                };
                if child.state != AgentState::Running
                    || run.state != RunState::Completed
                    || !matches!(child.workspace, AgentWorkspace::Worktree { .. })
                    || store.agent_wait(run.session_id)?.is_some()
                    || store.agent_wake_pending(run.session_id)?
                    || store.has_pending_agent_children(child.id)?
                    || store.agent_awaits_answer(child.id)?
                {
                    return Ok(None);
                }
                Ok(Some((store.get_session(run.session_id)?, child.workspace)))
            })
            .await
            .map_err(runtime_error)?;
        let Some((session, workspace)) = report else {
            return Ok(Ok(None));
        };
        let prepared = match self.prepare_execution(session) {
            Ok(prepared) => prepared,
            Err(error) => return Ok(Err(error.message)),
        };
        let git = self
            .coordination
            .workspaces
            .inspect(&workspace, &prepared.tool_context, Cancellation::new())
            .await;
        Ok(git.map_err(|error| error.to_string()))
    }
}

impl Coordination {
    pub(in crate::execution) async fn wake_prompt(
        &self,
        trigger: &AgentTurnTrigger,
    ) -> quip_store::Result<Option<String>> {
        if matches!(trigger, AgentTurnTrigger::ChildrenSettled) {
            return Ok(Some("The delegated agents have reached terminal states. Inspect their results with agent_result before closing your assignment.".into()));
        }
        if let AgentTurnTrigger::AnswerWaitEnded { questions } = trigger {
            let questions = if questions.is_empty() {
                "Your questions".to_owned()
            } else {
                let ids = questions.iter().map(MailId::to_string).collect::<Vec<_>>();
                format!("Your questions {}", ids.join(", "))
            };
            return Ok(Some(format!(
                "{questions} will not be answered: their recipients were cancelled, finished, or deleted. Continue without those answers, and report what you could not settle in your final message."
            )));
        }
        if let AgentTurnTrigger::AnswerOwed { question } = *trigger {
            return self
                .journal
                .call(move |store| store.owed_answer_notice(question))
                .await
                .map(Some);
        }
        let AgentTurnTrigger::WaitResolved {
            wait: AgentWait::Child { agent_id },
        } = *trigger
        else {
            return Ok(None);
        };
        let agent = self
            .journal
            .call(move |store| store.get_agent(agent_id))
            .await?;
        Ok(Some(format!(
            "The awaited child {} is now {:?}. Use agent_result to inspect its recorded outcome and decide the next step.",
            agent.id, agent.state
        )))
    }
}

fn child_update(
    child: &AgentRecord,
    state: AgentState,
    reason: Option<String>,
    result: Option<AgentResult>,
) -> AgentRequest {
    AgentRequest {
        id: CommandId::new(),
        command: AgentCommand::Update {
            id: child.id,
            expected_revision: child.revision,
            state,
            reason: reason.map(|reason| reason.chars().take(1024).collect()),
            result: result.map(Box::new),
        },
    }
}

/// The longest summary a child result records, in characters.
const SUMMARY_CHARS: usize = 8 * 1024;
/// Branch nodes the result scan reads before it settles for the newest final
/// response.
const RESULT_SCAN_NODES: usize = 512;

/// The child's report on its current assignment: the latest `result` mail it
/// sent, or else the final response of its latest work segment. Replies to
/// later mail from its parent leave the report as it was.
fn child_result(
    store: &Store,
    run: &Run,
    child: &AgentRecord,
) -> quip_store::Result<Option<AgentResult>> {
    let summary = match store.latest_result_mail(child.id, child.assignment_event)? {
        Some(mail) => mail.body.chars().take(SUMMARY_CHARS).collect(),
        None => match work_report(store, child)? {
            Some(report) => report,
            None => return Ok(None),
        },
    };
    if summary.trim().is_empty() {
        return Ok(None);
    }
    let mut checks = Vec::new();
    let mut cursor = None;
    while checks.len() < 64 {
        let tools = store.list_run_tools(run.id, cursor, PAGE)?;
        if tools.is_empty() {
            break;
        }
        cursor = tools.last().map(|tool| tool.id);
        checks.extend(
            tools
                .iter()
                .filter_map(|tool| {
                    let outcome = tool
                        .outcome
                        .as_ref()
                        .filter(|_| tool.name == "bash" && tool.state == ToolState::Settled)?;
                    let command = tool.arguments.get("command")?.as_str()?;
                    let exit_code = outcome
                        .structured_content
                        .get("exit_code")
                        .and_then(|value| value.as_i64())
                        .and_then(|code| i32::try_from(code).ok());
                    Some(AgentCheck {
                        command: command.chars().take(1024).collect(),
                        exit_code,
                    })
                })
                .take(64 - checks.len()),
        );
    }
    Ok(Some(AgentResult {
        summary: summary.trim().into(),
        commit: None,
        diff: None,
        checks,
        changed_paths: Vec::new(),
        unresolved: Vec::new(),
    }))
}

/// The final response of the child's latest work segment, read back from the
/// end of its branch. A segment runs from just after one final response (an
/// assistant message without tool calls) through the next. It is a reply
/// segment when it begins with mail from the parent that only asks or
/// informs, it called no tools but `agent_send` and read-only ones, and it
/// read no redirect, which starts a new assignment wherever it arrives. An
/// update that replies to a question the child asked does not count: the
/// child reads it as its answer and carries on with its work. Every other
/// segment, including the first on the branch, is work. `None` when the
/// branch does not end in a final response.
fn work_report(store: &Store, child: &AgentRecord) -> quip_store::Result<Option<String>> {
    // The newest final response, and the one that ends the segment being read.
    let mut newest = None;
    let mut ending: Option<String> = None;
    let mut segment = Segment::default();
    let mut before = None;
    let mut read = 0;
    loop {
        let page = store.read_branch(child.branch_id, before, PAGE)?;
        let Some(oldest) = page.last() else {
            return Ok(ending);
        };
        before = Some(oldest.id);
        for node in page {
            read += 1;
            if read > RESULT_SCAN_NODES {
                return Ok(newest);
            }
            let step = Segment::step(store, &node.payload, child)?;
            match (step, &ending) {
                (Step::Final(text), None) => {
                    newest = Some(text.clone());
                    ending = Some(text);
                }
                (Step::Final(text), Some(_)) => {
                    if !segment.reply() {
                        return Ok(ending);
                    }
                    ending = Some(text);
                    segment = Segment::default();
                }
                (Step::Neutral, _) => {}
                (_, None) => return Ok(None),
                (step, Some(_)) => segment.record(step),
            }
        }
    }
}

enum Step {
    /// An assistant message without tool calls, with its text.
    Final(String),
    /// Assistant tool calls, and whether all of them leave the reply intact.
    Calls(bool),
    /// Agent mail: whether all of it asks or informs from the parent, and
    /// whether any of it redirects the child.
    Mail { asks: bool, redirect: bool },
    /// Anything else a turn can begin with, such as user input.
    Other,
    /// Tool results, partial responses, prompt changes, and compaction.
    Neutral,
}

/// One segment, read from its end towards its beginning.
#[derive(Default)]
struct Segment {
    /// The earliest step read so far, which is where the segment begins:
    /// whether it is mail that asks or informs from the parent.
    first: Option<bool>,
    /// Whether the segment called a tool a reply does not need.
    worked: bool,
}

impl Segment {
    fn step(store: &Store, payload: &NodePayload, child: &AgentRecord) -> quip_store::Result<Step> {
        Ok(match payload {
            NodePayload::Message(message) if message.role == Role::Assistant => {
                let mut calls = message.content.iter().filter_map(|block| match block {
                    ContentBlock::ToolCall { name, .. } => Some(name.as_str()),
                    _ => None,
                });
                let Some(first) = calls.next() else {
                    return Ok(Step::Final(message_text(message)));
                };
                let allowed = |name: &str| {
                    name == "agent_send"
                        || quip_agent::executor::tool_effect(name) == EffectKind::ReadOnly
                };
                Step::Calls(allowed(first) && calls.all(allowed))
            }
            NodePayload::Message(message) if message.role == Role::User => Step::Other,
            NodePayload::UserShell(_) | NodePayload::CustomMessage { .. } => Step::Other,
            NodePayload::AgentMail { items } => {
                // An update that replies to the child's own open question
                // resumes the child's work rather than asking for a reply.
                let (mut asks, mut redirect) = (true, false);
                for item in items {
                    let mail = &item.item.mail;
                    redirect |= mail.kind == MailKind::Redirect;
                    asks &= mail.from == child.parent_id
                        && mail.to == child.id
                        && match mail.kind {
                            MailKind::Question => true,
                            MailKind::Update => !store.mail_replies_to_open_question(mail.id)?,
                            _ => false,
                        };
                }
                Step::Mail { asks, redirect }
            }
            _ => Step::Neutral,
        })
    }

    fn record(&mut self, step: Step) {
        match step {
            Step::Calls(allowed) => {
                self.worked |= !allowed;
                self.first = Some(false);
            }
            // A redirect is new work wherever the child reads it.
            Step::Mail { asks, redirect } => {
                self.worked |= redirect;
                self.first = Some(asks);
            }
            Step::Other => self.first = Some(false),
            Step::Final(_) | Step::Neutral => {}
        }
    }

    fn reply(&self) -> bool {
        self.first == Some(true) && !self.worked
    }
}

fn message_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            ContentBlock::TextBlob { preview, .. } => Some(preview.as_str()),
            _ => None,
        })
        .flat_map(|text| text.chars().chain(std::iter::once('\n')))
        .take(SUMMARY_CHARS)
        .collect()
}

fn runtime_error(error: StoreError) -> RuntimeError {
    RuntimeError::State(error.to_string())
}
