//! Status mail: Quip's own reports on an agent, sent in the transaction that
//! changes it, so a parent hears about every finish, failure, cancellation,
//! pause and resume as a conversation turn.

use super::*;

/// The longest summary a `Completed` status repeats, in bytes.
const SUMMARY_BYTES: usize = 2 * 1024;
/// The most unread message IDs one `Undelivered` notice lists.
const UNDELIVERED_IDS: u32 = 32;

/// Send `event` as status mail from `from` to `to`. Its ID derives from the
/// pair and `key`, so a retried transition sends nothing new. Status mail may
/// exceed the recipient's limit on unread messages by the system headroom;
/// past that the recipient already has more than it can read, and the notice
/// is dropped rather than failing the transition it reports. A notice that
/// starts a turn counts only the unread mail that holds the next one; a
/// quiet notice counts every unread message, so quiet notes stay bounded.
pub(in crate::agents) fn send_status(
    c: &Connection,
    limits: &MailLimits,
    cap: u16,
    (from, to): (SessionId, SessionId),
    event: MailEvent,
    key: &str,
    now: TimestampMs,
) -> Result<Option<MailId>> {
    send_with_body(c, limits, cap, (from, to), event, key, None, false, now)
}

/// Report how a background job of `session` ended, to the session itself,
/// with `body` and the job's full output, if any, attached. It wakes the
/// session.
#[allow(clippy::too_many_arguments)]
pub(in crate::agents) fn send_job_notice(
    c: &Connection,
    limits: &MailLimits,
    cap: u16,
    session: SessionId,
    event: MailEvent,
    key: &str,
    body: String,
    attachments: Vec<BlobRef>,
    now: TimestampMs,
) -> Result<Option<MailId>> {
    send_with_body(
        c,
        limits,
        cap,
        (session, session),
        event,
        key,
        Some((body, attachments)),
        false,
        now,
    )
}

/// Like `send_status`, with `body` in place of the event's usual text.
#[allow(clippy::too_many_arguments)]
pub(in crate::agents) fn send_notice(
    c: &Connection,
    limits: &MailLimits,
    cap: u16,
    parties: (SessionId, SessionId),
    event: MailEvent,
    key: &str,
    body: String,
    now: TimestampMs,
) -> Result<Option<MailId>> {
    send_with_body(
        c,
        limits,
        cap,
        parties,
        event,
        key,
        Some((body, Vec::new())),
        false,
        now,
    )
}

/// Like `send_notice`, for a report its recipient reads at its next turn
/// for another reason, or the user reads in the chat.
#[allow(clippy::too_many_arguments)]
pub(in crate::agents) fn send_quiet_notice(
    c: &Connection,
    limits: &MailLimits,
    cap: u16,
    parties: (SessionId, SessionId),
    event: MailEvent,
    key: &str,
    body: String,
    now: TimestampMs,
) -> Result<Option<MailId>> {
    send_with_body(
        c,
        limits,
        cap,
        parties,
        event,
        key,
        Some((body, Vec::new())),
        true,
        now,
    )
}

