//! Pause causes, the fence on paused ancestors, and one-turn answer runs:
//! how a paused, finished or fenced agent reads and answers its mail without
//! continuing its task.

use super::*;

/// What the scheduler does to a coordinated run that is executing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunFence {
    /// It may keep executing.
    None,
    /// Stop it at its next boundary: its generation ends, started tools
    /// finish, and no further tool starts.
    Boundary(PauseCause),
    /// Abort it: it was cancelled, archived or moved off its branch.
    Stop,
}

/// The text of a call an answer run settles because it never started.
pub const NOT_RUN: &str = "Not run: you were paused before this call started. Re-issue it after you are resumed if it is still needed.";

/// The record of the run's answer run, while its turn is unsettled.
pub(crate) fn answer_record(c: &Connection, run: RunId) -> Result<Option<AnswerRun>> {
    if !schema_available(c)? {
        return Ok(None);
    }
    let wake: Option<Option<String>> = c
        .query_row(
            "SELECT wake FROM agent_turns WHERE run_id = ?1 AND settled = 0 AND kind = 'answer'",
            [run.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    match wake {
        None => Ok(None),
        Some(None) => Err(StoreError::Corrupt("an answer run has no record".into())),
        Some(Some(raw)) => {
            check_record(&raw)?;
            Ok(Some(serde_json::from_str(&raw)?))
        }
    }
}

/// An answer may have returned the borrowed run before the client received
/// the pause receipt. Keep its queue even then. With an old record lacking
/// an epoch, leave restoration to the user's explicit queue action.
pub(crate) fn answer_keeps_queue(c: &Connection, lease: RunLease) -> Result<bool> {
    if !schema_available(c)? {
        return Ok(false);
    }
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_turns WHERE run_id = ?1 AND kind = 'answer'
         AND (settled = 0 OR coalesce(json_extract(wake, '$.epoch'), ?2) >= ?2))",
        params![lease.run_id.to_string(), sql_integer(lease.epoch)?],
        |row| row.get(0),
    )?)
}

/// Whether the user paused the root chat `id`: its live run is paused or
/// asked to pause, an answer run is answering in it while it is paused, or
/// its active goal is paused.
pub(in crate::agents) fn root_user_paused(c: &Connection, id: SessionId) -> Result<bool> {
    if let Some(run) = commands::live_run(c, id)? {
        if run.pause_requested || run.state == RunState::Paused {
            return Ok(true);
        }
        if answer_record(c, run.id)?
            .and_then(|record| record.resumed)
            .is_some_and(|ret| ret.pause_requested || ret.state == RunState::Paused)
        {
            return Ok(true);
        }
    }
    Ok(goals::active(c, id)?.is_some_and(|goal| goal.checkpoint.status == GoalStatusKind::Paused))
}

/// The nearest chat above `id` that is paused: a paused agent, an agent or
/// root whose run is paused or asked to pause, or a root whose active goal is
/// paused. Blocked and interrupted chats never count.
pub(in crate::agents) fn paused_ancestor(
    c: &Connection,
    id: SessionId,
) -> Result<Option<SessionId>> {
    let mut cursor = session(c, id)?.parent_id;
    while let Some(ancestor) = cursor {
        let chat = session(c, ancestor)?;
        let paused = match find_agent(c, ancestor)? {
            Some(agent) => {
                agent.state == AgentState::Paused
                    || commands::live_run(c, ancestor)?
                        .is_some_and(|run| run.pause_requested || run.state == RunState::Paused)
            }
            None => root_user_paused(c, ancestor)?,
        };
        if paused {
            return Ok(Some(ancestor));
        }
        cursor = chat.parent_id;
    }
    Ok(None)
}

/// What the scheduler does to the executing run `run`.
pub(in crate::agents) fn fence(c: &Connection, run: &Run) -> Result<RunFence> {
    let Some(agent) = find_agent(c, run.session_id)? else {
        return Ok(RunFence::None);
    };
    let chat = session(c, run.session_id)?;
    if chat.archived || agent.state == AgentState::Cancelled {
        return Ok(RunFence::Stop);
    }
    if answer_record(c, run.id)?.is_some() {
        return Ok(RunFence::None);
    }
    if agent.branch_id != run.branch_id || chat.active_branch != run.branch_id {
        return Ok(RunFence::Stop);
    }
    match agent.paused_by() {
        Some(cause) => return Ok(RunFence::Boundary(cause)),
        None if agent.state != AgentState::Running => return Ok(RunFence::Stop),
        None => {}
    }
    if paused_ancestor(c, agent.id)?.is_some() {
        return Ok(RunFence::Boundary(PauseCause::Ancestor));
    }
    match require_agent_parent(c, &agent) {
        Ok(()) => Ok(RunFence::None),
        Err(StoreError::Busy(_) | StoreError::Conflict(_)) => Ok(RunFence::Stop),
        Err(error) => Err(error),
    }
}

