//! Settle coordinated calls that were in flight when their run was fenced, by
//! a restart or a state change. A call's effect and its receipt commit in one
//! transaction, so the receipt says whether it applied.

use super::*;
use serde::Deserialize;
use serde_json::{Value, json};

const RECOVERED_DETAILS_BYTES: usize = 32 * 1024;

const NOT_APPLIED: &str =
    "Not applied: Quip stopped before this call committed. Repeat it if it is still needed.";

/// An older daemon could start an answer on a finished child for an
/// ordinary update. Its interrupted claim would bypass the current wake
/// rules. Retire only a fresh answer for that single unread update. An
/// assistant message, even a partial one, increments the request counter
/// in the same transaction. Staging the mail alone leaves it at zero.
pub(crate) fn retire_update_answer(
    c: &Connection,
    run: &mut Run,
    now: TimestampMs,
) -> Result<bool> {
    if !matches!(
        run.state,
        RunState::Running | RunState::Waiting | RunState::Interrupted
    ) || run.pause_requested
        || run.final_response.is_some()
        || run.model_retry.is_some()
        || !schema_available(c)?
    {
        return Ok(false);
    }
    let obsolete: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_turns t
         JOIN agents child ON child.id=t.session_id
         JOIN sessions s ON s.id=child.id
         JOIN mailbox_cursors b ON b.session_id=child.id
         JOIN mail m ON m.id=json_extract(t.cause, '$.mail')
         JOIN agent_mail a ON a.id=m.id
         WHERE t.run_id=?1 AND t.session_id=?2 AND t.kind='answer' AND t.settled=0
           AND t.mail_started=1 AND t.responded IS NULL AND t.owes_turn=0
           AND json_extract(t.wake, '$.epoch')=1 AND json_extract(t.wake, '$.requests')=0
           AND json_extract(t.wake, '$.resumed') IS NULL
           AND coalesce(json_extract(t.wake, '$.busy'),0)=0
           AND child.state IN ('complete','failed') AND child.branch_id=?3 AND s.active_branch=?3 AND s.archived=0
           AND json_extract(t.cause, '$.kind')='mailbox'
           AND json_extract(t.cause, '$.sequence')=m.sequence
           AND m.recipient=child.id AND m.sender=child.parent_id AND m.reply_to IS NULL
           AND m.sequence=b.accepted AND m.sequence=b.read+1
           AND json_extract(m.record, '$.mail.kind')='update'
           AND json_array_length(m.record, '$.mail.attachments')=0
           AND json_extract(a.record, '$.origin')='agent'
           AND json_extract(a.record, '$.reopened_assignment') IS NULL
           AND NOT EXISTS(SELECT 1 FROM tools WHERE run_id=t.run_id)
           AND EXISTS(SELECT 1 FROM events done WHERE done.session_id=child.parent_id
                      AND done.sequence>json_extract(child.record, '$.assignment_event')
                      AND done.sequence<a.first_event
                      AND json_extract(done.event, '$.type')='agent_changed'
                      AND json_extract(done.event, '$.data.id')=child.id
                      AND json_extract(done.event, '$.data.state')=child.state))",
        params![
            run.id.to_string(),
            run.session_id.to_string(),
            run.branch_id.to_string()
        ],
        |row| row.get(0),
    )?;
    if !obsolete || commands::session_has_unknown(c, run.session_id)? {
        return Ok(false);
    }
    // Keep both the original result and the note. Marking the turn
    // settled without a failed response keeps future questions eligible.
    commands::transition_run(
        c,
        run,
        RunState::Cancelled,
        Some("Update to a finished assignment required no reply".into()),
        now,
    )?;
    turns::settle_cancelled(c, run.id, now)?;
    Ok(true)
}

/// Settle the run's started coordination calls whose outcome the journal
/// knows. Returns whether it settled any.
pub(crate) fn recover_known_tools(c: &Connection, run: &Run, now: TimestampMs) -> Result<bool> {
    // A first wake_timer call interrupted before its effect can have
    // started on a journal that has not activated any agent tables yet.
    let started: Vec<ToolInvocationId> = records(
        c,
        "SELECT json_quote(id) FROM tools WHERE run_id = ?1 AND state = 'started'
         AND (json_extract(record, '$.name') = 'wake_timer' OR
            (?2 AND json_extract(record, '$.name') IN
            ('agent_wait', 'agent_spawn', 'agent_send', 'agent_interrupt', 'agent_follow_up')))
         ORDER BY id",
        params![run.id.to_string(), schema_available(c)?],
    )?;
    let mut settled = false;
    for id in started {
        let mut invocation = tool(c, id)?;
        let Some(outcome) = known_outcome(c, run, &invocation)? else {
            continue;
        };
        invocation.state = ToolState::Settled;
        invocation.outcome = Some(outcome);
        put_tool(c, &invocation)?;
        emit(c, run.session_id, Event::ToolChanged(invocation), now)?;
        settled = true;
    }
    Ok(settled)
}