#[allow(clippy::too_many_arguments)]
fn send_with_body(
    c: &Connection,
    limits: &MailLimits,
    cap: u16,
    (from, to): (SessionId, SessionId),
    event: MailEvent,
    key: &str,
    body_text: Option<(String, Vec<BlobRef>)>,
    quiet: bool,
    now: TimestampMs,
) -> Result<Option<MailId>> {
    let id = derived_id(from, to, key);
    if c.query_row(
        "SELECT EXISTS(SELECT 1 FROM mail WHERE id = ?1)",
        [id.to_string()],
        |row| row.get::<_, bool>(0),
    )? {
        return Ok(Some(id));
    }
    let target = session(c, to)?;
    if target.archived
        || find_agent(c, to)?.is_some_and(|agent| agent.state == AgentState::Cancelled)
    {
        return Ok(None);
    }
    // A session's notes to itself are read at its next turn for another
    // reason, such as the resume they report, unless they are that reason.
    let quiet = quiet || event.quiet() || (from == to && !event.wakes_its_subject());
    let unread = if quiet {
        let cursor = mailbox(c, to)?;
        cursor.accepted.saturating_sub(cursor.consumed)
    } else {
        mail::waking_unread(c, to)?
    };
    let limit = u64::from(cap) + u64::from(limits.system_headroom);
    if unread >= limit {
        // Only the turn being claimed can drain a full page of quiet
        // mail. Reserve one extra quiet slot for its actual timer prompt.
        // Waking mail has its own allowance and can arrive after the
        // quiet slots have filled.
        let timer = quiet
            && from == to
            && matches!(
                event,
                MailEvent::WaitTimedOut {
                    wait: AgentWait::Timer { .. }
                }
            );
        if !timer || unread.saturating_sub(mail::waking_unread(c, to)?) > limit {
            return Ok(None);
        }
    }
    let (body, attachments) = match body_text {
        Some(given) => given,
        None => (body(c, from, to, &event)?, Vec::new()),
    };
    let mail = AgentMail {
        id,
        from,
        to,
        reply_to: None,
        kind: MailKind::Status,
        body,
        attachments,
    };
    // Group progress reminders under the first one. The correlation
    // index then finds the latest notice without scanning a chat's mail.
    let correlation = match &event {
        MailEvent::JobRunning { job, .. } => derived_id(from, to, &jobs::reminder_key(*job)),
        _ => id,
    };
    let mut context = AgentMailContext::new(id, correlation, AgentMailOrigin::System);
    context.quiet = quiet;
    // A report that needs attention ends update-only exchanges on its edge,
    // as any other kind of message does.
    if delivery::ends_chatter(&mail, context.origin, Some(&event)) {
        delivery::reset_chatter(c, from, to)?;
    }
    context.event = Some(event);
    mail::insert(c, &mail, context, None, increment(last_sequence(c)?)?, now)?;
    Ok(Some(id))
}

/// A notice ID that the same report always takes.
pub(in crate::agents) fn derived_id(from: SessionId, to: SessionId, key: &str) -> MailId {
    let digest = Sha256::new()
        .chain_update(b"quip-status-mail\0")
        .chain_update(from.0.as_bytes())
        .chain_update(to.0.as_bytes())
        .chain_update(key.as_bytes())
        .finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    MailId(uuid::Builder::from_custom_bytes(bytes).into_uuid())
}

