//! Earlier executors blocked turns on pre-write edit mismatches and
//! pre-dispatch shell timeout refusals.
//! Only the original command receipt can tie that refusal to one tool.
//! No file inspection, redispatch or run/goal resumption at startup.
use super::*;
use std::time::Duration;

// Match the historical error exactly, independently of today's configured limit.
const BASH_TIMEOUT: &str = "invalid tool input: timeout must be positive and at most 120 seconds";
const BASH_GUIDANCE: &str = "The command did not run. The previous version limited timeouts to 120 seconds. If still needed, retry with the original timeout or omit it to wait for completion.";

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
    let edit = mismatch(reason);
    if edit.is_none() && reason != BASH_TIMEOUT {
        return Ok(());
    }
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
    if invocation.id != id
        || invocation.run_id != run.id
        || invocation.session_id != run.session_id
        || invocation.state != ToolState::OutcomeUnknown
        || invocation.process.is_some()
        || invocation.outcome.is_some()
        || invocation.result_node_id.is_some()
    {
        return Ok(());
    }
    let guidance = if let Some(index) = edit {
        if invocation.name != "edit"
            || invocation.effect != EffectKind::Mutating
            || normalize_edit_arguments(invocation.arguments.clone())["edits"]
                .get(index)
                .and_then(|edit| edit["oldText"].as_str())
                .is_none_or(str::is_empty)
        {
            return Ok(());
        }
        format!("{reason}. {EDIT_RETRY_GUIDANCE}")
    } else if refused_timeout(&invocation) {
        BASH_GUIDANCE.to_owned()
    } else {
        return Ok(());
    };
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
    let Some((command, raw)) = c
        .query_row(
            "SELECT id, outcome FROM commands WHERE request_hash = ?1 LIMIT 1",
            [hash],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?
    else {
        return Ok(());
    };
    check_record(&raw)?;
    let receipt: CommandOutcome = serde_json::from_str(&raw)?;
    if command != receipt.command_id.to_string()
        || !matches!(&receipt.result, CommandResult::Run(blocked) if blocked == run)
        || (edit.is_none() && !timeout_evidence(c, run, &invocation, &receipt)?)
    {
        return Ok(());
    }
    // The saved refusal is the evidence. A manual reconciliation would
    // also send mail attributing the decision to the user.
    invocation.state = ToolState::Settled;
    invocation.outcome = Some(ToolOutcome {
        content: vec![ContentBlock::text(guidance)],
        is_error: true,
        structured_content: serde_json::Value::Null,
    });
    put_tool(c, &invocation)?;
    emit(c, run.session_id, Event::ToolChanged(invocation), now)?;
    Ok(())
}

// The native shell parsed exactly these two fields, then converted seconds
// to a duration before comparing it to the maximum. Overflow and a fraction
// that rounds back to 120 seconds cannot have produced this refusal.
fn refused_timeout(tool: &ToolInvocation) -> bool {
    let Some(args) = tool.arguments.as_object() else {
        return false;
    };
    tool.name == "bash"
        && tool.effect == EffectKind::Unknown
        && args.len() == 2
        && args
            .get("command")
            .and_then(|v| v.as_str())
            .is_some_and(|cmd| !cmd.is_empty())
        && args
            .get("timeout")
            .and_then(|v| v.as_f64())
            .and_then(|v| Duration::try_from_secs_f64(v).ok())
            .is_some_and(|d| d > Duration::from_secs(120))
}

fn timeout_evidence(
    c: &Connection,
    run: &Run,
    tool: &ToolInvocation,
    receipt: &CommandOutcome,
) -> Result<bool> {
    // The request hash names the invocation but not its arguments. Verify
    // the immutable tool and run records emitted by that same command.
    if receipt.first_event.checked_add(1) != Some(receipt.last_event) {
        return Ok(false);
    }
    let events: Vec<Event> = records(
        c,
        "SELECT event FROM events WHERE session_id = ?1 AND sequence BETWEEN ?2 AND ?3 ORDER BY sequence",
        params![
            run.session_id.to_string(),
            sql_integer(receipt.first_event)?,
            sql_integer(receipt.last_event)?
        ],
    )?;
    if !matches!(events.as_slice(), [Event::ToolChanged(saved), Event::RunChanged(blocked)] if saved == tool && blocked == run)
        || agents::jobs::job_of_tool(c, tool.id)?.is_some()
    {
        return Ok(false);
    }
    // No detached or ephemeral execution, nor any saved external result
    // (including artifact evidence) may be attributed to an input rejection.
    if schema::version(c)? >= schema::EPHEMERAL_EFFECT_SCHEMA_VERSION
        && c.query_row(
            "SELECT EXISTS(SELECT 1 FROM ephemeral_effects WHERE run_id = ?1 OR invocation_id = ?2)",
            params![run.id.to_string(), tool.id.to_string()],
            |row| row.get::<_, bool>(0),
        )?
    {
        return Ok(false);
    }
    c.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM nodes WHERE session_id = ?1
         AND record ->> '$.payload.type' = 'interrupted_assistant'
         AND record ->> '$.payload.data.partial_response.kind' = 'tool_uncertainty'
         AND record ->> '$.payload.data.partial_response.tool_id' = ?2)",
        params![run.session_id.to_string(), tool.id.to_string()],
        |row| row.get(0),
    )
    .map_err(Into::into)
}
