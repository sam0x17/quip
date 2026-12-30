use super::{After, Pending, Update, Worker, freeze_template};
use crate::{TuiError, agent_lines, agents};
use quip_runtime::RuntimeError;
use quip_runtime::prompt::{PromptUpload, UserPrompt};
use quip_types::*;
use std::collections::{HashMap, hash_map::Entry};
use std::time::Duration;

const ACTIVITY_PAGE: u32 = 8;
pub(super) const CANCEL_HINT: &str =
    "Paused agents can reply. /agents cancel NAME stops the agent and its children.";
/// The most messages the activity view shows, and reads from each mailbox.
const ACTIVITY_ITEMS: u32 = 24;
/// Bound name lookups across old assignments. Never act on a partial
/// match when the rest of the family might contain the same name.
const NAME_LIMIT: usize = 512;
/// Allow the daemon its ten seconds to verify the job ended, plus transport.
const STOP_WAIT: Duration = Duration::from_secs(12);
/// How many levels below a chat a name is looked for.
const LEVELS: usize = 8;
/// The most pages of one mailbox scanned for a message ID or agent counts.
pub(super) const MAIL_PAGES: usize = 20;

struct ChildPage {
    records: Vec<AgentRecord>,
    more: bool,
    capacity: Option<AdditionalAgents>,
}

fn capacity_line(capacity: AdditionalAgents) -> String {
    let total = capacity.including_queued;
    if total == 0 {
        return "No room for additional agents under current limits.".into();
    }
    let now = capacity.parallel_now.map_or_else(
        || "parallel capacity unknown".into(),
        |count| format!("{count} can run now"),
    );
    format!("Additional agents · {now} · {total} total including queued")
}

#[derive(Default)]
struct MailCounts {
    unread: usize,
    questions: usize,
}

fn named_job<'a>(
    running: &'a [JobRecord],
    word: &str,
    list_command: &str,
) -> Result<&'a JobRecord, TuiError> {
    let mut named = running.iter().filter(|job| agents::names_job(job.id, word));
    match (named.next(), named.next()) {
        (Some(job), None) => Ok(job),
        (None, _) => Err(TuiError::Message(format!(
            "No running background job is {word}. {list_command} lists them."
        ))),
        _ => Err(TuiError::Message(format!(
            "{word} names several jobs. Use more of its ID."
        ))),
    }
}

fn append_active_model(columns: &mut Vec<String>, child: &ActiveAgent) {
    columns.extend(child.model.iter().cloned());
    columns.extend(child.effort.iter().cloned());
    if let Some(tokens) = child.context_tokens.filter(|n| *n > 0) {
        columns.push(crate::app::render::footer_context_window(tokens));
    }
}

impl Worker {
    pub(super) async fn own_agent(
        &mut self,
        session: &Session,
    ) -> Result<Option<AgentCard>, TuiError> {
        if session.parent_id.is_none() {
            return Ok(None);
        }
        match self
            .ask(ClientAction::GetAgent {
                agent_id: session.id,
            })
            .await
        {
            Ok(ServerResult::Agent(agent))
                if agent.id == session.id && Some(agent.parent_id) == session.parent_id =>
            {
                Ok(Some(AgentCard {
                    objective: agent.objective.chars().take(512).collect(),
                    state: agent.state,
                    model: agent.model,
                    updated_at: agent.updated_at,
                }))
            }
            Err(TuiError::Runtime(RuntimeError::Remote(error)))
                if error.code == ErrorCode::NotFound =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
            _ => Err(TuiError::Message(
                "Unexpected agent assignment response.".into(),
            )),
        }
    }

    pub(super) async fn refresh_agent_card(&mut self, session: &Session) {
        if let Ok(agent) = self.own_agent(session).await
            && self.agent_card != agent
        {
            self.agent_card = agent.clone();
            self.emit(Update::AgentCard {
                session_id: session.id,
                agent,
            })
            .await;
        }
    }

    /// A chat's name for a notice, or the end of its ID that the terminal
    /// shows for mail.
    pub(super) async fn chat_name(&mut self, id: SessionId) -> String {
        self.verified_name(id)
            .await
            .unwrap_or_else(|_| agents::short(id))
    }

    /// A display fallback is unsafe for a command. The missing session
    /// could have the same name as the one we would otherwise select.
    async fn verified_name(&mut self, id: SessionId) -> Result<String, TuiError> {
        match self.ask(ClientAction::GetSession { session_id: id }).await {
            Ok(ServerResult::Session(session)) if session.id == id => {
                Ok(if session.name.trim().is_empty() {
                    agents::short(id)
                } else {
                    session.name
                })
            }
            _ => Err(TuiError::Message(
                "Could not verify all agent names. Retry or use the full agent ID.".into(),
            )),
        }
    }

    /// Poll the attached chat's agent mail for its pending area on the
    /// tick. A failed poll changes nothing; an ephemeral chat has no mail.
    pub(super) async fn refresh_mailbox(&mut self, session_id: SessionId) {
        self.refresh_mailbox_state(session_id, false).await;
    }

    /// The queue and the active card come from separate reads. Sample the
    /// queue first so a promotion between reads can only show up in both.
    pub(super) async fn refresh_mailbox_state(&mut self, session_id: SessionId, read_goal: bool) {
        let mut mail = if self.private_scope.is_none()
            && let Ok(ServerResult::MailboxSummary(summary)) = self
                .ask(ClientAction::GetMailboxSummary {
                    session_id,
                    gent_secrets: true,
                })
                .await
        {
            Some(summary)
        } else {
            None
        };
        let waiting = self.mailbox.as_ref().and_then(|m| m.waiting_goal);
        let lost_head =
            waiting.is_some() && mail.as_ref().is_some_and(|m| m.waiting_goal.is_none());
        // Publish the active card before retiring the waiting ID. Until
        // then /goal clear can still target exactly the goal the user saw.
        // A failed card read must not hide unrelated mail or lose that ID.
        if (read_goal || lost_head)
            && !self.refresh_goal_card(session_id).await
            && lost_head
            && let Some(summary) = &mut mail
        {
            summary.waiting_goal = waiting;
        }
        if let Some(summary) = mail
            && self.mailbox.as_ref() != Some(&summary)
        {
            // An unrelated summary change cannot rearm a consumed ticket.
            let previous = self.mailbox.as_ref().and_then(|m| m.gent_secret.as_ref());
            if previous != summary.gent_secret.as_ref() {
                self.gent_review = summary.gent_secret.as_ref().map(|review| review.id);
            }
            self.mailbox = Some(summary.clone());
            self.emit(Update::MailboxSummary {
                session_id,
                summary: Some(summary),
            })
            .await;
        }
    }

