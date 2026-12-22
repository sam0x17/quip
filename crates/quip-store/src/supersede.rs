//! A new user turn that starts in place of the chat's stopped
//! one, as a turn starts after an abort: `BeginTurn.supersede`.

use crate::*;

/// The reason a turn that a new one replaced ends with. Interrupted is a live
/// state that `/run-resume` continues, so the replaced turn ends cancelled.
pub const SUPERSEDED_REASON: &str = "interrupted by the user; superseded by a new turn";

/// The result of a call the replaced turn made but never started, so the new
/// turn's context answers every call. The executor gives a coordination call
/// cancelled before it ran the same text.
pub const SUPERSEDED_CALL: &str = "Not run: the turn was stopped before this call ran.";

/// Ends the live run that `lease` names so a new turn can start on `branch`
/// in the same transaction. Return the revision after cleanup and whether
/// pending ordinary messages should precede the replacement prompt.
///
/// A stopped ordinary turn can yield, as can the stopped
/// turn of a goal on hold after its attempt has settled. The goal itself
/// stays in its slot. Neither may be a coordinated agent's turn, answer
/// another agent's question or have a tool still running. Only calls linked
/// to the open group or a verified answer placeholder can be recovered.
/// Check `expected_revision` before anything changes. The run ends cancelled,
/// keeping its reason for a blocked goal and receiving [`SUPERSEDED_REASON`]
/// otherwise. What it already committed stays in history.
/// Calls of its last response that have no result get the result recorded
/// for them, or [`SUPERSEDED_CALL`] when they never started, and shell output
/// held back by the open tool group is published before the new turn.
pub(super) fn end_replaced_run(
    c: &Connection,
    session_id: SessionId,
    branch_id: BranchId,
    expected_revision: Revision,
    lease: RunLease,
    now: TimestampMs,
    process_exited: Option<&ExitCheck>,
) -> Result<(Revision, bool)> {
    let refuse = |reason: &str| Err(StoreError::Conflict(reason.into()));
    let Some(mut run) = commands::live_run(c, session_id)? else {
        return refuse("this chat has no unfinished turn to replace");
    };
    if run.lease() != lease {
        return refuse("the turn to replace has changed since it was read");
    }
    if run.branch_id != branch_id {
        return refuse("the unfinished turn belongs to another branch");
    }
    let held = goals::active(c, session_id)?.filter(|goal| {
        goal.checkpoint.attempt.is_none()
            && matches!(
                goal.checkpoint.status,
                GoalStatusKind::Paused | GoalStatusKind::Blocked
            )
    });
    if !matches!(
        run.state,
        RunState::Paused | RunState::Interrupted | RunState::Blocked
    ) {
        return refuse("only a stopped turn can be replaced");
    }
    if session(c, session_id)?.parent_id.is_some() {
        return refuse("a coordinated agent's turn cannot be replaced");
    }
    let owner = goal_run(c, run.id)?;
    if owner.is_some()
        && owner != held.as_ref().map(|goal| goal.id.to_string())
        && !goals::cancelled_run(c, &run)?
    {
        return refuse("a goal's turn cannot be replaced");
    }
    if agents::answer_record(c, run.id)?.is_some() {
        return refuse("the unfinished turn is answering an agent's mail");
    }
    commands::revision(
        commands::own_branch(c, session_id, branch_id)?.context_revision,
        expected_revision,
    )?;
    if !recover_open_group(c, &run, now, process_exited)? {
        return refuse(
            "Quip could not match the interrupted call or verify its process has stopped",
        );
    }
    // Keep the exact reason for a stopped goal. Its next claim needs to
    // distinguish a response cutoff from any other dependency.
    let reason = if owner.is_some() && run.state == RunState::Blocked {
        run.reason.clone()
    } else {
        Some(SUPERSEDED_REASON.into())
    };
    // Startup recovery marks a turn interrupted unless a tool's outcome
    // is unknown. Both cases carry the pending queue into the replacement.
    // A pending pause reserves it for the editor, and a held goal keeps
    // its own delivery controls.
    let deliver_pending = matches!(run.state, RunState::Blocked | RunState::Interrupted)
        && !run.pause_requested
        && owner.is_none();
    finish(c, &mut run, reason, now)?;
    let revision = commands::own_branch(c, session_id, branch_id)?.context_revision;
    Ok((revision, deliver_pending))
}

