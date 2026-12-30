use super::{
    After, GOAL_REFRESH_INTERVAL, Pending, QueueTarget, Update, UserPrompt, Worker, prompt_pending,
    queue_pending, queues_for_goal,
};
use crate::{TuiError, goal};
use quip_runtime::RuntimeError;
use quip_types::{
    Branch, ClientAction, Command, CommandId, CommandRequest, ErrorCode, GoalId, GoalRequest,
    GoalTarget, GoalUserCommand, GoalView, QueuedInputKind, RunId, RunLease, ServerResult, Session,
    SessionId,
};
use std::time::Instant;

/// The goal may start an attempt between a mailbox snapshot and a
/// successful clear. Only the goal ID is known while it is waiting.
#[derive(Clone, Copy)]
pub(super) enum StopBoundary {
    Immediate,
    AfterTool(Option<RunLease>),
}

const LIST_LIMIT: u32 = 12;
/// How many times a pause or cancel goes again to a goal that moved on.
const STOP_REFRESHES: u32 = 4;
const NO_ACTIVE: &str = "No active goal. Use /goal list or /goal <objective>.";

pub(super) fn matches_held_turn(request: &CommandRequest, reply: &ServerResult) -> bool {
    let Command::BeginTurn {
        id,
        session_id,
        branch_id,
        ..
    } = &request.command
    else {
        return false;
    };
    matches!(reply, ServerResult::Command(receipt) if receipt.command_id == request.id
        && matches!(&receipt.result, quip_types::CommandResult::Run(run)
            if run.id == *id && run.session_id == *session_id && run.branch_id == *branch_id))
}

/// Queue receipts do not specify the promoted slot. Never bind a
/// deferred pause to a different goal that has since taken that slot.
pub(super) fn promoted(
    request: &GoalRequest,
    card: Option<&quip_types::GoalCard>,
) -> Option<GoalId> {
    card.filter(|card| {
        matches!(
            card.status,
            quip_types::GoalStatusKind::Running | quip_types::GoalStatusKind::Waiting
        )
    })
    .and_then(|card| card.id)
    .filter(|id| *id == GoalId(request.id.0))
}

/// The first prompt on a saved root can arrive before its first goal
/// card. Freeze any expansion now, and delay uploads and the mutation
/// until the owner is known.
pub(super) struct OpeningPrompt {
    pub(super) session: Session,
    pub(super) branch: Branch,
    pub(super) prompt: UserPrompt,
    pub(super) expanded: Option<String>,
    pub(super) kind: QueuedInputKind,
}

impl Worker {
    pub(super) async fn stage_opening_prompt(&mut self, opening: OpeningPrompt) {
        let Some(card) = &self.goal_card else {
            // Use the same retry path as an ordinary prompt, including
            // across a daemon update or a lost SSH connection.
            self.pending = Some(Pending {
                action: ClientAction::GetGoalCard {
                    session_id: opening.session.id,
                },
                after: After::OpeningPrompt(Box::new(opening)),
            });
            return;
        };
        let OpeningPrompt {
            session,
            branch,
            prompt,
            expanded,
            kind,
        } = opening;
        let pending = if let Some(card) = card
            && queues_for_goal(card.status, kind, false)
        {
            match card.id {
                Some(id) => queue_pending(
                    session.id,
                    branch.id,
                    QueueTarget::Goal(id),
                    kind,
                    &prompt,
                    expanded.as_deref(),
                ),
                None => Err(TuiError::Message(
                    "Goal ID unavailable. Your draft is preserved.".into(),
                )),
            }
        } else {
            prompt_pending(session, branch, &prompt, expanded.as_deref(), None, None)
        };
        match pending {
            Ok(pending) => self.pending = Some(pending),
            Err(error) => self.error(error, Some(prompt.text)).await,
        }
    }

    pub(super) async fn opening_prompt_reply(
        &mut self,
        opening: OpeningPrompt,
        reply: ServerResult,
    ) -> bool {
        let ServerResult::GoalCard(goal) = reply else {
            self.emit(Update::Error {
                message: "Could not confirm the goal status. Your draft is preserved.".into(),
                draft: Some(opening.prompt.text),
            })
            .await;
            return false;
        };
        self.goal_refresh = Some(Instant::now() + GOAL_REFRESH_INTERVAL);
        self.goal_card = Some(goal.clone());
        self.emit(Update::GoalCard {
            session_id: opening.session.id,
            goal,
        })
        .await;
        self.stage_opening_prompt(opening).await;
        self.pending.is_some()
    }