    pub(super) async fn attach_agent_guidance(
        &mut self,
        session: &Session,
        prompt: UserPrompt,
        expanded: Option<String>,
    ) -> Result<(), TuiError> {
        let Some(parent) = session.parent_id else {
            self.error(
                TuiError::Message("The chat has no parent assignment.".into()),
                Some(prompt.text),
            )
            .await;
            return Ok(());
        };
        let body = match freeze_template(&prompt, expanded.as_deref()) {
            Ok(body) => body.unwrap_or_else(|| prompt.text.clone()),
            Err(error) => {
                self.error(error, Some(prompt.text)).await;
                return Ok(());
            }
        };
        let files = UserPrompt::new(String::new(), prompt.attachments);
        let uploads = match files.prepare() {
            Ok((_, uploads)) => uploads,
            Err(error) => {
                self.error(error.into(), Some(prompt.text)).await;
                return Ok(());
            }
        };
        // Typing in a child's chat sends it an update; /agents follow-up is
        // the explicit way to give it a new task.
        self.send_agent_mail(
            parent,
            AgentSendArgs {
                recipient: Some(session.id),
                kind: MailKind::Update,
                body,
                reply_to: None,
                attachments: files
                    .attachments
                    .into_iter()
                    .map(|attachment| attachment.item.source)
                    .collect(),
            },
            prompt.text,
            uploads,
        )
        .await
    }