/// Ask the executing run to pause at its next boundary for `cause`. A pause
/// already requested keeps the stronger cause; the user's own pause request
/// has no cause and stays as it is.
pub(crate) fn request_boundary_pause(
    c: &Connection,
    lease: RunLease,
    cause: PauseCause,
    now: TimestampMs,
) -> Result<Run> {
    let mut run = commands::executing_run(c, lease, true)?;
    let stronger = run
        .pause_reason
        .as_deref()
        .and_then(PauseCause::from_pause_reason)
        .is_some_and(|existing| cause.rank() > existing.rank());
    // A repeated request keeps the pause it found; the journal still records
    // that the command applied.
    if !run.pause_requested || stronger {
        run.pause_requested = true;
        run.pause_reason = Some(cause.as_str().to_owned());
        put_run(c, &run)?;
    }
    emit(c, run.session_id, Event::RunChanged(run.clone()), now)?;
    Ok(run)
}

/// Why the controller pauses an agent whose run stopped: the cause its run
/// recorded, the user's pause request, or an unknown effect Quip found.
pub(in crate::agents) fn stopped_cause(c: &Connection, id: AgentId) -> Result<PauseCause> {
    let Some(run) = commands::live_run(c, id)? else {
        return Ok(PauseCause::System);
    };
    if let Some(cause) = run
        .pause_reason
        .as_deref()
        .and_then(PauseCause::from_pause_reason)
    {
        return Ok(cause);
    }
    if run.pause_requested {
        return Ok(PauseCause::User);
    }
    if commands::has_unknown(c, run.id)? {
        return Ok(PauseCause::System);
    }
    Ok(if run.state == RunState::Paused {
        PauseCause::User
    } else {
        PauseCause::System
    })
}

/// Resume the stopped run `run` with a fresh epoch, without the checks a
/// work resume makes: an answer run may execute where work may not.
pub(in crate::agents) fn resume_stopped(
    c: &Connection,
    mut run: Run,
    now: TimestampMs,
) -> Result<Run> {
    if !matches!(
        run.state,
        RunState::Paused | RunState::Blocked | RunState::Interrupted
    ) {
        return Err(StoreError::Conflict(
            "only paused, blocked, or interrupted runs can resume".into(),
        ));
    }
    let chat = commands::writable_session(c, run.session_id)?;
    if chat.active_branch != run.branch_id {
        return Err(StoreError::Conflict(
            "select the run's branch before resuming it".into(),
        ));
    }
    run.epoch = increment(run.epoch)?;
    run.state = RunState::Running;
    run.attempt_started_at = Some(now);
    run.reason = None;
    run.pause_requested = false;
    run.pause_reason = None;
    // The answer run's requests retry with a budget of their own; its end
    // gives the work run back its record.
    run.model_retry = None;
    put_run(c, &run)?;
    emit(c, run.session_id, Event::RunChanged(run.clone()), now)?;
    Ok(run)
}

/// How many answer runs lead to the one the waking mail still to be
/// answered would start: one more than the shortest chain that sent it.
/// Mail from a work run, the user or Quip starts a chain of one.
pub(in crate::agents) fn answer_chain(
    c: &Connection,
    limits: &MailLimits,
    id: SessionId,
) -> Result<u8> {
    let chain: Option<i64> = c.query_row(
        concat!(
            "SELECT min(coalesce(json_extract(a.record, '$.sent_from.chain'), 0))
             FROM mail m JOIN agent_mail a ON a.id = m.id
                 JOIN mailbox_cursors b ON b.session_id = m.recipient
             WHERE m.recipient = ?1 AND ",
            answer_wanted!(),
            " AND ",
            wakes!("?2")
        ),
        params![id.to_string(), limits.chatter_limit],
        |row| row.get(0),
    )?;
    Ok(u8::try_from(chain.unwrap_or(0).max(0))
        .unwrap_or(u8::MAX)
        .saturating_add(1))
}