/// The text a status message carries, for readers that show only bodies.
fn body(c: &Connection, from: SessionId, to: SessionId, event: &MailEvent) -> Result<String> {
    let name = if from == to {
        "You".to_owned()
    } else {
        session_label(c, from)?
    };
    let result_call = format!(r#"agent_result {{"agent_id": "{from}"}}"#);
    Ok(match event {
        MailEvent::Completed {
            summary,
            result_mail: Some(result),
        } => format!(
            "{name} completed its assignment and reported in result message {result}. {}\nFull result: {result_call}",
            if summary.trim().is_empty() {
                String::new()
            } else {
                format!("Summary: {summary}")
            }
        ),
        MailEvent::Completed { summary, .. } => {
            format!(
                "{name} completed its assignment. Summary: {summary}\nFull result: {result_call}"
            )
        }
        MailEvent::Failed { reason } => {
            format!("{name} failed: {reason}\nInspect it with {result_call}")
        }
        MailEvent::Cancelled { reason } => format!("{name} was cancelled: {reason}"),
        MailEvent::Paused {
            cause: PauseCause::User,
        } => format!("{name} was paused by the user. It does no work until the user resumes it."),
        MailEvent::Paused {
            cause: PauseCause::Environment,
        } => {
            let reason = find_agent(c, from)?
                .and_then(|agent| agent.reason)
                .unwrap_or_else(|| "its chat cannot run".into());
            format!(
                "{name} is paused ({reason}). It resumes on its own once its working directory and environment snapshot can be used."
            )
        }
        MailEvent::Paused { .. } => {
            let reason = find_agent(c, from)?
                .and_then(|agent| agent.reason)
                .unwrap_or_else(|| "no reason recorded".into());
            format!(
                "{name} was paused by Quip ({reason}). It does no work until the user resumes it."
            )
        }
        MailEvent::Resumed { .. } if from == to => {
            "The user resumed you. Continue your assignment.".into()
        }
        MailEvent::Resumed { .. } => format!("The user resumed {name}."),
        MailEvent::Undelivered { mail, reason, .. } => {
            let ids = mail.iter().map(MailId::to_string).collect::<Vec<_>>();
            let plural = if mail.len() == 1 {
                "message"
            } else {
                "messages"
            };
            format!(
                "{} {plural} you sent to {name} will not be read: {name} {reason}. Unread: {}.",
                mail.len(),
                ids.join(", ")
            )
        }
        MailEvent::Held { mail, reason } => {
            let ids = mail.iter().map(MailId::to_string).collect::<Vec<_>>();
            let plural = if mail.len() == 1 {
                "message"
            } else {
                "messages"
            };
            let why = match reason {
                HoldReason::EngineStopped => "the engine is stopped".to_owned(),
                HoldReason::UserPaused => format!("{name} is paused by the user"),
                HoldReason::UnknownEffect => {
                    format!("{name} waits for the user to reconcile a tool call")
                }
                HoldReason::Blocked { reason } => format!("{name} is blocked ({reason})"),
                HoldReason::Interrupted => {
                    format!("{name} was interrupted and waits for the user to resume it")
                }
                HoldReason::RecipientBroken { reason } => {
                    format!("{name} could not take a turn ({reason})")
                }
                HoldReason::ChainLimit => {
                    "the exchange reached its limit of one-turn answers".to_owned()
                }
                HoldReason::Unknown => "of a reason this version cannot read".to_owned(),
            };
            format!(
                "{} {plural} you sent to {name} {} held: {why}. {name} reads them when that changes. Held: {}.",
                mail.len(),
                if mail.len() == 1 { "is" } else { "are" },
                ids.join(", ")
            )
        }
        MailEvent::Reconciled {
            name: tool,
            succeeded,
            ..
        } => format!(
            "The user settled the outcome of {tool}: it {}.",
            if *succeeded { "succeeded" } else { "failed" }
        ),
        MailEvent::UserActed { .. }
        | MailEvent::WaitTimedOut { .. }
        | MailEvent::Cycle { .. }
        | MailEvent::Reminder { .. }
        | MailEvent::Monitor { .. }
        | MailEvent::JobRunning { .. }
        | MailEvent::JobExited { .. }
        | MailEvent::JobLost { .. } => {
            return Err(StoreError::Invalid(
                "this notice carries its own text".into(),
            ));
        }
        MailEvent::Unknown => "Quip reported a change you cannot read in this version.".into(),
    })
}

/// The longest part of a message a user-acted notice quotes, in bytes.
const USER_ACTED_BYTES: usize = 4 * 1024;

/// Tell the session the user acted as what the user sent for it: a quiet
/// note to itself, read at its next turn, that quotes `mail`.
pub(in crate::agents) fn user_acted(
    c: &Connection,
    limits: &MailLimits,
    cap: u16,
    mail: &AgentMail,
    now: TimestampMs,
) -> Result<Option<MailId>> {
    let peer = session_label(c, mail.to)?;
    let reply = mail
        .reply_to
        .map(|id| format!(", replying to {}", short_id(id)))
        .unwrap_or_default();
    let text = format!(
        "The user, acting as you, sent {} {} to {peer}{reply}:\n{}",
        mail.kind.as_str(),
        short_id(mail.id),
        truncate(&mail.body, USER_ACTED_BYTES)
    );
    send_with_body(
        c,
        limits,
        cap,
        (mail.from, mail.from),
        MailEvent::UserActed {
            mail: mail.id,
            mail_kind: mail.kind,
            peer: mail.to,
        },
        &format!("user-acted:{}", mail.id),
        Some((text, Vec::new())),
        false,
        now,
    )
}

/// Report a child's transition to its parent, from the child.
pub(in crate::agents) fn transition(
    c: &Connection,
    limits: &MailLimits,
    cap: u16,
    actor: AgentActor,
    child: &AgentRecord,
    quiet: bool,
    now: TimestampMs,
) -> Result<()> {
    let key = |event: &str| format!("{event}:{}", child.revision);
    let send = |event, name: &str| {
        send_with_body(
            c,
            limits,
            cap,
            (child.id, child.parent_id),
            event,
            &key(name),
            None,
            quiet,
            now,
        )
        .map(drop)
    };
    let reason = || {
        child
            .reason
            .clone()
            .filter(|reason| !reason.trim().is_empty())
            .unwrap_or_else(|| "no reason recorded".into())
    };
    match child.state {
        AgentState::Complete => {
            let result_mail = c
                .query_row(
                    "SELECT m.id FROM mail m JOIN agent_mail a ON a.id = m.id
                     WHERE m.sender = ?1 AND a.first_event > ?2
                       AND json_extract(m.record, '$.mail.kind') = 'result'
                     ORDER BY a.first_event DESC LIMIT 1",
                    params![child.id.to_string(), sql_integer(child.assignment_event)?],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .map(|id| {
                    id.parse::<MailId>()
                        .map_err(|_| StoreError::Corrupt("invalid result mail ID".into()))
                })
                .transpose()?;
            let summary = match (&child.result, result_mail) {
                (_, Some(_)) => String::new(),
                (Some(result), None) => truncate(&result.summary, SUMMARY_BYTES),
                (None, None) => reason(),
            };
            send(
                MailEvent::Completed {
                    summary,
                    result_mail,
                },
                "completed",
            )
        }
        AgentState::Failed => send(MailEvent::Failed { reason: reason() }, "failed"),
        AgentState::Paused => match child.paused_by() {
            Some(cause @ (PauseCause::User | PauseCause::System)) => {
                send(MailEvent::Paused { cause }, "paused")
            }
            // A parent knows about the pause it asked for, and a pause above
            // the parent pauses the parent too. A pause because the chat
            // could not run is reported where it is made, with its fix.
            _ => Ok(()),
        },
        AgentState::Pending if actor == AgentActor::User => {
            send(MailEvent::Resumed { by_user: true }, "resumed")?;
            resumed(c, limits, cap, child, Resumer::User, now)
        }
        _ => Ok(()),
    }
}

/// Tell `agent`'s parent that Quip paused it because its chat cannot run:
/// `problem`, how to fix it, and that it resumes on its own after the fix.
/// The fix in the root chat is named only when it reaches the agent: a
/// directory chosen there moves descendants that share the root's stored
/// directory, and the root asks for one only when its own directory is the
/// missing one; `/env refresh` there rebinds descendants that share the
/// root's snapshot. The notice takes the agent's revision as its key, so a
/// pause repeated for the same problem sends nothing new and each change of
/// problem sends one. It names a path or a problem kind, never a variable or
/// value.
pub(in crate::agents) fn environment_paused(
    c: &Connection,
    limits: &MailLimits,
    cap: u16,
    agent: &AgentRecord,
    problem: &BindingProblem,
    now: TimestampMs,
) -> Result<()> {
    let name = session_label(c, agent.id)?;
    let id = agent.id;
    let chat = session(c, id)?;
    let root = session(c, chat.root_id)?;
    let body = match problem {
        BindingProblem::MissingDirectory { path } => {
            let root_fix = if chat.cwd == root.cwd && root.effective_cwd() == path {
                ", or resume the root chat in the TUI and choose a directory"
            } else {
                ""
            };
            format!(
                "{name} is paused: its working directory {path} does not exist. Run `quip session refresh-env {id} --cwd DIR`{root_fix}; it resumes on its own after the fix."
            )
        }
        BindingProblem::Environment(problem) => {
            let terminal = if *problem == EnvironmentProblem::InvalidShell {
                " from a terminal with a valid SHELL"
            } else {
                ""
            };
            let phrase = problem_phrase(*problem);
            if chat.environment == root.environment {
                format!(
                    "{name} is paused: {phrase}. Run /env refresh in the root chat in the TUI, or `quip session refresh-env {id}`{terminal}; it resumes on its own after the fix."
                )
            } else {
                format!(
                    "{name} is paused: {phrase}. Run `quip session refresh-env {id}`{terminal}; it resumes on its own after the fix."
                )
            }
        }
    };
    send_notice(
        c,
        limits,
        cap,
        (agent.id, agent.parent_id),
        MailEvent::Paused {
            cause: PauseCause::Environment,
        },
        &format!("paused:{}", agent.revision),
        body,
        now,
    )
    .map(drop)
}

/// What is wrong with an agent's snapshot, as a clause about the agent.
fn problem_phrase(problem: EnvironmentProblem) -> &'static str {
    match problem {
        EnvironmentProblem::NotBound => "its chat has no captured environment",
        EnvironmentProblem::Missing => "its environment snapshot is missing",
        EnvironmentProblem::Unreadable => "its environment snapshot cannot be read",
        EnvironmentProblem::Invalid => {
            "its environment snapshot is not a snapshot this build can read"
        }
        EnvironmentProblem::InvalidShell => {
            "its environment snapshot's SHELL is not an existing absolute file"
        }
        EnvironmentProblem::Unknown => "its environment snapshot cannot be used",
    }
}

/// Who ended an agent's pause, for the note that tells it so.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::agents) enum Resumer {
    User,
    Parent,
    /// No chat above it is paused any longer.
    Ancestor,
    /// Its chat can run again after a pause because it could not.
    Environment,
    /// A resume whose own note an answer run read, or did not get.
    Unknown,
}