    pub(super) async fn agent_activity(
        &mut self,
        session: Session,
        action: agents::Action,
        draft: &str,
        ceiling: Option<AgentPermissions>,
    ) -> Result<(), TuiError> {
        match action {
            agents::Action::DecideModel { code, allow } => {
                let review = self
                    .mailbox
                    .as_ref()
                    .and_then(|summary| summary.child_model_review.as_ref())
                    .filter(|review| agents::short(review.id) == code)
                    .ok_or_else(|| {
                        TuiError::Message("No matching agent request in this chat.".into())
                    })?
                    .id;
                let result = self
                    .ask(ClientAction::AgentCommand(Box::new(AgentControlRequest {
                        id: CommandId::new(),
                        session_id: session.id,
                        command: AgentUserCommand::DecideModel { review, allow },
                    })))
                    .await?;
                if !matches!(result, ServerResult::ChildModelDecisionRecorded) {
                    return Err(TuiError::Message("Unexpected agent approval reply.".into()));
                }
                self.refresh_mailbox(session.id).await;
                self.emit(Update::AgentNotice(
                    if allow {
                        "Approved one agent."
                    } else {
                        "Agent request declined."
                    }
                    .into(),
                ))
                .await;
            }
            agents::Action::Help => self.emit(Update::AgentNotice(agents::HELP.into())).await,
            agents::Action::List(after) => self.agent_list(&session, after, ceiling, false).await?,
            agents::Action::History(after) => {
                self.agent_list(&session, after, ceiling, true).await?
            }
            agents::Action::Clear => {
                if self.private_scope.is_some() {
                    return Err(TuiError::Message(
                        "Only saved chats can clear their agent list.".into(),
                    ));
                }
                // A local reconnect may leave the main socket unbound. Use
                // a dedicated binding without disturbing pending reviews.
                let mut client =
                    super::inspection_reader(&self.paths, session.id, super::SideBinding::Saved)
                        .await
                        .ok_or_else(|| {
                            TuiError::Message(
                                "Could not open this saved chat to clear its agent list.".into(),
                            )
                        })?;
                let ServerResult::AgentListCleared(count) = super::exchange(
                    &mut client,
                    ClientAction::ClearAgentList {
                        parent_id: session.id,
                    },
                )
                .await?
                else {
                    return Err(TuiError::Message(
                        "Could not confirm the agent list was cleared. Check /agents.".into(),
                    ));
                };
                let message = match count {
                    0 => "No finished agents to clear.".into(),
                    1 => "Cleared 1 finished agent.".into(),
                    n => format!("Cleared {n} finished agents."),
                };
                self.emit(Update::AgentNotice(format!(
                    "{message} See /agents history for the full list."
                )))
                .await;
            }
            agents::Action::Inbox { all, before } => {
                let items = self
                    .inbox_page(session.id, !all, before, ACTIVITY_PAGE)
                    .await?;
                let mut rows = self.mail_rows(&items).await;
                if rows.is_empty() {
                    rows.push(if all {
                        "No agent mail on this page.".into()
                    } else {
                        "No unread agent mail or open questions. /agents inbox all shows read mail."
                            .into()
                    });
                }
                if let Some(last) = items
                    .last()
                    .filter(|_| items.len() == ACTIVITY_PAGE as usize)
                {
                    rows.push(format!(
                        "Next page /agents inbox {}{}",
                        if all { "all " } else { "" },
                        last.item.sequence
                    ));
                }
                self.emit(Update::AgentNotice(rows.join("\n\n"))).await;
            }
            agents::Action::Sent(child, after) => {
                let (child, _) = self.resolve_agent(session.id, &child).await?;
                self.agent_inbox(child.id, after, Some(child.parent_id))
                    .await?;
            }
            agents::Action::Activity(None) => {
                let children = self.children(session.id, NAME_LIMIT).await?;
                self.agent_traffic(&session, &children).await?;
            }
            agents::Action::Activity(Some(child)) => {
                let child = self.resolve_agent(session.id, &child).await?;
                // An agent further down is shown on its edge with its parent.
                let parent = if child.0.parent_id == session.id {
                    session.clone()
                } else {
                    match self
                        .ask(ClientAction::GetSession {
                            session_id: child.0.parent_id,
                        })
                        .await?
                    {
                        ServerResult::Session(parent) => parent,
                        _ => return Err(TuiError::Message("Unexpected session response.".into())),
                    }
                };
                self.agent_traffic(&parent, &[child]).await?;
            }
            agents::Action::Open(child) => {
                let (child, _) = self.resolve_agent(session.id, &child).await?;
                self.attach_agent(child.id).await?;
            }
            agents::Action::Parent => {
                let parent = session
                    .parent_id
                    .ok_or_else(|| TuiError::Message("This chat has no parent.".into()))?;
                self.attach_agent(parent).await?;
            }
            agents::Action::Mail { kind, text } => {
                let ((child, _), body) = self.resolve_leading(session.id, &text).await?;
                if body.is_empty() {
                    return Err(TuiError::Message(
                        "Enter a message to send to the agent.".into(),
                    ));
                }
                // The user writes as the agent's parent, which gets a quiet
                // note of it when that is not this chat.
                self.send_agent_mail(
                    child.parent_id,
                    AgentSendArgs {
                        recipient: Some(child.id),
                        kind,
                        body,
                        reply_to: None,
                        attachments: Vec::new(),
                    },
                    draft.to_owned(),
                    Vec::new(),
                )
                .await?;
            }
            agents::Action::Reply(text) => {
                let args = self.reply(&session, &text).await?;
                self.send_agent_mail(session.id, args, draft.to_owned(), Vec::new())
                    .await?;
            }
            agents::Action::Wake(child) => {
                let (child, name) = self.resolve_agent(session.id, &child).await?;
                self.agent_command(
                    child.parent_id,
                    AgentUserCommand::Wake { agent_id: child.id },
                )
                .await?;
                let parent = if child.parent_id == session.id {
                    "this chat".to_owned()
                } else {
                    self.chat_name(child.parent_id).await
                };
                self.emit(Update::AgentNotice(format!(
                    "Updates between {parent} and {name} start turns again, and mail to {name} can start a turn again."
                )))
                .await;
            }
            agents::Action::Pause { child, stop } => {
                let Some((child, name)) = self.control_target(session.id, &child).await? else {
                    return Ok(());
                };
                self.agent_command(
                    child.parent_id,
                    AgentUserCommand::Pause {
                        agent_id: child.id,
                        expected_revision: child.revision,
                        stop,
                    },
                )
                .await?;
                self.emit(Update::AgentNotice(if stop {
                    format!("Paused {name} and stopped its turn. It still answers mail in one turn.")
                } else {
                    format!(
                        "{name} pauses at its next boundary; started tools finish. It still answers mail in one turn."
                    )
                }))
                .await;
            }
            agents::Action::Resume(child) => {
                let Some((child, name)) = self.control_target(session.id, &child).await? else {
                    return Ok(());
                };
                self.agent_command(
                    child.parent_id,
                    AgentUserCommand::Resume {
                        agent_id: child.id,
                        expected_revision: child.revision,
                    },
                )
                .await?;
                self.emit(Update::AgentNotice(format!("Resumed {name}.")))
                    .await;
            }
            agents::Action::Cancel(child) => {
                let Some((child, name)) = self.control_target(session.id, &child).await? else {
                    return Ok(());
                };
                self.agent_command(
                    child.parent_id,
                    AgentUserCommand::Cancel {
                        agent_id: child.id,
                        expected_revision: child.revision,
                    },
                )
                .await?;
                self.emit(Update::AgentNotice(format!(
                    "Cancelled {name} and the agents it started."
                )))
                .await;
            }
            agents::Action::Reconcile {
                target,
                tool,
                succeeded,
            } => {
                let chat = match target {
                    Some(child) => self.resolve_agent(session.id, &child).await?.0.id,
                    None => session.id,
                };
                let unknown = self.unknown_tools(chat).await?;
                let tool = match tool {
                    Some(tool) => unknown
                        .into_iter()
                        .find(|unknown| unknown.id == tool)
                        .ok_or_else(|| {
                            TuiError::Message(format!(
                                "{tool} is not a tool call with an unknown outcome in this chat."
                            ))
                        })?,
                    None => match <[ToolInvocation; 1]>::try_from(unknown) {
                        Ok([only]) => only,
                        Err(unknown) if unknown.is_empty() => {
                            return Err(TuiError::Message(
                                "No tool call in this chat has an unknown outcome.".into(),
                            ));
                        }
                        Err(unknown) => {
                            let calls = unknown
                                .iter()
                                .map(|tool| format!("{} ({})", tool.id, tool.name))
                                .collect::<Vec<_>>();
                            return Err(TuiError::Message(format!(
                                "Several tool calls have unknown outcomes; name one: {}",
                                calls.join(", ")
                            )));
                        }
                    },
                };
                let ServerResult::Command(_) = self
                    .ask(ClientAction::Execute(Box::new(CommandRequest::new(
                        Command::ReconcileTool {
                            id: tool.id,
                            outcome: quip_runtime::reconciliation(succeeded),
                        },
                    ))))
                    .await?
                else {
                    return Err(TuiError::Message("Unexpected reconcile response.".into()));
                };
                self.emit(Update::AgentNotice(format!(
                    "Recorded that {} {} {}. Nothing resumed; resume the turn when you are ready.",
                    tool.name,
                    tool.id,
                    if succeeded { "succeeded" } else { "failed" }
                )))
                .await;
            }
            agents::Action::Jobs | agents::Action::ChatJobs => {
                let local = matches!(action, agents::Action::ChatJobs);
                let now = quip_runtime::now_ms();
                let mut rows = Vec::new();
                for job in self.running_jobs(local.then_some(session.id)).await? {
                    let chat = if local {
                        "this chat".into()
                    } else {
                        self.chat_name(job.session_id).await
                    };
                    rows.push(agent_lines::job_line(&job, &chat, now));
                }
                if rows.is_empty() {
                    rows.push(if local {
                        "No background commands are running in this chat.".into()
                    } else {
                        "No background commands are running.".into()
                    });
                } else if local {
                    if self.private_scope.is_none() {
                        if self.paths.is_remote() {
                            let command =
                                crate::reconnect_hint(self.connect_command.as_deref(), session.id);
                            rows.push(format!(
                                "/close leaves these jobs running. Reattach with\n{command}"
                            ));
                        } else {
                            rows.push(
                                "/close leaves these jobs running. Reattach with quip resume."
                                    .into(),
                            );
                        }
                    }
                    rows.push("/stop <job-id> stops one. /stop stops all in this chat.".into());
                } else {
                    rows.push("/jobs kill <job-id> stops one.".into());
                }
                self.emit(Update::AgentNotice(rows.join("\n"))).await;
            }
            agents::Action::StopChatJobs(word) => {
                self.stop_chat_jobs(session.id, word.as_deref()).await?;
            }
            agents::Action::KillJob(word) => {
                let running = self.running_jobs(None).await?;
                let job = named_job(&running, &word, "/jobs")?;
                let ServerResult::Jobs(ended) =
                    self.ask(ClientAction::KillJob { job_id: job.id }).await?
                else {
                    return Err(TuiError::Message("Unexpected job response.".into()));
                };
                let chat = self.chat_name(job.session_id).await;
                let state = ended.first().map_or(JobState::Unknown, |job| job.state);
                self.emit(Update::AgentNotice(match state {
                    JobState::Killed => format!(
                        "Killed job {}. {chat} hears that you killed it.",
                        agents::short(job.id)
                    ),
                    _ => format!(
                        "Job {} had already ended; {chat} hears how.",
                        agents::short(job.id)
                    ),
                }))
                .await;
            }
        }
        Ok(())
    }