    /// Clear provisional routing before Accepted unlocks Enter and Ctrl+C.
    /// A slow history refresh must not leave the goal looking active.
    pub(super) async fn show_held_goal(
        &mut self,
        target: GoalTarget,
        status: quip_types::GoalStatusKind,
    ) {
        self.goal_refresh = Some(Instant::now());
        let Some(session_id) = self.attached.as_ref().map(|s| s.id) else {
            return;
        };
        // The refusal can arrive before our first full card. Keep the
        // confirmed target for /goal clear even while history is loading.
        let objective = self
            .goal_card
            .take()
            .flatten()
            .filter(|card| card.id == Some(target.id))
            .map(|card| card.objective)
            .unwrap_or_default();
        let goal = Some(quip_types::GoalCard {
            id: Some(target.id),
            objective,
            status,
            blocked_on: None,
        });
        self.goal_card = Some(goal.clone());
        self.emit(Update::GoalCard { session_id, goal }).await;
    }

    /// Reads the attached chat's goal card and reports it when it changed,
    /// and once after each attach even when the chat has no goal, so the
    /// client can tell a chat without a goal from one whose card it has not
    /// read yet. A daemon that serves no cards counts as one without goals.
    /// Return whether the card was resolved, including an unchanged card.
    pub(super) async fn refresh_goal_card(&mut self, session_id: SessionId) -> bool {
        self.goal_refresh = Some(Instant::now() + GOAL_REFRESH_INTERVAL);
        let goal = match self.ask(ClientAction::GetGoalCard { session_id }).await {
            Ok(ServerResult::GoalCard(goal)) => goal,
            Ok(_) => {
                self.goal_refresh = None;
                return false;
            }
            Err(TuiError::Runtime(RuntimeError::Remote(error)))
                if matches!(
                    error.code,
                    ErrorCode::InvalidRequest | ErrorCode::VersionMismatch
                ) =>
            {
                self.goal_refresh = None;
                None
            }
            Err(_) => return false,
        };
        if self.goal_card.as_ref() != Some(&goal) {
            self.goal_card = Some(goal.clone());
            self.emit(Update::GoalCard { session_id, goal }).await;
        }
        true
    }

    pub(super) async fn goal_action(
        &mut self,
        session_id: SessionId,
        action: goal::Action,
        draft: String,
    ) -> Result<(), TuiError> {
        if self.attached.as_ref().is_none_or(|s| s.id != session_id) {
            self.error(
                TuiError::Message("The chat changed before the goal command was submitted.".into()),
                Some(draft),
            )
            .await;
            return Ok(());
        }
        let stop_boundary = match &action {
            goal::Action::Change(_, goal::Change::StopAfterTool { lease, .. }) => {
                StopBoundary::AfterTool(Some(*lease))
            }
            goal::Action::Change(Some(_), goal::Change::Cancel) => StopBoundary::AfterTool(None),
            _ => StopBoundary::Immediate,
        };
        match self
            .resolve_goal_action(session_id, action, stop_boundary)
            .await
        {
            Ok(GoalEffect::Show(message)) => self.emit(Update::GoalNotice(message)).await,
            Ok(GoalEffect::ResumeChat(lease)) => {
                self.pending = Some(Pending {
                    action: ClientAction::ResumeTurn(Box::new(quip_types::CommandRequest::new(
                        quip_types::Command::ResumeRun {
                            run_id: lease.run_id,
                            expected_epoch: lease.epoch,
                        },
                    ))),
                    after: After::RunControl,
                });
                self.finish_pending().await?;
            }
            Ok(GoalEffect::Mutate(command)) => {
                self.pending = Some(Pending {
                    action: ClientAction::GoalCommand(Box::new(GoalRequest {
                        id: CommandId::new(),
                        session_id,
                        command,
                    })),
                    after: After::Goal {
                        draft,
                        uncertain: false,
                        stop_boundary,
                        refreshes: 0,
                    },
                });
                self.finish_pending().await?;
            }
            Err(error) => self.error(error, Some(draft)).await,
        }
        Ok(())
    }