/// Tell `agent` that its pause ended and its assignment continues, in a
/// quiet note to itself that its resumed run reads before its first model
/// request. An answer run that is executing does not read it: the run that
/// resumes the assignment after it gets the note instead.
pub(in crate::agents) fn resumed(
    c: &Connection,
    limits: &MailLimits,
    cap: u16,
    agent: &AgentRecord,
    by: Resumer,
    now: TimestampMs,
) -> Result<()> {
    if let Some(run) = commands::live_run(c, agent.id)?
        && matches!(run.state, RunState::Running | RunState::Waiting)
        && answer_record(c, run.id)?.is_some()
    {
        return Ok(());
    }
    let text = match by {
        Resumer::User => "The user resumed you. Continue your assignment.",
        Resumer::Parent => "Your parent resumed you. Continue your assignment.",
        Resumer::Ancestor => {
            "The chat above you was resumed, so you are resumed too. Continue your assignment."
        }
        Resumer::Environment => {
            "Your working directory and environment snapshot can be used again, so you are resumed. Continue your assignment."
        }
        Resumer::Unknown => "Your pause ended. Continue your assignment.",
    };
    send_with_body(
        c,
        limits,
        cap,
        (agent.id, agent.id),
        MailEvent::Resumed {
            by_user: by == Resumer::User,
        },
        &format!("resumed:{}", agent.revision),
        Some((text.into(), Vec::new())),
        false,
        now,
    )
    .map(drop)
}