/// Why mail starts no turn for `id`: its latest mail-started turn ended
/// before it read the mail that started it, and no turn started since.
pub(in crate::agents) fn broken(c: &Connection, id: SessionId) -> Result<Option<String>> {
    if !schema_available(c)? {
        return Ok(None);
    }
    let row: Option<String> = c
        .query_row(
            "SELECT r.record FROM agent_turns t JOIN runs r ON r.id = t.run_id
             WHERE t.session_id = ?1 AND t.mail_started = 1 AND t.started_at IS NOT NULL
               AND t.settled = 1 AND t.responded = 0
               AND t.started_at = (SELECT max(n.started_at) FROM agent_turns n
                                   WHERE n.session_id = ?1)
               AND NOT EXISTS(SELECT 1 FROM runs later WHERE later.session_id = ?1
                              AND later.rowid > r.rowid)",
            [id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    row.map(|record| {
        check_record(&record)?;
        let run: Run = serde_json::from_str(&record)?;
        Ok(run
            .reason
            .filter(|reason| !reason.trim().is_empty())
            .unwrap_or_else(|| "no reason recorded".into()))
    })
    .transpose()
}

/// Whether waking mail to `id` starts a one-turn answer run rather than a
/// work turn: `id` is a finished or paused child, a child below a paused
/// chat, a root the user paused with one-turn answers on, or a root whose
/// goal is paused with one-turn answers on or blocked other than by an
/// unknown effect. A child paused because its chat could not run answers
/// nothing: it reads its mail in the turn that resumes it.
pub(in crate::agents) fn answers_mail(
    c: &Connection,
    id: SessionId,
    agent: Option<&AgentRecord>,
    live: Option<&Run>,
    paused_root: PausedRootMail,
) -> Result<bool> {
    Ok(match agent {
        None => match goals::active(c, id)? {
            Some(goal) => match goal.checkpoint.status {
                GoalStatusKind::Paused => paused_root == PausedRootMail::OneTurn,
                GoalStatusKind::Blocked => !commands::session_has_unknown(c, id)?,
                _ => false,
            },
            None => {
                paused_root == PausedRootMail::OneTurn
                    && live.is_some_and(|run| run.pause_requested || run.state == RunState::Paused)
            }
        },
        Some(child) => match child.state {
            AgentState::Complete | AgentState::Failed => true,
            AgentState::Paused => match child.paused_by() {
                Some(PauseCause::Environment) => false,
                Some(PauseCause::Ancestor) => paused_ancestor(c, id)?.is_some(),
                _ => true,
            },
            AgentState::Pending | AgentState::Waiting => paused_ancestor(c, id)?.is_some(),
            _ => false,
        },
    })
}

/// Why mail from outside Quip to `id` waits where other waking mail would
/// start a one-turn answer run (see [`answers_mail`]): such a run cannot
/// use the delivering service's tools, so it could not reply. The mail
/// waits for the chat's next full turn instead.
pub(in crate::agents) fn external_hold(
    c: &Connection,
    id: SessionId,
    agent: Option<&AgentRecord>,
    live: Option<&Run>,
    paused_root: PausedRootMail,
) -> Result<Option<HoldReason>> {
    if !answers_mail(c, id, agent, live, paused_root)? {
        return Ok(None);
    }
    let blocked = |reason: &str| HoldReason::Blocked {
        reason: reason.into(),
    };
    Ok(Some(match agent {
        None => match goals::active(c, id)? {
            Some(goal) if goal.checkpoint.status == GoalStatusKind::Blocked => {
                blocked("its goal is blocked")
            }
            _ => HoldReason::UserPaused,
        },
        Some(child) => match child.state {
            AgentState::Complete | AgentState::Failed => blocked("the agent finished its work"),
            AgentState::Paused if child.paused_by() == Some(PauseCause::User) => {
                HoldReason::UserPaused
            }
            AgentState::Paused => blocked("the agent is paused"),
            _ => blocked("a chat above it is paused"),
        },
    }))
}

/// Count a model request of the answer run in `run`, if it is one, so that
/// its bound holds across restarts.
pub(crate) fn count_answer_request(c: &Connection, lease: RunLease) -> Result<()> {
    if let Some(mut record) = answer_record(c, lease.run_id)? {
        record.epoch = Some(lease.epoch);
        record.requests = record.requests.saturating_add(1);
        c.execute(
            "UPDATE agent_turns SET wake = ?2 WHERE run_id = ?1",
            params![lease.run_id.to_string(), json(&record)?],
        )?;
    }
    Ok(())
}

/// Forget that the turn in `run` could not take its turn: the user resumed
/// the run it stopped in.
pub(crate) fn run_resumed(c: &Connection, run: RunId) -> Result<()> {
    if !schema_available(c)? {
        return Ok(());
    }
    c.execute(
        "UPDATE agent_turns SET responded = NULL
         WHERE run_id = ?1 AND settled = 1 AND responded = 0",
        [run.to_string()],
    )?;
    Ok(())
}

/// Record whether the session's mail-started turn in `run` responded: it
/// ended as its executor meant to, or it read the mail that started it
/// before it `failed`. A turn already recorded keeps its record.
pub(in crate::agents) fn record_responded(c: &Connection, run: RunId, failed: bool) -> Result<()> {
    c.execute(
        "UPDATE agent_turns SET responded = NOT ?2 OR
             (SELECT b.read FROM mailbox_cursors b WHERE b.session_id = agent_turns.session_id)
                 >= coalesce(json_extract(cause, '$.sequence'), 0)
         WHERE run_id = ?1 AND mail_started = 1 AND settled = 0 AND responded IS NULL",
        params![run.to_string(), failed],
    )?;
    Ok(())
}

/// The opening of an answer run's mail: why the agent is stopped, that it
/// answers in one turn, the reason its parent gave for pausing it, and the
/// tools it may use. A `busy` run says that the chat's directory is busy.
pub(in crate::agents) fn framing(
    c: &Connection,
    id: SessionId,
    agent: Option<&AgentRecord>,
    record: &AnswerRun,
) -> Result<String> {
    let cause = match agent {
        _ if record.busy => AnswerCause::Busy,
        Some(agent) if matches!(agent.state, AgentState::Complete | AgentState::Failed) => {
            AnswerCause::Finished {
                failed: agent.state == AgentState::Failed,
            }
        }
        Some(agent) => AnswerCause::Paused {
            why: match agent.paused_by() {
                Some(PauseCause::Parent) => "paused by your parent".to_owned(),
                Some(PauseCause::User | PauseCause::Unknown) => "paused by the user".to_owned(),
                Some(PauseCause::System) => {
                    "paused after a tool call with an unknown outcome".to_owned()
                }
                Some(PauseCause::Environment) => {
                    "paused because your working directory or environment snapshot cannot be used"
                        .to_owned()
                }
                Some(PauseCause::Ancestor) | None => match paused_ancestor(c, id)? {
                    Some(ancestor) => {
                        format!("paused because {} is paused", session_label(c, ancestor)?)
                    }
                    None => "paused".to_owned(),
                },
            },
        },
        None => match goals::active(c, id)? {
            Some(goal) if goal.checkpoint.status == GoalStatusKind::Blocked => {
                AnswerCause::GoalBlocked
            }
            _ => AnswerCause::Paused {
                why: "paused by the user".into(),
            },
        },
    };
    // A parent that gave a reason for its pause has the child read it.
    let note = agent
        .filter(|agent| !record.busy && agent.paused_by() == Some(PauseCause::Parent))
        .and_then(|agent| agent.reason.as_deref())
        .filter(|reason| *reason != REQUESTED_PAUSE_REASON)
        .map(|reason| {
            format!(
                "Your parent gave this reason for the pause (JSON string): {}.",
                serde_json::Value::String(reason.to_owned())
            )
        });
    let tools = match record.tools {
        AnswerTools::ReadAndMail => {
            "read, grep, find, ls, load_skill, agent_list, agent_result, agent_mail_read and agent_send (update, question, answer)"
        }
        AnswerTools::MailOnly => {
            "agent_send (update, question, answer), agent_list, agent_result and agent_mail_read"
        }
    };
    Ok(cause.framing_with(tools, note.as_deref()))
}

/// Whether the answer run in `run` ended: its executor's end, or the
/// controller's, recorded whether it responded.
pub(in crate::agents) fn ended(c: &Connection, run: RunId) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_turns
             WHERE run_id = ?1 AND kind = 'answer' AND responded IS NOT NULL)",
        [run.to_string()],
        |row| row.get(0),
    )?)
}

