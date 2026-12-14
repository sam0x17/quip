//! A new user turn that starts in place of the chat's paused or interrupted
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
/// in the same transaction, and returns the branch revision the new turn's
/// user message appends at.
///
/// An ordinary paused or interrupted turn can yield, as can the stopped
/// turn of a goal on hold after its attempt has settled. The goal itself
/// stays in its slot. Neither may be a coordinated agent's turn, answer
/// another agent's question or have a tool call that is
/// prepared, started or of unknown outcome. `expected_revision` is checked
/// before anything changes. The run ends cancelled with
/// [`SUPERSEDED_REASON`], and what it already committed stays in history.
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
) -> Result<Revision> {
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
    if !(matches!(run.state, RunState::Paused | RunState::Interrupted)
        || run.state == RunState::Blocked && held.is_some())
    {
        return refuse("only a paused or interrupted turn can be replaced");
    }
    if session(c, session_id)?.parent_id.is_some() {
        return refuse("a coordinated agent's turn cannot be replaced");
    }
    let owner = goal_run(c, run.id)?;
    if owner.is_some() && owner != held.as_ref().map(|goal| goal.id.to_string()) {
        return refuse("a goal's turn cannot be replaced");
    }
    if agents::answer_record(c, run.id)?.is_some() {
        return refuse("the unfinished turn is answering an agent's mail");
    }
    if commands::has_unsettled(c, run.id)? {
        return refuse("the unfinished turn has a tool call that has not settled");
    }
    commands::revision(
        commands::own_branch(c, session_id, branch_id)?.context_revision,
        expected_revision,
    )?;
    // Keep the exact reason for a stopped goal. Its next claim needs to
    // distinguish a response cutoff from any other dependency.
    let reason = if owner.is_some() && run.state == RunState::Blocked {
        run.reason.clone()
    } else {
        Some(SUPERSEDED_REASON.into())
    };
    commands::transition_run(c, &mut run, RunState::Cancelled, reason, now)?;
    // Its controller has nothing left to settle, as for a deleted chat.
    agents::turns::settle_cancelled(c, run.id, now)?;
    answer_open_calls(c, &run, now)?;
    user_shell::publish_ready(c, branch_id, now)?;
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