/// Whether `id` has a note about its resume that it has not read yet.
pub(in crate::agents) fn resume_unread(c: &Connection, id: SessionId) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM mail m JOIN agent_mail a ON a.id = m.id
             JOIN mailbox_cursors b ON b.session_id = m.recipient
         WHERE m.recipient = ?1 AND m.sender = ?1 AND m.sequence > b.consumed
           AND json_extract(a.record, '$.event.kind') = 'resumed')",
        [id.to_string()],
        |row| row.get(0),
    )?)
}

/// Tell `recipient`'s parent that it was cancelled, and the agents whose
/// mail it never read that their mail is lost. A correspondent that is itself
/// cancelled or deleted gets nothing.
pub(in crate::agents) fn cancelled(
    c: &Connection,
    limits: &MailLimits,
    cap: u16,
    recipient: &AgentRecord,
    quiet: bool,
    now: TimestampMs,
) -> Result<()> {
    let reason = recipient
        .reason
        .clone()
        .unwrap_or_else(|| "no reason recorded".into());
    send_with_body(
        c,
        limits,
        cap,
        (recipient.id, recipient.parent_id),
        MailEvent::Cancelled {
            reason: reason.clone(),
        },
        &format!("cancelled:{}", recipient.revision),
        None,
        quiet,
        now,
    )?;
    let read = mailbox(c, recipient.id)?.read;
    let rows: Vec<(String, String)> = {
        let mut statement = c.prepare(
            "SELECT m.sender, m.id FROM mail m JOIN agent_mail a ON a.id = m.id
             WHERE m.recipient = ?1 AND m.sequence > ?2
               AND json_extract(a.record, '$.origin') = 'agent'
             ORDER BY m.sender, m.sequence",
        )?;
        statement
            .query_map(
                params![recipient.id.to_string(), sql_integer(read)?],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
            .collect::<rusqlite::Result<_>>()?
    };
    let mut senders: Vec<(SessionId, Vec<MailId>)> = Vec::new();
    for (sender, id) in rows {
        let sender: SessionId = sender
            .parse()
            .map_err(|_| StoreError::Corrupt("invalid mail sender".into()))?;
        let id: MailId = id
            .parse()
            .map_err(|_| StoreError::Corrupt("invalid mail ID".into()))?;
        match senders.last_mut() {
            Some((last, ids)) if *last == sender => ids.push(id),
            _ => senders.push((sender, vec![id])),
        }
    }
    for (sender, mut mail) in senders {
        mail.truncate(UNDELIVERED_IDS as usize);
        send_status(
            c,
            limits,
            cap,
            (recipient.id, sender),
            MailEvent::Undelivered {
                recipient: recipient.id,
                mail,
                reason: format!("was cancelled ({reason})"),
            },
            &format!("undelivered:{}", recipient.revision),
            now,
        )?;
    }
    Ok(())
}

fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}