    async fn running_jobs(
        &mut self,
        session_id: Option<SessionId>,
    ) -> Result<Vec<JobRecord>, TuiError> {
        match self.ask(ClientAction::ListJobs { session_id }).await? {
            ServerResult::Jobs(mut jobs) => {
                // KillJob takes only an ID. Check the scope locally too.
                jobs.retain(|job| {
                    job.state == JobState::Running
                        && session_id.is_none_or(|id| job.session_id == id)
                });
                Ok(jobs)
            }
            _ => Err(TuiError::Message("Unexpected job list response.".into())),
        }
    }

    /// Stop the jobs in one snapshot. A second command may start while
    /// the daemon waits for a process to exit.
    async fn stop_chat_jobs(
        &mut self,
        session: SessionId,
        word: Option<&str>,
    ) -> Result<(), TuiError> {
        let running = self.running_jobs(Some(session)).await?;
        let jobs = match word {
            Some(word) => std::slice::from_ref(named_job(&running, word, "/ps")?),
            None => &running,
        };
        let mut rows = Vec::new();
        if jobs.is_empty() {
            rows.push("No background commands are running in this chat.".into());
        }
        for job in jobs {
            let id = agents::short(job.id);
            let state = match self
                .ask_within(ClientAction::KillJob { job_id: job.id }, STOP_WAIT)
                .await
            {
                Ok(ServerResult::Jobs(ended)) => ended
                    .iter()
                    .find(|end| end.id == job.id && end.session_id == session)
                    .map(|end| end.state),
                Ok(_) => None,
                Err(error) => {
                    let reason = match error {
                        TuiError::Runtime(RuntimeError::Remote(remote))
                            if remote.code == ErrorCode::InvalidRequest =>
                        {
                            remote.message
                        }
                        _ => self.said(&error).await,
                    };
                    rows.push(format!("Could not confirm that job {id} stopped. {reason}"));
                    continue;
                }
            };
            rows.push(match state {
                Some(JobState::Killed) => format!("Stopped job {id}."),
                Some(JobState::Exited | JobState::TimedOut) => format!("Job {id} already ended."),
                _ => format!("Could not confirm that job {id} stopped. Check /ps."),
            });
        }
        self.emit(Update::AgentNotice(rows.join("\n"))).await;
        Ok(())
    }

    /// A closed assignment has no pause, resume or cancel transition. Keep
    /// the outcome in the transcript instead of restoring a rejected command.
    async fn control_target(
        &mut self,
        chat: SessionId,
        reference: &agents::AgentRef,
    ) -> Result<Option<(AgentRecord, String)>, TuiError> {
        let (child, name) = self.resolve_agent(chat, reference).await?;
        if child.state.is_terminal() {
            let state = agents::state_label(child.state);
            self.emit(Update::AgentNotice(format!(
                "{name}’s assignment is already {state}."
            )))
            .await;
            return Ok(None);
        }
        Ok(Some((child, name)))
    }

    async fn agent_command(
        &mut self,
        session_id: SessionId,
        command: AgentUserCommand,
    ) -> Result<(), TuiError> {
        match self
            .ask(ClientAction::AgentCommand(Box::new(AgentControlRequest {
                id: CommandId::new(),
                session_id,
                command,
            })))
            .await?
        {
            ServerResult::AgentCommand(_) => Ok(()),
            _ => Err(TuiError::Message(
                "Unexpected agent command response.".into(),
            )),
        }
    }

