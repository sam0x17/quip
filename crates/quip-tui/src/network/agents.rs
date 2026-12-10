use super::{After, Pending, Update, Worker, freeze_template};
use crate::{TuiError, agents};
use quip_runtime::RuntimeError;
use quip_runtime::prompt::{PromptUpload, UserPrompt};
use quip_types::*;

const ACTIVITY_PAGE: u32 = 8;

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
        self.send_agent_mail(
            parent,
            AgentSendArgs {
                recipient: Some(session.id),
                kind: MailKind::Redirect,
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
            agents::Action::List(after) => {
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
                rows.extend(
                    records
                        .iter()
                        .filter(|record| record.parent_id == session.id)
                        .map(|record| {
                            let objective = record
                                .objective
                                .lines()
                                .next()
                                .unwrap_or_default()
                                .chars()
                                .take(240)
                                .collect::<String>();
                            format!(
                                "{} · {} · {}",
                                record.id,
                                agents::state_label(record.state),
                                objective
                            )
                        }),
                );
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
            }
            agents::Action::Inbox(after) => self.agent_inbox(session.id, after, None).await?,
            agents::Action::Sent(child, after) => {
                self.direct_child(session.id, child).await?;
                self.agent_inbox(child, after, Some(session.id)).await?;
            }
            agents::Action::Open(child) => {
                self.direct_child(session.id, child).await?;
                self.attach(child).await?;
            }
            agents::Action::Parent => {
                let parent = session
                    .parent_id
                    .ok_or_else(|| TuiError::Message("This chat has no parent.".into()))?;
                self.attach(parent).await?;
            }
            agents::Action::Send(args) => {
                self.send_agent_mail(session.id, args, draft.to_owned(), Vec::new())
                    .await?
            }
            agents::Action::Wake(child) => {
                self.direct_child(session.id, child).await?;
                let ServerResult::AgentCommand(_) = self
                    .ask(ClientAction::AgentCommand(Box::new(AgentControlRequest {
                        id: CommandId::new(),
                        session_id: session.id,
                        command: AgentUserCommand::Wake { agent_id: child },
                    })))
                    .await?
                else {
                    return Err(TuiError::Message("Unexpected agent wake response.".into()));
                };
                self.emit(Update::AgentNotice(format!(
                    "Updates between this chat and {child} start turns again."
                )))
                .await;
            }
        }
        Ok(())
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

    async fn direct_child(&mut self, parent: SessionId, child: AgentId) -> Result<(), TuiError> {
        match self.ask(ClientAction::GetAgent { agent_id: child }).await? {
            ServerResult::Agent(agent) if agent.id == child && agent.parent_id == parent => Ok(()),
            _ => Err(TuiError::Message(
                "Expected an agent delegated by this chat.".into(),
            )),
        }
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
            })
            .await?
        else {
            return Err(TuiError::Message("Unexpected agent inbox response.".into()));
        };
        let mut rows = items
            .iter()
            .filter(|item| from.is_none_or(|id| item.item.mail.from == id))
            .map(|item| {
                let message = &item.item.mail;
                let kind = match message.kind {
                    MailKind::Update => "update",
                    MailKind::Question => "question",
                    MailKind::Answer => "answer",
                    MailKind::Redirect => "guidance",
                    MailKind::Result => "result",
                    MailKind::Status => "status",
                    MailKind::Unknown => "message",
                };
                let origin = match item.context.as_ref().map(|context| context.origin) {
                    Some(AgentMailOrigin::User) => "User",
                    Some(AgentMailOrigin::Agent) => "Agent",
                    Some(AgentMailOrigin::System) => "Quip",
                    Some(AgentMailOrigin::Unknown) | None => "Mail",
                };
                let body: String = message.body.chars().take(1024).collect();
                let suffix = if body.len() < message.body.len() {
                    "…"
                } else {
                    ""
                };
                format!(
                    "{origin} {kind} from {} · {}\n{body}{suffix}",
                    message.from, message.id
                )
            })
            .collect::<Vec<_>>();
        if rows.is_empty() {
            rows.push("No agent mail on this page.".into());
        }
        if let Some(last) = items
            .last()
            .filter(|_| items.len() == ACTIVITY_PAGE as usize)
        {
            rows.push(match from {
                Some(_) => format!("Next page /agents sent {session} {}", last.item.sequence),
                None => format!("Next page /agents inbox {}", last.item.sequence),
            });
        }
        self.emit(Update::AgentNotice(rows.join("\n\n"))).await;
        Ok(())
    }
}