    async fn resolve_goal_action(
        &mut self,
        session_id: SessionId,
        action: goal::Action,
        stop_boundary: StopBoundary,
    ) -> Result<GoalEffect, TuiError> {
        let command = match action {
            goal::Action::Help => return Ok(GoalEffect::Show(goal::HELP.into())),
            goal::Action::Status(id) => {
                let view = self.get_goal(session_id, id).await?;
                let message = view
                    .as_deref()
                    .map_or_else(|| NO_ACTIVE.into(), goal::details);
                return Ok(GoalEffect::Show(message));
            }
            goal::Action::List(after) => {
                let ServerResult::Goals(records) = self
                    .ask(ClientAction::ListGoals {
                        session_id,
                        after,
                        limit: LIST_LIMIT,
                    })
                    .await?
                else {
                    return Err(TuiError::Message("Unexpected goal list response.".into()));
                };
                if records.is_empty() {
                    return Ok(GoalEffect::Show("No goals on this page.".into()));
                }
                let mut lines: Vec<_> = records
                    .iter()
                    .map(|record| format!("{}  {}", record.id, goal::record_status(record)))
                    .collect();
                if let Some(last) = records
                    .last()
                    .filter(|_| records.len() == LIST_LIMIT as usize)
                {
                    lines.push(format!("Next page: /goal list {}", last.id));
                }
                return Ok(GoalEffect::Show(lines.join("\n")));
            }
            goal::Action::Create(spec) => GoalUserCommand::Create { spec },
            goal::Action::CreateAfterChat { spec, lease } => {
                GoalUserCommand::CreateAfterChat { spec, lease }
            }
            goal::Action::Queue(spec) => GoalUserCommand::Queue { spec },
            goal::Action::Change(id, change) => {
                if id.is_none() && matches!(change, goal::Change::StopAfterTool { .. }) {
                    return Err(turn_changed());
                }
                let view = self
                    .get_goal(session_id, id)
                    .await?
                    .ok_or_else(|| TuiError::Message(NO_ACTIVE.into()))?;
                let target = GoalTarget {
                    id: view.record.id,
                    revision: view.record.revision,
                };
                match change {
                    goal::Change::Edit(mut spec) => {
                        if spec.criteria.is_empty() {
                            spec.criteria = view.spec.criteria;
                        }
                        GoalUserCommand::Edit { target, spec }
                    }
                    goal::Change::Replace(spec) => GoalUserCommand::Replace { target, spec },
                    goal::Change::Pause => GoalUserCommand::Pause { target },
                    goal::Change::Resume(retry_item, seen) => match view.stopped_chat_turn {
                        Some(lease) if Some(lease) == seen => GoalUserCommand::ResumeAfterChat {
                            target,
                            retry_item,
                            lease,
                        },
                        Some(_) => return Err(turn_changed()),
                        None => GoalUserCommand::Resume { target, retry_item },
                    },
                    goal::Change::ResumeRun(seen) => match view.stopped_chat_turn {
                        Some(lease) if lease == seen => return Ok(GoalEffect::ResumeChat(lease)),
                        Some(_) => return Err(turn_changed()),
                        None => {
                            if self
                                .active_run(session_id)
                                .await?
                                .is_none_or(|run| run.lease() != seen)
                            {
                                return Err(turn_changed());
                            }
                            GoalUserCommand::Resume {
                                target,
                                retry_item: None,
                            }
                        }
                    },
                    goal::Change::StopAfterTool { cancel, .. } => {
                        stop_command(&view, stop_boundary, cancel)?
                    }
                    goal::Change::Cancel => stop_command(&view, stop_boundary, true)?,
                    goal::Change::Reopen => GoalUserCommand::Reopen { target },
                }
            }
        };
        Ok(GoalEffect::Mutate(command))
    }

    /// Enter can race a goal stopping between two polls. Only convert a
    /// definitively rejected steering command, never a follow-up or a
    /// command with a lost receipt. The ordinary start keeps both IDs and
    /// checks the selected branch revision again inside the transaction.
    pub(super) fn chat_after_goal_stopped(
        &self,
        pending: &Pending,
        held: GoalTarget,
        context_revision: quip_types::Revision,
        stopped_goal: Option<RunLease>,
    ) -> Option<Pending> {
        let (
            ClientAction::Execute(request),
            After::QueueInput {
                draft,
                steering: Some(target),
                uncertain: false,
            },
        ) = (&pending.action, &pending.after)
        else {
            return None;
        };
        let Command::QueueGoalInput {
            session_id,
            branch_id,
            goal_id,
            input,
        } = &request.command
        else {
            return None;
        };
        let attached = self.attached.as_ref()?;
        if input.kind != QueuedInputKind::Steering
            || held.id != *goal_id
            || target != branch_id
            || attached.id != *session_id
            || attached.active_branch != *branch_id
            || attached.parent_id.is_some()
            || self.agent_card.is_some()
        {
            return None;
        }

        Some(Pending {
            action: ClientAction::StartHeldTurn {
                target: held,
                request: Box::new(CommandRequest {
                    id: request.id,
                    step_ms: None,
                    command: Command::BeginTurn {
                        id: RunId::new(),
                        session_id: *session_id,
                        branch_id: *branch_id,
                        expected_revision: context_revision,
                        user_node_id: input.id,
                        message: input.clone().into_message()?,
                        from_queue: None,
                        supersede: stopped_goal,
                    },
                }),
            },
            after: After::Submit {
                queue_source: None,
                draft: draft.clone(),
            },
        })
    }