    /// A short page can be a byte limit. Read to an empty page or one
    /// record past the requested limit, keeping the daemon's ID cursor.
    async fn child_records(
        &mut self,
        parent: SessionId,
        mut after: Option<AgentId>,
        limit: usize,
        include_capacity: bool,
        visible_only: bool,
    ) -> Result<ChildPage, TuiError> {
        let mut records = Vec::new();
        let mut capacity = None;
        loop {
            let count = (limit + 1 - records.len()).min(64) as u32;
            let include_capacity = include_capacity && after.is_none();
            let mut page = match self
                .ask(ClientAction::ListAgents {
                    parent_id: parent,
                    after,
                    limit: count,
                    include_capacity,
                    visible_only,
                })
                .await?
            {
                ServerResult::Agents(page) => page,
                ServerResult::AgentsWithCapacity {
                    agents,
                    additional_agents,
                } if include_capacity => {
                    capacity = Some(additional_agents);
                    agents
                }
                _ => return Err(TuiError::Message("Unexpected agent list response.".into())),
            };
            let Some(last) = page.last() else {
                return Ok(ChildPage {
                    records,
                    more: false,
                    capacity,
                });
            };
            if page.len() > count as usize
                || page.iter().any(|child| {
                    child.parent_id != parent || after.is_some_and(|id| child.id <= id)
                })
            {
                return Err(TuiError::Message("Unexpected agent list page.".into()));
            }
            after = Some(last.id);
            records.append(&mut page);
            if records.len() > limit {
                records.truncate(limit);
                return Ok(ChildPage {
                    records,
                    more: true,
                    capacity,
                });
            }
        }
    }

    /// This chat's direct agents with their names, oldest first.
    async fn children(
        &mut self,
        parent: SessionId,
        remaining: usize,
    ) -> Result<Vec<(AgentRecord, String)>, TuiError> {
        let ChildPage { records, more, .. } = self
            .child_records(parent, None, remaining, false, false)
            .await?;
        if more {
            return Err(TuiError::Message(
                "Too many assignments to match a name safely. Use the full agent ID from /agents history."
                    .into(),
            ));
        }
        let mut children = Vec::new();
        for record in records {
            let name = self.verified_name(record.id).await?;
            children.push((record, name));
        }
        Ok(children)
    }

    /// The agent below `chat` that `reference` names, with its name: a
    /// direct agent of `chat` first, then one level further down at a time.
    async fn resolve_agent(
        &mut self,
        chat: SessionId,
        reference: &agents::AgentRef,
    ) -> Result<(AgentRecord, String), TuiError> {
        if let Ok(id) = reference.0.trim().parse::<AgentId>() {
            return self.below(chat, id).await;
        }
        self.search(chat, |named| {
            agents::resolve(reference, named).map(|found| found.map(|(id, _)| (*id, ())))
        })
        .await?
        .map(|(found, ())| found)
        .ok_or_else(|| not_named(reference.0.trim()))
    }

    /// The agent below `chat` named at the start of `text`, as
    /// [`agents::resolve_leading`] reads it level by level, and the rest of
    /// `text`.
    async fn resolve_leading(
        &mut self,
        chat: SessionId,
        text: &str,
    ) -> Result<((AgentRecord, String), String), TuiError> {
        let (first, rest) = agents::word(text.trim());
        if let Ok(id) = first.parse::<AgentId>() {
            return Ok((self.below(chat, id).await?, rest.to_owned()));
        }
        self.search(chat, |named| {
            agents::resolve_leading(text, named, agents::Naming::Prefix)
                .map(|found| found.map(|((id, _), rest)| (*id, rest.to_owned())))
        })
        .await?
        .ok_or_else(|| not_named(first))
    }

    /// The agent `id` with its name, when it is below `chat`.
    async fn below(
        &mut self,
        chat: SessionId,
        id: AgentId,
    ) -> Result<(AgentRecord, String), TuiError> {
        let not_below = || TuiError::Message("Expected an agent below this chat.".into());
        let Some(agent) = self.agent(id).await? else {
            return Err(not_below());
        };
        let mut parent = agent.parent_id;
        for _ in 0..LEVELS {
            if parent == chat {
                let name = self.chat_name(id).await;
                return Ok((agent, name));
            }
            match self.agent(parent).await? {
                Some(above) => parent = above.parent_id,
                None => break,
            }
        }
        Err(not_below())
    }

    /// The agent record of `id`, or `None` for a chat that is not an agent.
    async fn agent(&mut self, id: AgentId) -> Result<Option<AgentRecord>, TuiError> {
        match self.ask(ClientAction::GetAgent { agent_id: id }).await {
            Ok(ServerResult::Agent(agent)) if agent.id == id => Ok(Some(*agent)),
            Err(TuiError::Runtime(RuntimeError::Remote(error)))
                if error.code == ErrorCode::NotFound =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
            Ok(_) => Err(TuiError::Message("Unexpected agent response.".into())),
        }
    }

    /// The first agent below `chat` that `pick` names, nearest level first,
    /// with what `pick` returned beside it.
    async fn search<T>(
        &mut self,
        chat: SessionId,
        mut pick: impl FnMut(&[(AgentId, String)]) -> Result<Option<(AgentId, T)>, String>,
    ) -> Result<Option<((AgentRecord, String), T)>, TuiError> {
        let mut level = vec![chat];
        let mut remaining = NAME_LIMIT;
        for _ in 0..LEVELS {
            let mut agents = Vec::new();
            for parent in level {
                let entries = self.children(parent, remaining).await?;
                remaining -= entries.len();
                agents.extend(entries);
            }
            if agents.is_empty() {
                break;
            }
            let named = agents
                .iter()
                .map(|(record, name)| (record.id, name.clone()))
                .collect::<Vec<_>>();
            if let Some((id, value)) = pick(&named).map_err(TuiError::Message)? {
                let found = agents
                    .into_iter()
                    .find(|(record, _)| record.id == id)
                    .expect("picked among the level");
                return Ok(Some((found, value)));
            }
            level = agents.iter().map(|(record, _)| record.id).collect();
        }
        Ok(None)
    }