fn known_outcome(
    c: &Connection,
    run: &Run,
    invocation: &ToolInvocation,
) -> Result<Option<ToolOutcome>> {
    if invocation.run_id != run.id
        || invocation.session_id != run.session_id
        || invocation.state != ToolState::Started
        || invocation.outcome.is_some()
        || invocation.result_node_id.is_some()
    {
        return Err(StoreError::Corrupt(
            "coordinated invocation does not match its started record".into(),
        ));
    }
    if invocation.name == "wake_timer" {
        let Some(details) = wake_timers::receipt(c, run.lease(), invocation)? else {
            return Ok(Some(not_applied()));
        };
        return Ok(Some(ToolOutcome {
            content: vec![ContentBlock::text(details.to_string())],
            is_error: false,
            structured_content: details,
        }));
    }
    if invocation.name == "agent_wait" {
        let Some(wait) = turns::recover_registered_wait(c, run, invocation)? else {
            // A wait whose dependency was already settled registers nothing
            // and returns at once; that is still its result now.
            if let Some(wait) = arguments::<AgentWait>(invocation)
                && turns::already_resolved(c, run.session_id, &wait)?
            {
                let details = json!({"waiting": false, "dependency": wait});
                return Ok(Some(ToolOutcome {
                    content: vec![ContentBlock::text(details.to_string())],
                    is_error: false,
                    structured_content: details,
                }));
            }
            return Ok(Some(not_applied()));
        };
        let mut details = json!({"waiting": true, "dependency": wait});
        let content = vec![ContentBlock::text(details.to_string())];
        details["agent_wait_registered"] = Value::Bool(true);
        return Ok(Some(ToolOutcome {
            content,
            is_error: false,
            structured_content: details,
        }));
    }

    let id = CommandId(invocation.id.0);
    let row = c
        .query_row(
            "SELECT request_hash, outcome FROM agent_commands WHERE id = ?1",
            [id.to_string()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    let Some((saved_hash, encoded)) = row else {
        return Ok(changed_nothing(invocation).then(not_applied));
    };
    check_record(&encoded)?;
    let receipt: AgentOutcome = serde_json::from_str(&encoded)?;
    if receipt.command_id != id {
        return Err(StoreError::Corrupt(
            "coordinated receipt ID does not match its row".into(),
        ));
    }
    let actor = AgentActor::Session {
        id: run.session_id,
        lease: run.lease(),
    };
    let mut matched = false;
    for command in original_commands(run, invocation, &receipt.result) {
        if saved_hash == intent_hash(&(actor, command))? {
            matched = true;
            break;
        }
    }
    if !matched {
        return Ok(None);
    }

    let details = match &receipt.result {
        AgentCommandResult::Mail(mail) => {
            return Ok(Some(ToolOutcome {
                content: vec![ContentBlock::text(mail.receipt_text())],
                is_error: false,
                structured_content: mail.receipt_details(),
            }));
        }
        AgentCommandResult::Agent(child) if encoded.len() > RECOVERED_DETAILS_BYTES => {
            // The complete receipt remains in agent_commands. Keep recovery
            // below message/record limits even for a long delegated objective.
            json!({"command_id": id, "first_event": receipt.first_event,
                "last_event": receipt.last_event, "agent_id": child.id, "state": child.state})
        }
        AgentCommandResult::Agent(_) => serde_json::to_value(&receipt)?,
    };
    Ok(Some(ToolOutcome {
        content: vec![ContentBlock::text(details.to_string())],
        is_error: false,
        structured_content: details,
    }))
}

/// Without a receipt the command never committed. A worktree spawn may still
/// have created its checkout before registering, so it stays unknown; so does
/// a spawn that left its workspace to the settings at the time.
fn changed_nothing(invocation: &ToolInvocation) -> bool {
    invocation.name != "agent_spawn"
        || arguments::<AgentSpawnArgs>(invocation).is_none_or(|args| {
            matches!(
                args.workspace,
                Some(AgentWorkspaceChoice::Research | AgentWorkspaceChoice::Shared)
            )
        })
}

fn not_applied() -> ToolOutcome {
    ToolOutcome {
        content: vec![ContentBlock::text(NOT_APPLIED)],
        is_error: true,
        structured_content: Value::Null,
    }
}

/// The commands the invocation could have journaled. A follow-up journaled
/// before follow-ups had their own command was redirect mail.
fn original_commands(
    run: &Run,
    invocation: &ToolInvocation,
    result: &AgentCommandResult,
) -> Vec<AgentCommand> {
    let mut commands = Vec::new();
    if invocation.name == "agent_follow_up"
        && let Some(args) = arguments::<AgentFollowUp>(invocation)
    {
        let request = match (args.objective, args.question) {
            (Some(_), Some(_)) => return commands,
            (None, Some(body)) => Some((MailKind::Question, body)),
            (Some(body), None) => Some((MailKind::Redirect, body)),
            (None, None) => None,
        };
        let mail = request.map(|(kind, body)| {
            Box::new(AgentMail {
                id: MailId(invocation.id.0),
                from: run.session_id,
                to: args.agent_id,
                reply_to: None,
                kind,
                body,
                attachments: Vec::new(),
            })
        });
        let matches = match result {
            AgentCommandResult::Mail(envelope) => mail
                .as_deref()
                .is_some_and(|mail| envelope.item.mail == *mail),
            AgentCommandResult::Agent(child) => mail.is_none() && child.id == args.agent_id,
        };
        if matches {
            commands.push(AgentCommand::FollowUp {
                id: args.agent_id,
                mail,
            });
        }
    }
    commands.extend(original_command(run, invocation, result));
    commands
}

fn original_command(
    run: &Run,
    invocation: &ToolInvocation,
    result: &AgentCommandResult,
) -> Option<AgentCommand> {
    match (invocation.name.as_str(), result) {
        ("agent_spawn", AgentCommandResult::Agent(child)) => {
            let args: AgentSpawnArgs = arguments(invocation)?;
            let id = SessionId(invocation.id.0);
            let branch_id = BranchId(invocation.id.0);
            let workspace = match child.workspace {
                AgentWorkspace::Research => AgentWorkspaceChoice::Research,
                AgentWorkspace::Shared => AgentWorkspaceChoice::Shared,
                AgentWorkspace::Worktree { .. } => AgentWorkspaceChoice::Worktree,
            };
            let name = args.name.unwrap_or_else(|| "Agent".into());
            if child.id != id
                || child.parent_id != run.session_id
                || child.branch_id != branch_id
                || child.state != AgentState::Pending
                || child.revision != 1
                || child.objective != args.objective
                || args
                    .permissions
                    .is_some_and(|permissions| !permissions.admits(child.permissions))
                || args
                    .workspace
                    .is_some_and(|requested| requested != workspace)
            {
                return None;
            }
            // The receipt has the canonical model, which may differ
            // from the alias in the invocation. Check the raw model
            // and effort against the original command hash above.
            Some(AgentCommand::Spawn(Box::new(SpawnAgent {
                context: args.context,
                effort: args.effort,
                reason: args.reason,
                id,
                parent_id: run.session_id,
                branch_id,
                parent_goal: None,
                name,
                objective: args.objective,
                model: args.model,
                permissions: child.permissions,
                workspace: child.workspace.clone(),
            })))
        }
        ("agent_interrupt", AgentCommandResult::Agent(child)) => {
            let args: AgentInterrupt = arguments(invocation)?;
            if child.id != args.agent_id
                || child.parent_id != run.session_id
                || child.state != AgentState::Paused
            {
                return None;
            }
            Some(AgentCommand::Update {
                id: child.id,
                expected_revision: child.revision.checked_sub(1)?,
                state: AgentState::Paused,
                reason: Some(args.reason.unwrap_or_else(|| REQUESTED_PAUSE_REASON.into())),
                result: None,
            })
        }
        ("agent_send", AgentCommandResult::Mail(mail)) => {
            recover_send(run, invocation, mail, arguments(invocation)?)
        }
        ("agent_follow_up", AgentCommandResult::Mail(mail)) => {
            let args: AgentFollowUp = arguments(invocation)?;
            recover_send(
                run,
                invocation,
                mail,
                AgentSendArgs {
                    recipient: Some(args.agent_id),
                    kind: MailKind::Redirect,
                    body: args.objective?,
                    reply_to: None,
                    attachments: Vec::new(),
                },
            )
        }
        _ => None,
    }
}

fn recover_send(
    run: &Run,
    invocation: &ToolInvocation,
    envelope: &AgentMailEnvelope,
    args: AgentSendArgs,
) -> Option<AgentCommand> {
    let id = MailId(invocation.id.0);
    // A reply that named no recipient went to the other participant of the
    // message it replied to, as its receipt records.
    let to = match (args.recipient, args.reply_to) {
        (Some(recipient), _) => recipient,
        (None, Some(_)) => envelope.item.mail.to,
        (None, None) => return None,
    };
    let mail = AgentMail {
        id,
        from: run.session_id,
        to,
        reply_to: args.reply_to,
        kind: args.kind,
        body: args.body,
        attachments: args.attachments,
    };
    (envelope.context.id == id
        && envelope.context.origin == AgentMailOrigin::Agent
        && envelope.item.mail == mail)
        .then(|| AgentCommand::SendMail(Box::new(mail)))
}

fn arguments<T: DeserializeOwned>(invocation: &ToolInvocation) -> Option<T> {
    serde_json::from_value(invocation.arguments.clone()).ok()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentInterrupt {
    agent_id: AgentId,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentFollowUp {
    agent_id: AgentId,
    #[serde(default)]
    objective: Option<String>,
    #[serde(default)]
    question: Option<String>,
}