pub(super) fn finish(
    c: &Connection,
    run: &mut Run,
    reason: Option<String>,
    now: TimestampMs,
) -> Result<()> {
    commands::transition_run(c, run, RunState::Cancelled, reason, now)?;
    // Its controller has nothing left to settle, as for a deleted chat.
    agents::turns::settle_cancelled(c, run.id, now)?;
    answer_open_calls(c, run, now)?;
    user_shell::publish_ready(c, run.branch_id, now)?;
    Ok(())
}

/// A new user turn or explicit goal control may retire a stopped tool group.
/// Check every outstanding record against its assistant response before
/// writing anything. Detached records and live effects need separate evidence.
/// False leaves the journal untouched, including during startup cancellation.
pub(super) fn recover_open_group(
    c: &Connection,
    run: &Run,
    now: TimestampMs,
    process_exited: Option<&ExitCheck>,
) -> Result<bool> {
    if !commands::has_unsettled(c, run.id)? {
        return Ok(true);
    }
    let head = commands::own_branch(c, run.session_id, run.branch_id)?.head;
    let calls = user_shell::open_tool_calls(c, head)?;
    let tools: Vec<ToolInvocation> = records(
        c,
        "SELECT record FROM tools WHERE run_id = ?1 AND state != 'settled' ORDER BY id",
        [run.id.to_string()],
    )?;
    for tool in &tools {
        if tool.session_id != run.session_id
            || tool.run_id != run.id
            || !matches!(tool.state, ToolState::OutcomeUnknown | ToolState::Prepared)
            || tool.process.as_ref().is_some_and(|identity| {
                tool.state != ToolState::OutcomeUnknown
                    || !process_exited.is_some_and(|check| check(identity))
            })
            || tool.outcome.is_some()
        {
            return Ok(false);
        }
        let matched = match tool.result_node_id {
            None => matches_call(&calls, tool),
            Some(id) => {
                tool.state == ToolState::OutcomeUnknown
                    && answer_placeholder(c, run, head, tool, id)?
            }
        };
        if !matched {
            return Ok(false);
        }
    }
    for mut tool in tools {
        let uncertain = tool.state == ToolState::OutcomeUnknown;
        let outcome = if uncertain {
            ToolOutcome {
                content: vec![ContentBlock::text(
                    "The result was lost when the turn stopped. The action may have taken effect. Inspect the current state before proceeding. Do not repeat it without verifying that it is still needed and safe.",
                )],
                is_error: true,
                structured_content: serde_json::json!({"outcome_unknown": true}),
            }
        } else {
            ToolOutcome {
                content: vec![ContentBlock::text(SUPERSEDED_CALL)],
                is_error: true,
                structured_content: serde_json::json!({"not_started": true}),
            }
        };
        let before = last_sequence(c)?;
        tool.state = ToolState::Settled;
        tool.outcome = Some(outcome.clone());
        put_tool(c, &tool)?;
        emit(c, run.session_id, Event::ToolChanged(tool.clone()), now)?;
        if uncertain {
            // A held goal can outlive several ordinary turns. Its controller
            // checks this exact receipt on resume. Do not send manual
            // reconciliation mail claiming the user confirmed a failure.
            let hash = intent_hash(&Command::ReconcileTool {
                id: tool.id,
                outcome,
            })?;
            record_command_receipt(
                c,
                CommandId::new(),
                &hash,
                before,
                last_sequence(c)?,
                CommandResult::Tool(tool),
            )?;
        }
    }
    Ok(true)
}

fn matches_call(calls: &[user_shell::OpenCall], tool: &ToolInvocation) -> bool {
    let mut found = calls.iter().filter(|(id, _, _)| id == &tool.call_id);
    matches!(found.next(), Some((_, name, args)) if name == &tool.name && args == &tool.arguments)
        && found.next().is_none()
}