    /// An answer from `/agents reply [agent] [mail-id] <answer>`. With
    /// neither an agent nor a question, Quip binds it to the chat's only
    /// open question, or says which questions are open. A word that looks
    /// like a message ID always names one: an answer is never sent unbound
    /// because the ID named nothing.
    async fn reply(&mut self, session: &Session, text: &str) -> Result<AgentSendArgs, TuiError> {
        let answer = |recipient, reply_to, body: &str| AgentSendArgs {
            recipient,
            kind: MailKind::Answer,
            body: body.to_owned(),
            reply_to,
            attachments: Vec::new(),
        };
        let text = text.trim();
        let (first, rest) = agents::word(text);
        if rest.is_empty() {
            return Ok(answer(None, None, text));
        }
        if let Ok(question) = first.parse::<MailId>() {
            return Ok(answer(None, Some(question), rest));
        }
        // The eight characters of a message's ID that Quip shows, or more
        // of it. The daemon refuses an answer to anything but an open
        // question, naming the first answer when there is one.
        if agents::mail_id_like(first) {
            return match self.mail_named(session.id, None, first).await? {
                Some(question) => Ok(answer(None, Some(question), rest)),
                None => Err(TuiError::Message(format!(
                    "No agent mail to this chat has the ID {first}. To answer with text that starts with it, name the agent first: /agents reply <agent> <answer>."
                ))),
            };
        }
        // An agent named in full, then optionally its question's ID.
        let named = self
            .children(session.id, NAME_LIMIT)
            .await?
            .into_iter()
            .map(|(record, name)| (record.id, name))
            .collect::<Vec<_>>();
        let Some(((child, name), rest)) =
            agents::resolve_leading(text, &named, agents::Naming::Whole)
                .map_err(TuiError::Message)?
        else {
            return Ok(answer(None, None, text));
        };
        if rest.is_empty() {
            return Err(TuiError::Message(format!(
                "Enter an answer for {name} after its name."
            )));
        }
        let (second, body) = agents::word(rest);
        if !body.is_empty() {
            if let Ok(question) = second.parse::<MailId>() {
                return Ok(answer(Some(*child), Some(question), body));
            }
            if agents::mail_id_like(second)
                && let Some(question) = self.mail_named(session.id, Some(*child), second).await?
            {
                return Ok(answer(Some(*child), Some(question), body));
            }
        }
        Ok(answer(Some(*child), None, rest))
    }