/// End the answer run in `run`: restore the stopped run it resumed, or
/// complete the run it began. The user's own pause during the answer run
/// keeps the run paused and makes the agent's pause the user's. A busy run
/// that the user stopped pauses its pending or waiting agent, and one that
/// staged its mail owes its chat a work turn.
pub(crate) fn end_answer(c: &Connection, mut run: Run, now: TimestampMs) -> Result<Run> {
    let Some(record) = answer_record(c, run.id)? else {
        return Ok(run);
    };
    let executing = matches!(run.state, RunState::Running | RunState::Waiting);
    let ended = ended(c, run.id)?;
    if ended && !executing {
        // The executor's end already restored the run: the controller's end
        // after it changes nothing.
        emit(c, run.session_id, Event::RunChanged(run.clone()), now)?;
        return Ok(run);
    }
    // Esc, or the scheduler's stop of a cancelled or deleted chat.
    let stopped = run.pause_requested;
    // An answer run that ended and was resumed again, as a restart could
    // once do, ends as it did: what it recorded then stands.
    if !ended {
        // A run its executor stopped without the user's pause failed.
        record_responded(c, run.id, !executing && !run.pause_requested)?;
    }
    if executing {
        commands::mark_started_unknown(c, &run, now)?;
        run.epoch = increment(run.epoch)?;
    }
    if !executing && run.pause_requested && record.resumed.is_none() {
        // The user's stop ends an answer run that began its own run: the run
        // completes, and its finished agent or blocked goal stays as it was.
        run.state = RunState::Completed;
        run.reason = None;
        run.pause_reason = None;
        run.pause_requested = false;
        run.model_retry = None;
    } else if !executing && run.pause_requested {
        if let Some(ret) = &record.resumed {
            run.final_response = ret.final_response;
            run.model_retry = ret.model_retry.clone();
        }
        if let Some(mut agent) = find_agent(c, run.session_id)?
            && agent.state == AgentState::Paused
            && agent.paused_by() != Some(PauseCause::User)
        {
            agent.pause_cause = Some(PauseCause::User);
            put_agent(c, &mut agent, now)?;
            notices::transition(
                c,
                &MailLimits::default(),
                DEFAULT_PENDING_MAIL,
                AgentActor::Controller,
                &agent,
                now,
            )?;
        }
    } else {
        match &record.resumed {
            Some(ret) => {
                run.state = ret.state;
                run.reason = ret.reason.clone();
                run.pause_reason = ret.pause_reason.clone();
                run.pause_requested = ret.pause_requested;
                run.final_response = ret.final_response;
                run.model_retry = ret.model_retry.clone();
            }
            None => {
                run.state = RunState::Completed;
                run.reason = None;
                run.model_retry = None;
            }
        }
    }
    if run.state == RunState::Completed
        && c.query_row(
            "SELECT EXISTS(SELECT 1 FROM tools WHERE run_id = ?1 AND state != 'settled')",
            [run.id.to_string()],
            |row| row.get::<_, bool>(0),
        )?
    {
        run.state = RunState::Interrupted;
        run.reason = Some("an answer run left a tool call unsettled".into());
    }
    put_run(c, &run)?;
    emit(c, run.session_id, Event::RunChanged(run.clone()), now)?;
    user_shell::publish_ready(c, run.branch_id, now)?;
    if record.busy {
        end_busy(c, &run, stopped, now)?;
    }
    Ok(run)
}

