//! Earlier executors blocked an entire turn on an exact-match failure.
//! Only the original command receipt can tie that refusal to one tool.
//! No file inspection, redispatch or run/goal resumption at startup.
use super::*;

fn mismatch(reason: &str) -> Option<usize> {
    let value = reason
        .strip_prefix("invalid tool input: edits[")?
        .strip_suffix("].oldText does not exactly match the original file")?;
    let index = value.parse::<usize>().ok()?;
    (index < 1024 && index.to_string() == value).then_some(index)
}

pub(super) fn recover(c: &Connection, run: &Run, now: TimestampMs) -> Result<()> {
    let Some(reason) = run.reason.as_deref() else {
        return Ok(());
    };
    if run.state != RunState::Blocked || run.epoch < 2 {
        return Ok(());
    }
    let Some(index) = mismatch(reason) else {
        return Ok(());
    };
    // Only repair ordinary turns on startup. A held goal can close an
    // interrupted group when the user continues the chat or resumes it.
    // Agent and mail-answer runs also have their own lifecycle.
    if supersede::goal_run(c, run.id)?.is_some()
        || agents::find_agent(c, run.session_id)?.is_some()
        || agents::answer_record(c, run.id)?.is_some()
    {
        return Ok(());
    }
    // Do not infer which call failed when several effects are unresolved.
    let mut statement =
        c.prepare("SELECT id FROM tools WHERE run_id = ?1 AND state = 'outcome_unknown' LIMIT 2")?;
    let mut ids = statement.query([run.id.to_string()])?;
    let Some(row) = ids.next()? else {
        return Ok(());
    };
    let id: ToolInvocationId = row
        .get::<_, String>(0)?
        .parse()
        .map_err(|_| StoreError::Corrupt("invalid invocation ID".into()))?;
    if ids.next()?.is_some() {
        return Ok(());
    }
    let mut invocation = tool(c, id)?;
    if invocation.name != "edit"
        || invocation.id != id
        || invocation.run_id != run.id
        || invocation.session_id != run.session_id
        || invocation.effect != EffectKind::Mutating
        || invocation.state != ToolState::OutcomeUnknown
        || invocation.process.is_some()
        || invocation.outcome.is_some()
        || invocation.result_node_id.is_some()
        || normalize_edit_arguments(invocation.arguments.clone())["edits"]
            .get(index)
            .and_then(|edit| edit["oldText"].as_str())
            .is_none_or(str::is_empty)
    {
        return Ok(());
    }
    // MarkToolUncertain fenced this exact lease and incremented the epoch.
    // A crash, a matching SetRunState reason or a different tool is insufficient.
    let hash = intent_hash(&Command::MarkToolUncertain {
        lease: RunLease {
            run_id: run.id,
            epoch: run.epoch - 1,
        },
        id,
        reason: reason.into(),
    })?;
    let Some(raw) = c
        .query_row(
            "SELECT outcome FROM commands WHERE request_hash = ?1 LIMIT 1",
            [hash],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    else {
        return Ok(());
    };
    check_record(&raw)?;
    let receipt: CommandOutcome = serde_json::from_str(&raw)?;
    if !matches!(receipt.result, CommandResult::Run(blocked) if blocked == *run) {
        return Ok(());
    }
    // The saved refusal is the evidence. A manual reconciliation would
    // also send mail attributing the decision to the user.
    invocation.state = ToolState::Settled;
    invocation.outcome = Some(ToolOutcome {
        content: vec![ContentBlock::text(format!(
            "{reason}. {EDIT_RETRY_GUIDANCE}"
        ))],
        is_error: true,
        structured_content: serde_json::Value::Null,
    });
    put_tool(c, &invocation)?;
    emit(c, run.session_id, Event::ToolChanged(invocation), now)?;
    Ok(())
}