    /// The message to `chat`, from `from` when given, that `word` names by
    /// the start or the end of its ID, searching the whole mailbox newest
    /// first. An error when it names several.
    async fn mail_named(
        &mut self,
        chat: SessionId,
        from: Option<SessionId>,
        word: &str,
    ) -> Result<Option<MailId>, TuiError> {
        let mut found = Vec::new();
        let complete = self
            .scan_inbox(chat, false, |item| {
                let mail = &item.item.mail;
                if from.is_none_or(|from| mail.from == from) && agents::names_mail(mail.id, word) {
                    found.push(mail.id);
                }
            })
            .await?;
        if !complete {
            return Err(TuiError::Message(
                "Inbox too large to check this short ID. Use the full message ID.".into(),
            ));
        }
        match found.as_slice() {
            [] => Ok(None),
            [only] => Ok(Some(*only)),
            several => Err(TuiError::Message(format!(
                "{word} names several messages: {}. Use more of the ID.",
                several
                    .iter()
                    .map(agents::short)
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }

    /// One page of this chat's mailbox, newest first.
    async fn inbox_page(
        &mut self,
        session_id: SessionId,
        unread_only: bool,
        before: Option<MailSequence>,
        limit: u32,
    ) -> Result<Vec<AgentInboxItem>, TuiError> {
        match self
            .ask(ClientAction::ReadAgentInbox {
                session_id,
                after: 0,
                limit,
                unread_only,
                newest_first: true,
                before,
            })
            .await?
        {
            ServerResult::AgentInbox(items) => Ok(items),
            _ => Err(TuiError::Message("Unexpected agent inbox response.".into())),
        }
    }

    /// Names for the parties of `items` that `names` lacks, asking once per
    /// chat.
    async fn names(
        &mut self,
        items: &[AgentInboxItem],
        mut names: HashMap<SessionId, String>,
    ) -> HashMap<SessionId, String> {
        for item in items {
            for id in [item.item.mail.from, item.item.mail.to] {
                if let Entry::Vacant(slot) = names.entry(id) {
                    slot.insert(self.chat_name(id).await);
                }
            }
        }
        names
    }

    async fn mail_rows(&mut self, items: &[AgentInboxItem]) -> Vec<String> {
        let names = self.names(items, HashMap::new()).await;
        items
            .iter()
            .map(|item| {
                let message = &item.item.mail;
                let body: String = message.body.chars().take(1024).collect();
                let suffix = if body.len() < message.body.len() {
                    "…"
                } else {
                    ""
                };
                let mut title = format!(
                    "{} {} from {} · {}",
                    agent_lines::origin_label(item.context.as_ref().map(|context| context.origin)),
                    agent_lines::kind_label(message.kind),
                    names[&message.from],
                    agents::short(message.id)
                );
                if let Some(state) = &item.state {
                    title.push_str(" · ");
                    title.push_str(&agent_lines::state_label(state));
                }
                format!("{title}\n{body}{suffix}")
            })
            .collect()
    }

    /// Count only mail between the chats shown on this page. An unread
    /// inbox query includes questions still owed even after a model read them.
    /// Return no counts if the page budget runs out before the mailbox ends.
    async fn mail_counts(
        &mut self,
        recipient: SessionId,
        senders: impl IntoIterator<Item = SessionId>,
        completed: Option<EventSequence>,
    ) -> Result<Option<HashMap<SessionId, MailCounts>>, TuiError> {
        let mut counts: HashMap<_, _> = senders
            .into_iter()
            .map(|id| (id, MailCounts::default()))
            .collect();
        if counts.is_empty() {
            return Ok(Some(counts));
        }
        let complete = self
            .scan_inbox(recipient, true, |item| {
                let mail = &item.item.mail;
                let Some(count) = counts.get_mut(&mail.from) else {
                    return;
                };
                if item.state.as_ref().is_some_and(MailState::unread) {
                    count.unread += 1;
                }
                // A closed assignment keeps unread mail, but only an
                // explicit follow-up for that assignment still needs a reply.
                if mail.kind == MailKind::Question
                    && completed.is_none_or(|assignment| {
                        item.context
                            .as_ref()
                            .and_then(|context| context.reopened_assignment)
                            == Some(assignment)
                    })
                    && !matches!(
                        item.state,
                        Some(MailState::Answered { .. } | MailState::Undelivered { .. })
                    )
                {
                    count.questions += 1;
                }
            })
            .await?;
        Ok(complete.then_some(counts))
    }

    /// A byte limit can end a page early, even with older mail left.
    /// Only a complete scan proves the counts or that a short ID is unique.
    async fn scan_inbox(
        &mut self,
        recipient: SessionId,
        unread_only: bool,
        mut visit: impl FnMut(AgentInboxItem),
    ) -> Result<bool, TuiError> {
        let mut before = None;
        for _ in 0..MAIL_PAGES {
            let page = self.inbox_page(recipient, unread_only, before, 100).await?;
            if page.is_empty() {
                return Ok(true);
            }
            for item in page {
                let sequence = item.item.sequence;
                if item.item.mail.to != recipient
                    || sequence == 0
                    || before.is_some_and(|end| sequence >= end)
                {
                    return Err(TuiError::Message("Unexpected agent inbox page.".into()));
                }
                before = Some(sequence);
                visit(item);
            }
            if before == Some(1) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// `/agents`: each direct agent with its state, why it is paused,
    /// whether it is answering mail, unread mail each way and open
    /// questions between it and this chat.
    ///
    /// `ceiling` is the agent permissions in the settings, when the
    /// terminal could read them: each child's row shows what it can use
    /// now, its cap within them.
    async fn agent_list(
        &mut self,
        session: &Session,
        after: Option<AgentId>,
        ceiling: Option<AgentPermissions>,
        show_cleared: bool,
    ) -> Result<(), TuiError> {
        let ChildPage {
            records,
            more,
            capacity,
        } = self
            .child_records(
                session.id,
                after,
                ACTIVITY_PAGE as usize,
                self.private_scope.is_none(),
                !show_cleared && self.private_scope.is_none(),
            )
            .await?;
        let mut rows = Vec::new();
        if let Some(agent) = &self.agent_card {
            rows.push(format!(
                "{} · {}\n{}",
                if agent.state.is_terminal() {
                    "Previous assignment"
                } else {
                    "Current assignment"
                },
                agents::state_label(agent.state),
                agent.objective
            ));
        }
        // The first page can predate all current assignments. Surface
        // workers on later pages without disturbing the history cursor.
        if after.is_none() && more {
            let ServerResult::MailboxSummary(summary) = self
                .ask(ClientAction::GetMailboxSummary {
                    gent_secrets: false,
                    session_id: session.id,
                })
                .await?
            else {
                return Err(TuiError::Message("Unexpected mailbox response.".into()));
            };
            for child in summary.active_agents {
                if !child.state.is_terminal() && !records.iter().any(|r| r.id == child.agent_id) {
                    let mut columns = vec![
                        child.name.clone(),
                        child.agent_id.to_string(),
                        agents::state_label(child.state).into(),
                    ];
                    append_active_model(&mut columns, &child);
                    rows.push(columns.join(" · "));
                }
            }
        }
        let children = records
            .iter()
            .filter(|record| record.parent_id == session.id);
        let incoming = self
            .mail_counts(session.id, children.clone().map(|record| record.id), None)
            .await?;
        // Separate results on this page without changing the server's
        // cursor order or losing access to finished children by name.
        let mut history = Vec::new();
        for record in children {
            let name = self.chat_name(record.id).await;
            let outgoing = if incoming.is_some() {
                self.mail_counts(
                    record.id,
                    [session.id],
                    (record.state == AgentState::Complete).then_some(record.assignment_event),
                )
                .await?
            } else {
                None
            };
            let answering = self.answering_mail(record.id).await;
            // The whole ID: IDs made within a minute of each other share
            // their first characters.
            let mut columns = vec![
                name,
                record.id.to_string(),
                agent_lines::agent_state(record),
            ];
            // Reuse the live panel snapshot without another remote request.
            if !record.state.is_terminal()
                && let Some(current) = self.mailbox.as_ref().and_then(|summary| {
                    summary.active_agents.iter().find(|child| {
                        child.agent_id == record.id
                            && child.assignment_event == Some(record.assignment_event)
                    })
                })
            {
                append_active_model(&mut columns, current);
            }
            columns.extend(agents::permissions_label(record.permissions, ceiling));
            if answering {
                columns.push("answering mail".into());
            }
            if let (Some(incoming), Some(outgoing)) = (&incoming, outgoing) {
                let from = &incoming[&record.id];
                let to = &outgoing[&session.id];
                if to.unread + from.unread > 0 {
                    columns.push(format!(
                        "unread: {} to it, {} from it",
                        to.unread, from.unread
                    ));
                }
                // An answer can no longer reach a cancelled asker.
                if record.state != AgentState::Cancelled {
                    match from.questions + to.questions {
                        0 => {}
                        1 => columns.push("1 open question".into()),
                        count => columns.push(format!("{count} open questions")),
                    }
                }
            } else {
                columns.push("inbox too large to count".into());
            }
            let objective = record
                .objective
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(240)
                .collect::<String>();
            let row = format!("{}\n{objective}", columns.join(" · "));
            if record.state.is_terminal() {
                history.push(row);
            } else {
                rows.push(row);
            }
        }
        if !history.is_empty() {
            rows.push("Agent history".into());
            rows.extend(history);
        }
        if rows.is_empty() {
            rows.push("No agent activity on this page.".into());
        }
        if let Some(capacity) = capacity {
            let line = if ceiling.is_some_and(|permissions| !permissions.spawn) {
                "Starting agents is disabled in settings.".into()
            } else {
                capacity_line(capacity)
            };
            rows.insert(0, line);
        }
        // Later pages can contain paused children absent from the live summary.
        if more || records.iter().any(|child| !child.state.is_terminal()) {
            rows.push(CANCEL_HINT.into());
        }
        if let Some(last) = records.last().filter(|_| more) {
            let command = if show_cleared { "history" } else { "list" };
            rows.push(format!("Next page /agents {command} {}", last.id));
        }
        self.emit(Update::AgentNotice(rows.join("\n"))).await;
        Ok(())
    }

    /// Whether the agent's live turn is a one-turn answer run.
    async fn answering_mail(&mut self, agent: AgentId) -> bool {
        let Ok(ServerResult::ActiveRun(Some(run))) = self
            .ask(ClientAction::GetActiveRun { session_id: agent })
            .await
        else {
            return false;
        };
        if !matches!(run.state, RunState::Running | RunState::Waiting) {
            return false;
        }
        matches!(
            self.ask(ClientAction::GetRunOrigin { run_id: run.id }).await,
            Ok(ServerResult::RunOrigin(Some(origin))) if origin.kind == AgentTurnKind::Answer
        )
    }

    /// `/agents activity`: mail on this chat's edges with `children` in both
    /// directions, oldest first, including what the user wrote and Quip's
    /// status mail, with each message's state.
    async fn agent_traffic(
        &mut self,
        session: &Session,
        children: &[(AgentRecord, String)],
    ) -> Result<(), TuiError> {
        let edge = |id: SessionId| children.iter().any(|(record, _)| record.id == id);
        let mut items = self
            .inbox_page(session.id, false, None, ACTIVITY_ITEMS)
            .await?
            .into_iter()
            .filter(|item| edge(item.item.mail.from))
            .collect::<Vec<_>>();
        for (record, _) in children.iter().take(ACTIVITY_PAGE as usize) {
            items.extend(
                self.inbox_page(record.id, false, None, ACTIVITY_ITEMS)
                    .await?
                    .into_iter()
                    .filter(|item| item.item.mail.from == session.id),
            );
        }
        items.sort_by_key(|item| (item.accepted_at.unwrap_or_default(), item.item.sequence));
        let skip = items.len().saturating_sub(ACTIVITY_ITEMS as usize);
        let items = items.split_off(skip);
        let mut known = children
            .iter()
            .map(|(record, name)| (record.id, name.clone()))
            .collect::<HashMap<_, _>>();
        let this = if session.name.trim().is_empty() {
            "This chat".to_owned()
        } else {
            session.name.clone()
        };
        known.insert(session.id, this);
        let names = self.names(&items, known).await;
        let mut rows = items
            .iter()
            .map(|item| agent_lines::traffic_line(item, session.id, &names))
            .collect::<Vec<_>>();
        if rows.is_empty() {
            rows.push("No mail between this chat and its agents yet.".into());
        }
        self.emit(Update::AgentNotice(rows.join("\n"))).await;
        Ok(())
    }

    /// The chat's tool calls whose outcome is unknown, oldest run first.
    async fn unknown_tools(&mut self, chat: SessionId) -> Result<Vec<ToolInvocation>, TuiError> {
        const PAGE: u32 = 100;
        let mut unknown = Vec::new();
        let mut after = None;
        loop {
            let ServerResult::Runs(runs) = self
                .ask(ClientAction::ListRuns {
                    session_id: Some(chat),
                    after,
                    limit: PAGE,
                })
                .await?
            else {
                return Err(TuiError::Message("Unexpected run list response.".into()));
            };
            for run in &runs {
                let mut tool_after = None;
                loop {
                    let ServerResult::Tools(tools) = self
                        .ask(ClientAction::ListRunTools {
                            run_id: run.id,
                            after: tool_after,
                            limit: PAGE,
                        })
                        .await?
                    else {
                        return Err(TuiError::Message("Unexpected tool list response.".into()));
                    };
                    unknown.extend(
                        tools
                            .iter()
                            .filter(|tool| tool.state == ToolState::OutcomeUnknown)
                            .cloned(),
                    );
                    if tools.len() < PAGE as usize {
                        break;
                    }
                    tool_after = tools.last().map(|tool| tool.id);
                }
            }
            if runs.len() < PAGE as usize {
                break;
            }
            after = runs.last().map(|run| run.id);
        }
        Ok(unknown)
    }

    pub(super) async fn send_agent_mail(
        &mut self,
        session_id: SessionId,
        args: AgentSendArgs,
        draft: String,
        uploads: Vec<PromptUpload>,
    ) -> Result<(), TuiError> {
        if args.body.len() > 64 * 1024 {
            self.error(
                TuiError::Message("Agent mail is limited to 64 KiB.".into()),
                Some(draft),
            )
            .await;
            return Ok(());
        }
        self.pending = Some(
            Pending {
                action: ClientAction::AgentCommand(Box::new(AgentControlRequest {
                    id: CommandId::new(),
                    session_id,
                    command: AgentUserCommand::Send(Box::new(args)),
                })),
                after: After::Agent {
                    draft,
                    uncertain: false,
                },
            }
            .with_uploads(uploads.into()),
        );
        self.finish_pending().await
    }

    async fn agent_inbox(
        &mut self,
        session: SessionId,
        after: MailSequence,
        from: Option<SessionId>,
    ) -> Result<(), TuiError> {
        let ServerResult::AgentInbox(items) = self
            .ask(ClientAction::ReadAgentInbox {
                session_id: session,
                after,
                limit: ACTIVITY_PAGE,
                unread_only: false,
                newest_first: false,
                before: None,
            })
            .await?
        else {
            return Err(TuiError::Message("Unexpected agent inbox response.".into()));
        };
        let shown = items
            .iter()
            .filter(|item| from.is_none_or(|id| item.item.mail.from == id))
            .cloned()
            .collect::<Vec<_>>();
        let mut rows = self.mail_rows(&shown).await;
        if rows.is_empty() {
            rows.push("No agent mail on this page.".into());
        }
        if let Some(last) = items
            .last()
            .filter(|_| items.len() == ACTIVITY_PAGE as usize)
        {
            rows.push(format!(
                "Next page /agents sent {session} {}",
                last.item.sequence
            ));
        }
        self.emit(Update::AgentNotice(rows.join("\n\n"))).await;
        Ok(())
    }
}

/// The refusal for a name that matches no agent below the chat.
fn not_named(name: &str) -> TuiError {
    TuiError::Message(format!("No agent below this chat is named {name}."))
}