/// The end of a busy answer run, which took the place of the work turn its
/// mail would have started while the chat's directory was busy. A root, or a
/// pending or waiting agent, keeps its state. When the user stopped the run,
/// the stop is the one Esc makes in the work turn the run replaced: the
/// agent is paused by the user, and the chat is owed nothing. Otherwise, when
/// the run staged that mail, the chat is owed the work turn, which starts
/// once the directory is free.
fn end_busy(c: &Connection, run: &Run, stopped: bool, now: TimestampMs) -> Result<()> {
    let agent = find_agent(c, run.session_id)?;
    if agent
        .as_ref()
        .is_some_and(|agent| !matches!(agent.state, AgentState::Pending | AgentState::Waiting))
    {
        // Paused, finished or cancelled during the run: its own rules apply.
        return Ok(());
    }
    if !stopped {
        // Mail the run staged is the chat's to act on, even if a failure cut
        // the run short before the model replied: no mail is left to wake it.
        c.execute(
            "UPDATE agent_turns SET owes_turn = 1
             WHERE run_id = ?1
               AND (SELECT b.consumed FROM mailbox_cursors b
                    WHERE b.session_id = agent_turns.session_id)
                   >= coalesce(json_extract(cause, '$.sequence'), 0)",
            [run.id.to_string()],
        )?;
        return Ok(());
    }
    turns::clear_owed_turn(c, run.session_id)?;
    if let Some(mut agent) = agent {
        agent.state = AgentState::Paused;
        agent.reason = None;
        agent.pause_cause = Some(PauseCause::User);
        put_agent(c, &mut agent, now)?;
        notices::transition(
            c,
            &MailLimits::default(),
            DEFAULT_PENDING_MAIL,
            AgentActor::User,
            &agent,
            now,
        )?;
    }
    Ok(())
}

