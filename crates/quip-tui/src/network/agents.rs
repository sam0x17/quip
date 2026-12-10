use super::{After, Pending, Update, Worker, freeze_template};
use crate::{TuiError, agent_lines, agents};
use quip_runtime::RuntimeError;
use quip_runtime::prompt::{PromptUpload, UserPrompt};
use quip_types::*;
use std::collections::{HashMap, hash_map::Entry};

const ACTIVITY_PAGE: u32 = 8;
/// The most messages the activity view shows, and reads from each mailbox.
const ACTIVITY_ITEMS: u32 = 24;
/// The most direct agents a name is resolved among.
const CHILDREN: u32 = 64;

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

    /// A chat's name for a notice, or the start of its ID.
    pub(super) async fn chat_name(&mut self, id: SessionId) -> String {
        match self.ask(ClientAction::GetSession { session_id: id }).await {
            Ok(ServerResult::Session(session)) if !session.name.trim().is_empty() => session.name,
            _ => id.to_string().chars().take(8).collect(),
        }
    }

    /// Poll the attached chat's agent mail for its pending area on the
    /// tick. A failed poll changes nothing; an ephemeral chat has no mail.
    pub(super) async fn refresh_mailbox(&mut self, session_id: SessionId) {
        if self.private_scope.is_some() {
            return;
        }
        if let Ok(ServerResult::MailboxSummary(summary)) = self
            .ask(ClientAction::GetMailboxSummary { session_id })
            .await
            && self.mailbox.as_ref() != Some(&summary)
        {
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
    ) -> Result<(), TuiError> {
        match action {
            agents::Action::Help => self.emit(Update::AgentNotice(agents::HELP.into())).await,
            agents::Action::List(after) => self.agent_list(&session, after).await?,
            agents::Action::Inbox { all, before } => {
                let items = self
                    .inbox_page(session.id, !all, before, ACTIVITY_PAGE)
                    .await?;
                let mut rows = self.mail_rows(&items).await;
                if rows.is_empty() {
                    rows.push(if all {
                        "No agent mail on this page.".into()
                    } else {
                        "No unread agent mail. /agents inbox all shows read mail.".into()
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
                let (child, _) = self.resolve_child(session.id, &child).await?;
                self.agent_inbox(child.id, after, Some(session.id)).await?;
            }
            agents::Action::Activity(child) => {
                let children = match child {
                    Some(child) => vec![self.resolve_child(session.id, &child).await?],
                    None => self.children(session.id).await?,
                };
                self.agent_traffic(&session, &children).await?;
            }
            agents::Action::Open(child) => {
                let (child, _) = self.resolve_child(session.id, &child).await?;
                self.attach(child.id).await?;
            }
            agents::Action::Parent => {
                let parent = session
                    .parent_id
                    .ok_or_else(|| TuiError::Message("This chat has no parent.".into()))?;
                self.attach(parent).await?;
            }
            agents::Action::Mail { to, kind, body } => {
                let (child, _) = self.resolve_child(session.id, &to).await?;
                self.send_agent_mail(
                    session.id,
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
                let (child, name) = self.resolve_child(session.id, &child).await?;
                self.agent_command(session.id, AgentUserCommand::Wake { agent_id: child.id })
                    .await?;
                self.emit(Update::AgentNotice(format!(
                    "Updates between this chat and {name} start turns again, and mail to {name} can start a turn again."
                )))
                .await;
            }
            agents::Action::Pause { child, stop } => {
                let (child, name) = self.resolve_child(session.id, &child).await?;
                self.agent_command(
                    session.id,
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
                let (child, name) = self.resolve_child(session.id, &child).await?;
                self.agent_command(
                    session.id,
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
                let (child, name) = self.resolve_child(session.id, &child).await?;
                self.agent_command(
                    session.id,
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
                    Some(child) => self.resolve_child(session.id, &child).await?.0.id,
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
        }
        Ok(())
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

    /// This chat's direct agents with their names, oldest first.
    async fn children(
        &mut self,
        parent: SessionId,
    ) -> Result<Vec<(AgentRecord, String)>, TuiError> {
        let ServerResult::Agents(records) = self
            .ask(ClientAction::ListAgents {
                parent_id: parent,
                after: None,
                limit: CHILDREN,
            })
            .await?
        else {
            return Err(TuiError::Message("Unexpected agent list response.".into()));
        };
        let mut children = Vec::new();
        for record in records
            .into_iter()
            .filter(|record| record.parent_id == parent)
        {
            let name = self.chat_name(record.id).await;
            children.push((record, name));
        }
        Ok(children)
    }

    /// The direct agent of `parent` that `reference` names, with its name.
    async fn resolve_child(
        &mut self,
        parent: SessionId,
        reference: &agents::AgentRef,
    ) -> Result<(AgentRecord, String), TuiError> {
        if let Ok(id) = reference.0.trim().parse::<AgentId>() {
            return match self.ask(ClientAction::GetAgent { agent_id: id }).await? {
                ServerResult::Agent(agent) if agent.id == id && agent.parent_id == parent => {
                    let name = self.chat_name(id).await;
                    Ok((*agent, name))
                }
                _ => Err(TuiError::Message(
                    "Expected an agent delegated by this chat.".into(),
                )),
            };
        }
        let children = self.children(parent).await?;
        let named = children
            .iter()
            .map(|(record, name)| (record.id, name.clone()))
            .collect::<Vec<_>>();
        let (id, _) = agents::resolve(reference, &named).map_err(TuiError::Message)?;
        let id = *id;
        Ok(children
            .into_iter()
            .find(|(record, _)| record.id == id)
            .expect("resolved among the children"))
    }

    /// An answer from `/agents reply [agent] [mail-id] <answer>`. With
    /// neither an agent nor a question, Quip binds it to the chat's only
    /// open question, or says which questions are open.
    async fn reply(&mut self, session: &Session, text: &str) -> Result<AgentSendArgs, TuiError> {
        let answer = |recipient, reply_to, body: &str| AgentSendArgs {
            recipient,
            kind: MailKind::Answer,
            body: body.to_owned(),
            reply_to,
            attachments: Vec::new(),
        };
        let (first, rest) = agents::word(text.trim());
        if rest.is_empty() {
            return Ok(answer(None, None, text.trim()));
        }
        if let Ok(question) = first.parse::<MailId>() {
            return Ok(answer(None, Some(question), rest));
        }
        // The eight characters of a question's ID that the transcript shows.
        if first.len() == 8 && first.chars().all(|c| c.is_ascii_hexdigit()) {
            let open = self
                .inbox_page(session.id, false, None, 100)
                .await?
                .into_iter()
                .filter(|item| {
                    item.item.mail.kind == MailKind::Question
                        && !matches!(item.state, Some(MailState::Answered { .. }))
                        && item.item.mail.id.to_string().starts_with(first)
                })
                .collect::<Vec<_>>();
            if let [question] = open.as_slice() {
                return Ok(answer(None, Some(question.item.mail.id), rest));
            }
        }
        // An agent named exactly, then optionally its question's ID.
        let exact = match first.parse::<AgentId>() {
            Ok(id) => Some(id),
            Err(_) => self
                .children(session.id)
                .await?
                .into_iter()
                .find(|(_, name)| name.eq_ignore_ascii_case(first))
                .map(|(record, _)| record.id),
        };
        if let Some(child) = exact {
            let (second, body) = agents::word(rest);
            if let Ok(question) = second.parse::<MailId>()
                && !body.is_empty()
            {
                return Ok(answer(Some(child), Some(question), body));
            }
            return Ok(answer(Some(child), None, rest));
        }
        Ok(answer(None, None, text.trim()))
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

    /// `/agents`: each direct agent with its state, why it is paused,
    /// whether it is answering mail, unread mail each way and open
    /// questions between it and this chat.
    async fn agent_list(
        &mut self,
        session: &Session,
        after: Option<AgentId>,
    ) -> Result<(), TuiError> {
        let ServerResult::Agents(records) = self
            .ask(ClientAction::ListAgents {
                parent_id: session.id,
                after,
                limit: ACTIVITY_PAGE,
            })
            .await?
        else {
            return Err(TuiError::Message("Unexpected agent list response.".into()));
        };
        let mut rows = Vec::new();
        if let Some(agent) = &self.agent_card {
            rows.push(format!(
                "Current assignment · {}\n{}",
                agents::state_label(agent.state),
                agent.objective
            ));
        }
        let incoming = if records.is_empty() {
            Vec::new()
        } else {
            self.inbox_page(session.id, false, None, 100).await?
        };
        for record in records
            .iter()
            .filter(|record| record.parent_id == session.id)
        {
            let name = self.chat_name(record.id).await;
            let outgoing = self.inbox_page(record.id, false, None, 100).await?;
            let answering = self.answering_mail(record.id).await;
            // The whole ID: IDs made within a minute of each other share
            // their first characters.
            let mut columns = vec![
                name,
                record.id.to_string(),
                agent_lines::agent_state(record),
            ];
            if answering {
                columns.push("answering mail".into());
            }
            let to_it = outgoing
                .iter()
                .filter(|item| item.state.as_ref().is_some_and(MailState::unread))
                .count();
            let from_it = incoming
                .iter()
                .filter(|item| {
                    item.item.mail.from == record.id
                        && item.state.as_ref().is_some_and(MailState::unread)
                })
                .count();
            if to_it + from_it > 0 {
                columns.push(format!("unread: {to_it} to it, {from_it} from it"));
            }
            let open = |items: &[AgentInboxItem], from: SessionId| {
                items
                    .iter()
                    .filter(|item| {
                        item.item.mail.from == from
                            && item.item.mail.kind == MailKind::Question
                            && !matches!(
                                item.state,
                                Some(MailState::Answered { .. } | MailState::Undelivered { .. })
                            )
                    })
                    .count()
            };
            let questions = open(&incoming, record.id) + open(&outgoing, session.id);
            match questions {
                0 => {}
                1 => columns.push("1 open question".into()),
                count => columns.push(format!("{count} open questions")),
            }
            let objective = record
                .objective
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(240)
                .collect::<String>();
            rows.push(format!("{}\n{objective}", columns.join(" · ")));
        }
        if rows.is_empty() {
            rows.push("No agent activity on this page.".into());
        }
        if let Some(last) = records
            .last()
            .filter(|_| records.len() == ACTIVITY_PAGE as usize)
        {
            rows.push(format!("Next page /agents list {}", last.id));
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