    /// `pending` aimed at its goal's current revision, when it is a pause
    /// or a cancel that the daemon refused as a conflict because the goal
    /// moved on since `/goal` read it. The terminal reads the revision just
    /// before the command and shows it to no one, while a running goal
    /// advances it at every attempt. A stop means the same at any revision
    /// of its goal, so it goes again to the same goal, with the same command
    /// ID: a refused command leaves no receipt. `None` for another command,
    /// whose meaning can depend on what the goal was, after
    /// [`STOP_REFRESHES`] tries, and when the goal has not moved on or
    /// cannot be read, so the refusal stands.
    pub(super) async fn refreshed_stop(&mut self, pending: &Pending) -> Option<Pending> {
        let (
            ClientAction::GoalCommand(request),
            After::Goal {
                draft,
                uncertain,
                stop_boundary,
                refreshes,
            },
        ) = (&pending.action, &pending.after)
        else {
            return None;
        };
        let (target, cancel) = match &request.command {
            GoalUserCommand::Pause { target } => (target, false),
            GoalUserCommand::Cancel { target } => (target, true),
            GoalUserCommand::StopAfterTool { target, cancel, .. } => (target, *cancel),
            _ => return None,
        };
        // Preserve the exact request on a lost receipt. Only a definitive
        // refusal can authorize a different body under this command ID.
        if *uncertain || *refreshes >= STOP_REFRESHES {
            return None;
        }
        let current = self
            .get_goal(request.session_id, Some(target.id))
            .await
            .ok()??;
        if current.record.revision <= target.revision {
            return None;
        }
        let command = stop_command(&current, *stop_boundary, cancel).ok()?;
        Some(Pending {
            action: ClientAction::GoalCommand(Box::new(GoalRequest {
                id: request.id,
                session_id: request.session_id,
                command,
            })),
            after: After::Goal {
                draft: draft.clone(),
                uncertain: *uncertain,
                stop_boundary: *stop_boundary,
                refreshes: refreshes + 1,
            },
        })
    }

    async fn get_goal(
        &mut self,
        session_id: SessionId,
        goal_id: Option<GoalId>,
    ) -> Result<Option<Box<GoalView>>, TuiError> {
        match self
            .ask(ClientAction::GetGoal {
                session_id,
                goal_id,
            })
            .await?
        {
            ServerResult::Goal(view)
                if view.as_ref().is_none_or(|view| {
                    view.record.session_id == session_id
                        && goal_id.is_none_or(|id| view.record.id == id)
                }) =>
            {
                Ok(view)
            }
            _ => Err(TuiError::Message("Unexpected goal status response.".into())),
        }
    }
}

/// The user selected a goal, which can advance while its status is in
/// flight. Bind a deferred stop to the attempt at the revision we send.
/// An idle revision can stop directly, as can an explicit interrupt.
fn stop_command(
    view: &GoalView,
    boundary: StopBoundary,
    cancel: bool,
) -> Result<GoalUserCommand, TuiError> {
    let target = GoalTarget {
        id: view.record.id,
        revision: view.record.revision,
    };
    if let StopBoundary::AfterTool(seen) = boundary
        && let Some(attempt) = view.record.checkpoint.attempt
    {
        let lease = attempt.lease;
        if seen.is_some_and(|seen| lease.run_id == seen.run_id && lease.epoch < seen.epoch) {
            return Err(turn_changed());
        }
        return Ok(GoalUserCommand::StopAfterTool {
            target,
            lease,
            cancel,
        });
    }
    Ok(if cancel {
        GoalUserCommand::Cancel { target }
    } else {
        GoalUserCommand::Pause { target }
    })
}

fn turn_changed() -> TuiError {
    TuiError::Message("The chat turn changed. Check the current turn and try again.".into())
}

enum GoalEffect {
    Show(String),
    ResumeChat(quip_types::RunLease),
    Mutate(GoalUserCommand),
}

pub(super) fn goal_receipt(request: &GoalRequest, started: bool) -> String {
    let new_goal_id = GoalId(request.id.0);
    let (verb, id) = match &request.command {
        GoalUserCommand::Create { .. } | GoalUserCommand::CreateAfterChat { .. } => {
            ("started", new_goal_id)
        }
        GoalUserCommand::Queue { .. } if started => ("started", new_goal_id),
        GoalUserCommand::Queue { .. } => ("added to the queue", new_goal_id),
        GoalUserCommand::Replace { .. } => ("replaced", new_goal_id),
        GoalUserCommand::Edit { target, .. } => ("updated", target.id),
        GoalUserCommand::StopAfterTool { cancel, .. } => {
            let action = if *cancel { "clear" } else { "pause" };
            return format!("Goal will {action} after the next tool call or response.");
        }
        GoalUserCommand::Pause { target } => ("paused", target.id),
        GoalUserCommand::Resume { target, .. }
        | GoalUserCommand::ResumeAfterChat { target, .. } => ("resumed", target.id),
        GoalUserCommand::Cancel { target } => ("cleared", target.id),
        GoalUserCommand::Reopen { target } => ("reopened", target.id),
    };
    format!("Goal {verb} ({id}).")
}