/// Give the call `call_id` a result without executing it, in an answer run.
#[allow(clippy::too_many_arguments)]
pub(crate) fn settle_unrun(
    c: &Connection,
    lease: RunLease,
    call_id: &str,
    name: &str,
    arguments: &serde_json::Value,
    disposition: UnrunCall,
    expected_revision: Revision,
    node_id: NodeId,
    now: TimestampMs,
) -> Result<ToolInvocation> {
    let run = commands::executing_run(c, lease, true)?;
    let Some(record) = answer_record(c, run.id)? else {
        return Err(StoreError::Conflict(
            "only an answer run settles calls it does not run".into(),
        ));
    };
    let existing: Option<String> = c
        .query_row(
            "SELECT record FROM tools WHERE run_id = ?1 AND call_id = ?2",
            params![run.id.to_string(), call_id],
            |row| row.get(0),
        )
        .optional()?;
    let existing = existing
        .map(|raw| {
            check_record(&raw)?;
            Ok::<ToolInvocation, StoreError>(serde_json::from_str(&raw)?)
        })
        .transpose()?;
    if let Some(tool) = &existing {
        if tool.name != name || tool.arguments != *arguments {
            return Err(StoreError::Conflict(
                "stored tool invocation disagrees with the call".into(),
            ));
        }
        if tool.result_node_id.is_some() {
            emit(c, run.session_id, Event::ToolChanged(tool.clone()), now)?;
            return Ok(tool.clone());
        }
    }
    let text = match disposition {
        UnrunCall::Skipped => NOT_RUN.to_owned(),
        UnrunCall::UnknownPlaceholder => {
            let reason = record
                .resumed
                .as_ref()
                .and_then(|ret| ret.reason.clone())
                .or(run.reason.clone())
                .unwrap_or_else(|| "no reason recorded".into());
            format!(
                "Outcome unknown: this call was stopped after it started ({reason}). It may have taken effect. Inspect the current state before proceeding. Do not repeat it without verifying that it is still needed and safe."
            )
        }
    };
    let outcome = ToolOutcome {
        content: vec![ContentBlock::text(text)],
        is_error: true,
        structured_content: serde_json::Value::Null,
    };
    let mut tool = match (disposition, existing) {
        (UnrunCall::Skipped, None) => {
            let tool = ToolInvocation {
                id: ToolInvocationId::new(),
                run_id: run.id,
                session_id: run.session_id,
                call_id: call_id.to_owned(),
                name: name.to_owned(),
                arguments: arguments.clone(),
                effect: EffectKind::Unknown,
                state: ToolState::Settled,
                process: None,
                outcome: Some(outcome.clone()),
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
        (UnrunCall::Skipped, Some(mut tool)) if tool.state == ToolState::Prepared => {
            tool.state = ToolState::Settled;
            tool.outcome = Some(outcome.clone());
            tool
        }
        (UnrunCall::UnknownPlaceholder, Some(tool)) if tool.state == ToolState::OutcomeUnknown => {
            tool
        }
        _ => {
            return Err(StoreError::Conflict(
                "the call's recorded state does not allow this result".into(),
            ));
        }
    };
    commands::apply(
        c,
        &Command::AppendNode {
            session_id: run.session_id,
            branch_id: run.branch_id,
            expected_revision,
            id: node_id,
            payload: NodePayload::Message(outcome.message(call_id.to_owned())),
            lease: Some(lease),
            consume_mail: None,
        },
        now,
    )?;
    tool.result_node_id = Some(node_id);
    put_tool(c, &tool)?;
    emit(c, run.session_id, Event::ToolChanged(tool.clone()), now)?;
    Ok(tool)
}

/// Why accepted mail to `id` would wait for the user now, if it would:
/// the engine is stopped, a root chat is paused, blocked or interrupted, or
/// the recipient could not take its last turn.
pub(in crate::agents) fn hold_reason(
    c: &Connection,
    id: SessionId,
    engine_available: bool,
    paused_root: PausedRootMail,
) -> Result<Option<HoldReason>> {
    let live = commands::live_run(c, id)?;
    if live
        .as_ref()
        .is_some_and(|run| matches!(run.state, RunState::Running | RunState::Waiting))
    {
        return Ok(None);
    }
    if !engine_available {
        return Ok(Some(HoldReason::EngineStopped));
    }
    let agent = find_agent(c, id)?;
    if agent.is_none()
        && let Some(run) = &live
    {
        let resumes = run.state == RunState::Interrupted
            && !run.pause_requested
            && c.query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_turns WHERE run_id = ?1 AND settled = 0)",
                [run.id.to_string()],
                |row| row.get::<_, bool>(0),
            )?;
        let paused = run.pause_requested || run.state == RunState::Paused;
        // A root the user paused answers in one turn when that is on.
        if !resumes && !(paused && paused_root == PausedRootMail::OneTurn) {
            return Ok(Some(match run.state {
                // Resuming needs the unknown call reconciled first, however
                // the run stopped, so the hold names that action.
                _ if commands::session_has_unknown(c, id)? => HoldReason::UnknownEffect,
                _ if paused => HoldReason::UserPaused,
                RunState::Blocked => HoldReason::Blocked {
                    reason: run
                        .reason
                        .clone()
                        .unwrap_or_else(|| "no reason recorded".into()),
                },
                _ => HoldReason::Interrupted,
            }));
        }
    }
    // A turn that could not read its mail holds later mail only where an
    // answer run would read it; a work turn starts regardless.
    if !answers_mail(c, id, agent.as_ref(), live.as_ref(), paused_root)? {
        return Ok(None);
    }
    Ok(broken(c, id)?.map(|reason| HoldReason::RecipientBroken { reason }))
}