/// A one-turn mail answer can pair an unknown call with a placeholder,
/// then append more messages. Verify the original append and its receipt
/// using the lease at that event, even if other answers have followed.
/// The result stays where it is in the conversation.
fn answer_placeholder(
    c: &Connection,
    run: &Run,
    head: Option<NodeId>,
    tool: &ToolInvocation,
    id: NodeId,
) -> Result<bool> {
    if !is_ancestor(c, run.session_id, head, id)? {
        return Ok(false);
    }
    let Some((sequence, raw, Some(epoch))) = c
        .query_row(
            "SELECT n.sequence, n.event,
                (SELECT json_extract(r.event, '$.data.epoch') FROM events r
                 WHERE r.session_id = n.session_id AND r.sequence < n.sequence
                   AND json_extract(r.event, '$.type') = 'run_changed'
                   AND json_extract(r.event, '$.data.id') = ?3
                 ORDER BY r.sequence DESC LIMIT 1)
             FROM events n WHERE n.session_id = ?1
               AND json_extract(n.event, '$.type') = 'node_appended'
               AND json_extract(n.event, '$.data.node.id') = ?2
             ORDER BY n.sequence DESC LIMIT 1",
            params![
                run.session_id.to_string(),
                id.to_string(),
                run.id.to_string()
            ],
            |row| {
                Ok((
                    read_u64(row, 0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<i64>>(2)?
                        .and_then(|value| u64::try_from(value).ok()),
                ))
            },
        )
        .optional()?
    else {
        return Ok(false);
    };
    check_record(&raw)?;
    let Event::NodeAppended {
        node: appended,
        context_revision,
    } = serde_json::from_str(&raw)?
    else {
        return Ok(false);
    };
    if epoch >= run.epoch
        || appended.session_id != run.session_id
        || appended.branch_id != run.branch_id
        || appended != node(c, id)?
        || !matches!(&appended.payload, NodePayload::Message(message)
            if message.role == Role::Tool && message.tool_call_id.as_ref() == Some(&tool.call_id))
        || !matches_call(&user_shell::open_tool_calls(c, appended.parent)?, tool)
    {
        return Ok(false);
    }
    let Some(expected_revision) = context_revision.checked_sub(1) else {
        return Ok(false);
    };
    let hash = intent_hash(&Command::SettleUnrunCall {
        lease: RunLease {
            run_id: run.id,
            epoch,
        },
        call_id: tool.call_id.clone(),
        name: tool.name.clone(),
        arguments: tool.arguments.clone(),
        disposition: UnrunCall::UnknownPlaceholder,
        expected_revision,
        node_id: id,
    })?;
    let Some(raw) = c
        .query_row(
            "SELECT outcome FROM commands WHERE request_hash = ?1 LIMIT 1",
            [hash],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    else {
        return Ok(false);
    };
    check_record(&raw)?;
    let receipt: CommandOutcome = serde_json::from_str(&raw)?;
    Ok(receipt.first_event == sequence
        && receipt.last_event == sequence + 1
        && matches!(receipt.result, CommandResult::Tool(saved) if saved == *tool))
}

/// Older versions could close a goal before recording its interrupted
/// tool results. With no live owner to supersede, only the user's next
/// prompt on this exact branch can close that one historical group.
pub(super) fn recover_cancelled_goal(
    c: &Connection,
    session_id: SessionId,
    branch_id: BranchId,
    expected: Revision,
    now: TimestampMs,
    process_exited: Option<&ExitCheck>,
) -> Result<Revision> {
    let chat = commands::writable_session(c, session_id)?;
    if chat.parent_id.is_some()
        || chat.active_branch != branch_id
        || commands::live_run(c, session_id)?.is_some()
        || goals::has_active_goal(c, session_id)?
    {
        return Ok(expected);
    }
    let owners: Vec<RunId> = records(
        c,
        "SELECT DISTINCT json_quote(run_id) FROM tools
         WHERE session_id = ?1 AND state = 'outcome_unknown' LIMIT 2",
        [session_id.to_string()],
    )?;
    let [id] = owners.as_slice() else {
        return Ok(expected);
    };
    let run = run(c, *id)?;
    if run.session_id != session_id
        || run.branch_id != branch_id
        || run.state != RunState::Cancelled
        || run.reason.as_deref() != Some("goal cancelled")
        || agents::answer_record(c, run.id)?.is_some()
        || !goals::cancelled_run(c, &run)?
    {
        return Ok(expected);
    }
    commands::revision(
        commands::own_branch(c, session_id, branch_id)?.context_revision,
        expected,
    )?;
    if recover_open_group(c, &run, now, process_exited)? {
        answer_open_calls(c, &run, now)?;
        user_shell::publish_ready(c, branch_id, now)?;
    }
    Ok(commands::own_branch(c, session_id, branch_id)?.context_revision)
}

/// The goal that owned this turn, if any.
pub(super) fn goal_run(c: &Connection, run: RunId) -> Result<Option<String>> {
    if !goals::available(c)? {
        return Ok(None);
    }
    let id: Option<String> = c
        .query_row(
            "SELECT goal_id FROM goal_attempts WHERE run_id = ?1 ORDER BY epoch DESC LIMIT 1",
            [run.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(id)
}

/// Gives each call without a result at the end of `run`'s branch the result
/// `run` recorded for it, or [`SUPERSEDED_CALL`] for one it never started. A
/// record that names another call, or whose result is already in the
/// conversation, belongs to an earlier call with the same ID and refuses.
fn answer_open_calls(c: &Connection, run: &Run, now: TimestampMs) -> Result<()> {
    let head = commands::own_branch(c, run.session_id, run.branch_id)?.head;
    for (call_id, name, arguments) in user_shell::open_tool_calls(c, head)? {
        let recorded: Option<String> = c
            .query_row(
                "SELECT record FROM tools WHERE run_id = ?1 AND call_id = ?2",
                params![run.id.to_string(), call_id],
                |row| row.get(0),
            )
            .optional()?;
        let mut tool = match recorded {
            Some(raw) => {
                check_record(&raw)?;
                let tool: ToolInvocation = serde_json::from_str(&raw)?;
                // The record of an earlier call whose ID this response
                // reuses, which the executor would block on too.
                if tool.name != name || tool.arguments != arguments || tool.result_node_id.is_some()
                {
                    return Err(StoreError::Conflict(
                        "the unfinished turn reuses the call ID of an earlier tool call".into(),
                    ));
                }
                if tool.state != ToolState::Settled || tool.outcome.is_none() {
                    return Err(StoreError::Conflict(
                        "the unfinished turn has a tool call that has not settled".into(),
                    ));
                }
                tool
            }
            None => {
                let tool = ToolInvocation {
                    id: ToolInvocationId::new(),
                    run_id: run.id,
                    session_id: run.session_id,
                    call_id: call_id.clone(),
                    name,
                    arguments,
                    effect: EffectKind::Unknown,
                    state: ToolState::Settled,
                    process: None,
                    outcome: Some(ToolOutcome {
                        content: vec![ContentBlock::text(SUPERSEDED_CALL)],
                        is_error: true,
                        structured_content: serde_json::Value::Null,
                    }),
                    result_node_id: None,
                };
                c.execute(
                    "INSERT INTO tools(id,run_id,session_id,call_id,state,record) VALUES (?1,?2,?3,?4,?5,?6)",
                    params![
                        tool.id.to_string(),
                        run.id.to_string(),
                        run.session_id.to_string(),
                        call_id,
                        tool_state(tool.state),
                        json(&tool)?
                    ],
                )?;
                tool
            }
        };
        let outcome = tool.outcome.clone().expect("a settled call has an outcome");
        let node_id = NodeId::new();
        commands::apply(
            c,
            &Command::AppendNode {
                session_id: run.session_id,
                branch_id: run.branch_id,
                expected_revision: commands::own_branch(c, run.session_id, run.branch_id)?
                    .context_revision,
                id: node_id,
                payload: NodePayload::Message(outcome.message(call_id)),
                lease: None,
                consume_mail: None,
            },
            now,
        )?;
        tool.result_node_id = Some(node_id);
        put_tool(c, &tool)?;
        emit(c, run.session_id, Event::ToolChanged(tool), now)?;
    }
    Ok(())
}