/// Tell each agent whose mail to `id` is still unread that it is held, once
/// for the run that left `id` in a state that holds it. Mail that was held
/// when it was accepted said so in its receipt.
pub(in crate::agents) fn notify_held(
    c: &Connection,
    limits: &MailLimits,
    run: RunId,
    engine_available: bool,
    paused_root: PausedRootMail,
    now: TimestampMs,
) -> Result<()> {
    if !schema_available(c)? {
        return Ok(());
    }
    let id = crate::run(c, run)?.session_id;
    let view = MailView {
        engine_available,
        provider_wakes: true,
        paused_root,
    };
    let Some(reason) = hold_reason(c, id, view.admits(c, id)?, paused_root)? else {
        return Ok(());
    };
    let rows: Vec<(String, String)> = {
        let mut statement = c.prepare(
            "SELECT m.sender, m.id FROM mail m JOIN agent_mail a ON a.id = m.id
                 JOIN mailbox_cursors b ON b.session_id = m.recipient
             WHERE m.recipient = ?1 AND m.sequence > b.read AND m.sender != m.recipient
               AND json_extract(a.record, '$.origin') = 'agent'
               AND coalesce(json_extract(a.delivery, '$.decision.kind'), '') != 'held'
             ORDER BY m.sender, m.sequence",
        )?;
        statement
            .query_map([id.to_string()], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    let mut senders: Vec<(SessionId, Vec<MailId>)> = Vec::new();
    for (sender, mail) in rows {
        let sender: SessionId = sender
            .parse()
            .map_err(|_| StoreError::Corrupt("invalid mail sender".into()))?;
        let mail: MailId = mail
            .parse()
            .map_err(|_| StoreError::Corrupt("invalid mail ID".into()))?;
        match senders.last_mut() {
            Some((last, ids)) if *last == sender => ids.push(mail),
            _ => senders.push((sender, vec![mail])),
        }
    }
    for (sender, mut mail) in senders {
        mail.truncate(32);
        notices::send_status(
            c,
            limits,
            DEFAULT_PENDING_MAIL,
            (id, sender),
            MailEvent::Held {
                mail,
                reason: reason.clone(),
            },
            &format!("held:{run}"),
            now,
        )?;
    }
    Ok(())
}

/// The name of an unknown-outcome tool call in `id`, for messages that ask
/// the user to reconcile it.
pub(in crate::agents) fn unknown_tool(c: &Connection, id: SessionId) -> Result<Option<String>> {
    let record: Option<String> = c
        .query_row(
            "SELECT record FROM tools WHERE session_id = ?1 AND state = 'outcome_unknown'
             ORDER BY id LIMIT 1",
            [id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    record
        .map(|raw| {
            check_record(&raw)?;
            let tool: ToolInvocation = serde_json::from_str(&raw)?;
            Ok(format!("{} ({})", tool.name, tool.id))
        })
        .transpose()
}

/// A parent resumes a child it paused, reopens a finished child, or gives a
/// live child a new objective.
#[allow(clippy::too_many_arguments)]
pub(in crate::agents) fn follow_up(
    c: &Connection,
    limits: &MailLimits,
    actor: AgentActor,
    policy: &AgentPolicy,
    blobs: &BlobStore,
    id: AgentId,
    mail: Option<&AgentMail>,
    now: TimestampMs,
) -> Result<(AgentCommandResult, Option<mail::AcceptedMail>)> {
    let AgentActor::Session { id: parent, .. } = actor else {
        return Err(StoreError::Invalid(
            "only a parent agent can follow up on its child".into(),
        ));
    };
    require_sender(c, actor, parent, Purpose::Work)?;
    let mut child = find_agent(c, id)?.ok_or_else(|| missing_agent(id))?;
    if child.parent_id != parent {
        return Err(StoreError::Invalid(format!(
            "{} is not your direct child.",
            session_label(c, id)?
        )));
    }
    if let Some(mail) = mail
        && (mail.from != parent
            || mail.to != id
            || !(mail.kind == MailKind::Redirect
                || (matches!(child.state, AgentState::Complete | AgentState::Failed)
                    && mail.kind == MailKind::Question
                    && mail.reply_to.is_none()
                    && mail.attachments.is_empty())))
    {
        return Err(StoreError::Invalid(
            "Use question only to reopen a completed or failed direct child. Use objective for new work."
                .into(),
        ));
    }
    let name = session_label(c, id)?;
    let send = |mail: &AgentMail| -> Result<(AgentCommandResult, Option<mail::AcceptedMail>)> {
        let accepted = mail::send(
            c,
            limits,
            actor,
            policy,
            blobs,
            mail,
            now,
            mail.kind == MailKind::Question,
        )?;
        Ok((
            AgentCommandResult::Mail(Box::new(accepted.envelope.clone())),
            Some(accepted),
        ))
    };
    match child.state {
        AgentState::Paused => {
            match child.paused_by() {
                Some(PauseCause::User | PauseCause::Unknown) => {
                    return Err(StoreError::Conflict(format!(
                        "{name} was paused by the user. Send it mail to ask something (it answers in one turn), or ask the user to resume it."
                    )));
                }
                Some(PauseCause::Ancestor) => {
                    let ancestor = match paused_ancestor(c, id)? {
                        Some(ancestor) => session_label(c, ancestor)?,
                        None => "the chat above it".into(),
                    };
                    return Err(StoreError::Conflict(format!(
                        "{name} resumes automatically when {ancestor} resumes."
                    )));
                }
                _ => {}
            }
            if let Some(tool) = unknown_tool(c, id)? {
                return Err(StoreError::Conflict(format!(
                    "The user must reconcile {tool} first (quip agents reconcile)."
                )));
            }
            require_executor_stopped(c, id, true)?;
            child.state = AgentState::Pending;
            child.reason = None;
            child.pause_cause = None;
            put_agent(c, &mut child, now)?;
            notices::resumed(
                c,
                limits,
                policy.max_pending_mail.get(),
                &child,
                notices::Resumer::Parent,
                now,
            )?;
            match mail {
                Some(mail) => send(mail),
                None => Ok((AgentCommandResult::Agent(Box::new(child)), None)),
            }
        }
        AgentState::Complete | AgentState::Failed => match mail {
            Some(mail) => send(mail),
            None => Err(StoreError::Conflict(format!(
                "{name} finished. Use agent_follow_up with question for one reply or objective for new work."
            ))),
        },
        AgentState::Cancelled => Err(StoreError::Conflict(format!(
            "{name} was cancelled. Use agent_spawn for new work."
        ))),
        AgentState::Pending | AgentState::Running | AgentState::Waiting => match mail {
            Some(mail) => send(mail),
            None => Err(StoreError::Conflict(format!("{name} is not paused."))),
        },
    }
}
