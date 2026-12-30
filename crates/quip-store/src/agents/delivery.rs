//! What accepted mail does next: wake its recipient, wait for a boundary, a
//! rate limit or the user, and how update-only exchanges are bounded.

use super::*;

/// Rate limits on turns that agent mail starts. They defer turns and never
/// drop mail, and user-origin mail is exempt from spacing and the cap. They
/// are not work budgets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MailLimits {
    /// The least time between the settlement of a session's mail-started turn
    /// and the start of its next one, in milliseconds.
    pub spacing_ms: u64,
    /// The most mail-started turns a session starts in any rolling hour. Zero
    /// lifts the cap.
    pub hourly_cap: u32,
    /// Consecutive update-only steps on a parent/child edge, on either side,
    /// after which updates, and status mail about pauses and resumes, on that
    /// edge no longer start or continue a turn.
    pub chatter_limit: u32,
    /// How far Quip's own status mail may exceed a recipient's limit on
    /// unread messages.
    pub system_headroom: u16,
    /// How long after a waited-for question arrived its idle recipient gets
    /// the first reminder, in milliseconds. The second and last follows as
    /// long again later.
    pub reminder_ms: u64,
}

impl Default for MailLimits {
    fn default() -> Self {
        Self {
            spacing_ms: 2_000,
            hourly_cap: 240,
            chatter_limit: 4,
            system_headroom: 64,
            reminder_ms: 300_000,
        }
    }
}

const HOUR_MS: u64 = 60 * 60 * 1_000;
/// Nodes read back from a final boundary to classify the step that ended.
const STEP_SCAN_NODES: usize = 64;

/// When the session's latest mail-started turn settled.
pub(super) const LATEST_MAIL_TURN: &str = "SELECT settled_at FROM agent_turns
     WHERE session_id = ?1 AND mail_started = 1 AND started_at IS NOT NULL
     ORDER BY started_at DESC LIMIT 1";

/// When the session started the mail-started turn that is `?3` turns older
/// than its latest within the hour after `?2`.
pub(super) const HOURLY_MAIL_TURNS: &str = "SELECT started_at FROM agent_mail_starts
     WHERE session_id = ?1 AND started_at > ?2
     ORDER BY started_at DESC LIMIT 1 OFFSET ?3";

/// Log that a mail-started turn of `id` began in `run` at `now`, for the
/// hourly cap, and forget its starts that the cap no longer counts.
pub(in crate::agents) fn log_mail_start(
    c: &Connection,
    id: SessionId,
    run: RunId,
    now: TimestampMs,
) -> Result<()> {
    c.execute(
        "DELETE FROM agent_mail_starts WHERE session_id = ?1 AND started_at <= ?2",
        params![id.to_string(), sql_integer(now.saturating_sub(HOUR_MS))?],
    )?;
    c.execute(
        "INSERT INTO agent_mail_starts(session_id, started_at, run_id) VALUES (?1, ?2, ?3)",
        params![id.to_string(), sql_integer(now)?, run.to_string()],
    )?;
    Ok(())
}

/// The earliest time rate limits let a mail-started turn begin for `id`, if
/// that is later than `now`. Unread user-origin mail is exempt.
pub(in crate::agents) fn deferral(
    c: &Connection,
    limits: &MailLimits,
    id: SessionId,
    now: TimestampMs,
) -> Result<Option<TimestampMs>> {
    let user_pending: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM mail m JOIN agent_mail a ON a.id = m.id
             JOIN mailbox_cursors b ON b.session_id = m.recipient
         WHERE m.recipient = ?1 AND m.sequence > b.consumed
           AND json_extract(a.record, '$.origin') = 'user')",
        [id.to_string()],
        |row| row.get(0),
    )?;
    if user_pending {
        return Ok(None);
    }
    // Mail-started turns of one session run one at a time, so the latest to
    // start is the latest to settle.
    let settled: Option<Option<i64>> = c
        .query_row(LATEST_MAIL_TURN, [id.to_string()], |row| row.get(0))
        .optional()?;
    let mut until = settled
        .flatten()
        .filter(|_| limits.spacing_ms > 0)
        .map(|at| (at.max(0) as u64).saturating_add(limits.spacing_ms))
        .filter(|at| *at > now);
    if let Some(offset) = limits.hourly_cap.checked_sub(1) {
        let oldest: Option<i64> = c
            .query_row(
                HOURLY_MAIL_TURNS,
                params![
                    id.to_string(),
                    sql_integer(now.saturating_sub(HOUR_MS))?,
                    offset
                ],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(at) = oldest.map(|at| (at.max(0) as u64).saturating_add(HOUR_MS)) {
            until = Some(until.map_or(at, |until| until.max(at)));
        }
    }
    Ok(until)
}

/// The edge a message travels on, as (parent, child), when it is a
/// parent/child edge.
fn edge(c: &Connection, a: SessionId, b: SessionId) -> Result<Option<(SessionId, SessionId)>> {
    if find_agent(c, b)?.is_some_and(|agent| agent.parent_id == a) {
        return Ok(Some((a, b)));
    }
    if find_agent(c, a)?.is_some_and(|agent| agent.parent_id == b) {
        return Ok(Some((b, a)));
    }
    Ok(None)
}

/// Consecutive update-only steps counted on the edge between `a` and `b`.
fn chatter(c: &Connection, a: SessionId, b: SessionId) -> Result<u32> {
    let Some((parent, child)) = edge(c, a, b)? else {
        return Ok(0);
    };
    Ok(c.query_row(
        "SELECT coalesce((SELECT chatter FROM agent_edges WHERE parent_id = ?1 AND child_id = ?2), 0)",
        params![parent.to_string(), child.to_string()],
        |row| row.get(0),
    )?)
}

/// Any other kind of mail, user-origin mail, a status that needs attention,
/// or an explicit wake on an edge ends its run of update-only steps.
pub(in crate::agents) fn reset_chatter(c: &Connection, a: SessionId, b: SessionId) -> Result<()> {
    if let Some((parent, child)) = edge(c, a, b)? {
        c.execute(
            "UPDATE agent_edges SET chatter = 0 WHERE parent_id = ?1 AND child_id = ?2",
            params![parent.to_string(), child.to_string()],
        )?;
    }
    Ok(())
}

/// Whether `mail`, with the status `event` it reports, counts toward
/// update-only exchanges: an update, or a status that reports neither an
/// outcome nor a stop, that neither the user nor a sender outside Quip
/// wrote. A child's completion, failure or cancellation, a pause by Quip,
/// after an unknown outcome or because its chat could not run, and mail
/// that will not be read need their recipient's attention, so the limit
/// never holds them back. See `chatter_mail!`, which must agree.
fn chatter_kind(mail: &AgentMail, origin: AgentMailOrigin, event: Option<&MailEvent>) -> bool {
    let attention = matches!(
        event,
        Some(
            MailEvent::Completed { .. }
                | MailEvent::Failed { .. }
                | MailEvent::Cancelled { .. }
                | MailEvent::Undelivered { .. }
                | MailEvent::Held { .. }
                | MailEvent::Paused {
                    cause: PauseCause::System | PauseCause::Environment
                }
                | MailEvent::WaitTimedOut { .. }
                | MailEvent::Cycle { .. }
                | MailEvent::Reminder { .. }
                | MailEvent::Monitor { .. }
                | MailEvent::JobRunning { .. }
                | MailEvent::JobExited { .. }
                | MailEvent::JobLost { .. }
        )
    );
    // Mail from outside Quip is from no agent on an edge: reading it is not
    // an update-only exchange between parent and child.
    match mail.kind {
        _ if origin == AgentMailOrigin::External => false,
        MailKind::Update => origin != AgentMailOrigin::User,
        MailKind::Status => origin != AgentMailOrigin::User && !attention,
        _ => false,
    }
}

/// Mail that resets update-only exchanges on its edge when it is accepted.
pub(in crate::agents) fn ends_chatter(
    mail: &AgentMail,
    origin: AgentMailOrigin,
    event: Option<&MailEvent>,
) -> bool {
    !chatter_kind(mail, origin, event)
}

/// Whether unread mail continues the session's run at a final boundary. See
/// `wakes!`. Before waking mail, any unread mail continued it.
pub(crate) fn continuing_mail(c: &Connection, limits: &MailLimits, run: &Run) -> Result<bool> {
    let id = run.session_id;
    if !schema_available(c)? {
        return Ok(c.query_row(
            "SELECT EXISTS(SELECT 1 FROM mail m JOIN mailbox_cursors b ON b.session_id = m.recipient
             WHERE m.recipient = ?1 AND m.sequence > b.consumed)",
            [id.to_string()],
            |row| row.get(0),
        )?);
    }
    // A timer claim saves its prompt and starts the work turn together.
    // Earlier mail can fill the first request. Keep that turn alive until
    // it reads the prompt, without waking a stopped chat. Recovery retains
    // the claim's original start time.
    Ok(c.query_row(
        concat!(
            "SELECT EXISTS(SELECT 1 FROM mail m JOIN mailbox_cursors b ON b.session_id = m.recipient
                 LEFT JOIN agent_mail a ON a.id = m.id
             WHERE m.recipient = ?1 AND m.sequence > b.consumed
               AND (a.id IS NULL OR (",
            wakes!("?2"),
            ") OR (m.sender=m.recipient
                    AND json_extract(m.record, '$.mail.kind')='status'
                    AND json_extract(a.record, '$.origin')='system'
                    AND json_extract(a.record, '$.event.kind')='wait_timed_out'
                    AND json_extract(a.record, '$.event.wait.kind')='timer'
                    AND EXISTS(SELECT 1 FROM agent_turns t
                               WHERE t.run_id=?3 AND t.session_id=m.recipient AND t.settled=0
                                 AND t.kind='work' AND t.started_at=a.accepted_at
                                 AND json_extract(t.cause, '$.kind')='wait_resolved'
                                 AND json_extract(t.cause, '$.wait.kind')='timer'))))"
        ),
        params![id.to_string(), limits.chatter_limit, run.id.to_string()],
        |row| row.get(0),
    )?)
}

/// Count the step of session `id` that ends at the head of `branch`: the
/// nodes after the previous final response. A step that agent or status mail
/// on one edge began, in which only mail from that edge that counts toward
/// update-only exchanges was read and the model sent at most update mail on
/// it, is an update-only step
/// on that edge. Any other step that touched an edge ends that edge's run of
/// such steps. Counting the same step again, as a restarted executor does at
/// its final boundary, changes nothing.
pub(crate) fn count_step(c: &Connection, id: SessionId, branch: &Branch) -> Result<()> {
    if !schema_available(c)? {
        return Ok(());
    }
    let Some(head) = branch.head else {
        return Ok(());
    };
    let mut statement =
        c.prepare("SELECT parent_id, record FROM nodes WHERE id = ?1 AND session_id = ?2")?;
    let mut cursor = Some(head);
    let mut read = Vec::new();
    let mut sends = Vec::new();
    let mut other = false;
    let mut began_with_mail = false;
    let mut complete = false;
    let mut scanned = 0;
    while let Some(node_id) = cursor {
        scanned += 1;
        if scanned > STEP_SCAN_NODES {
            break;
        }
        let (parent, value): (Option<String>, String) = statement
            .query_row(params![node_id.to_string(), id.to_string()], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        check_record(&value)?;
        let node: ConversationNode = serde_json::from_str(&value)?;
        cursor = parent
            .map(|parent| {
                parent
                    .parse()
                    .map_err(|_| StoreError::Corrupt("invalid node parent".into()))
            })
            .transpose()?;
        match &node.payload {
            NodePayload::Message(message) if message.role == Role::Assistant => {
                let mut calls = message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::ToolCall {
                            name, arguments, ..
                        } => Some((name, arguments)),
                        _ => None,
                    })
                    .peekable();
                if calls.peek().is_none() {
                    if node_id == head {
                        continue;
                    }
                    complete = true;
                    break;
                }
                began_with_mail = false;
                for (name, arguments) in calls {
                    if name == "agent_send" && arguments["kind"] == "update" {
                        sends.push(arguments.clone());
                    } else {
                        other = true;
                    }
                }
            }
            NodePayload::Message(message) if message.role == Role::User => {
                began_with_mail = false;
                complete = true;
                break;
            }
            NodePayload::UserShell(_) | NodePayload::CustomMessage { .. } => {
                began_with_mail = false;
                complete = true;
                break;
            }
            NodePayload::AgentMail { items, .. } => {
                began_with_mail = true;
                read.extend(items.iter().cloned());
            }
            _ => {}
        }
    }
    complete |= cursor.is_none();
    let mut peers = Vec::new();
    let mut only_updates = true;
    for item in &read {
        let origin = item
            .context
            .as_ref()
            .map_or(AgentMailOrigin::User, |context| context.origin);
        let event = item
            .context
            .as_ref()
            .and_then(|context| context.event.as_ref());
        only_updates &= chatter_kind(&item.item.mail, origin, event);
        peers.push(item.item.mail.from);
    }
    for arguments in &sends {
        let to = match arguments.get("recipient").and_then(|value| value.as_str()) {
            Some(raw) => raw.parse().ok(),
            None => arguments
                .get("reply_to")
                .and_then(|value| value.as_str())
                .and_then(|raw| raw.parse().ok())
                .map(|reply_to| mail::reply_recipient(c, id, reply_to))
                .transpose()
                .ok()
                .flatten(),
        };
        match to {
            Some(to) => peers.push(to),
            None => other = true,
        }
    }
    peers.sort();
    peers.dedup();
    peers.retain(|peer| *peer != id);
    let mut edges = Vec::new();
    for peer in peers {
        if let Some(edge) = edge(c, id, peer)? {
            edges.push(edge);
        }
    }
    let chatter_step = complete && began_with_mail && !read.is_empty() && only_updates && !other;
    match edges.as_slice() {
        [(parent, child)] if chatter_step => {
            c.execute(
                "INSERT INTO agent_edges(parent_id, child_id, chatter, step) VALUES (?1, ?2, 1, ?3)
                 ON CONFLICT(parent_id, child_id) DO UPDATE SET
                     chatter = CASE WHEN step IS excluded.step THEN chatter ELSE chatter + 1 END,
                     step = excluded.step",
                params![parent.to_string(), child.to_string(), head.to_string()],
            )?;
        }
        _ => {
            for (parent, child) in edges {
                c.execute(
                    "UPDATE agent_edges SET chatter = 0 WHERE parent_id = ?1 AND child_id = ?2",
                    params![parent.to_string(), child.to_string()],
                )?;
            }
        }
    }
    Ok(())
}

/// The decision accepting `mail` makes for its recipient, and the sentence
/// its sender reads. Status mail and mail to a missing recipient have none.
pub(in crate::agents) fn decide(
    c: &Connection,
    limits: &MailLimits,
    policy: &AgentPolicy,
    mail: &AgentMail,
    context: &AgentMailContext,
    now: TimestampMs,
) -> Result<MailDelivery> {
    let name = peer_label(c, mail.from, mail.to)?;
    let subject = capitalized(&name);
    let agent = find_agent(c, mail.to)?;
    let live = commands::live_run(c, mail.to)?;
    let delivery = |decision, text: String| MailDelivery { decision, text };
    let held = |reason, text: String| {
        delivery(
            DeliveryDecision::Held { reason },
            format!("Sent and held: {text}"),
        )
    };
    let queued = |text: String| delivery(DeliveryDecision::Queued, format!("Sent. {text}"));
    // Past the limit on update-only exchanges, an update neither continues
    // the recipient's live turn at its final response nor starts one.
    let exchanged = (chatter_kind(mail, context.origin, context.event.as_ref())
        && chatter(c, mail.from, mail.to)? >= limits.chatter_limit)
        .then(|| {
            format!(
                "You and {name} have exchanged {} update-only turns in a row, so updates no longer wake {name}",
                limits.chatter_limit
            )
        });
    if let Some(run) = &live
        && matches!(run.state, RunState::Running | RunState::Waiting)
        && !run.pause_requested
    {
        if let Some(exchanged) = exchanged {
            return Ok(queued(format!(
                "{exchanged} or continue its turn; it reads this at its next model request, which may come only in a later turn. Send a question if you need a reply."
            )));
        }
        return Ok(delivery(
            DeliveryDecision::Boundary,
            format!("Sent. {subject} sees it before its next model request."),
        ));
    }
    if !policy.mail_view().admits(c, mail.to)? {
        return Ok(held(
            HoldReason::EngineStopped,
            format!("the engine is stopped. {subject} reads it when the engine runs again."),
        ));
    }
    if context.quiet {
        return Ok(delivery(
            DeliveryDecision::Queued,
            format!("Sent. It starts no turn by itself; {name} reads it at its next turn."),
        ));
    }
    // gent-host: mail from outside Quip waits for a turn that can reply
    // through the service that delivered it, which a one-turn answer run
    // cannot do.
    if context.origin == AgentMailOrigin::External
        && let Some(reason) = answers::external_hold(
            c,
            mail.to,
            agent.as_ref(),
            live.as_ref(),
            policy.paused_root,
        )?
    {
        return Ok(held(
            reason,
            format!("{subject} reads it at its next full turn."),
        ));
    }
    // Whether a one-turn answer run reads it: the recipient is paused,
    // finished, fenced by a paused chat above it, a root the user paused with
    // one-turn answers on, or a root whose goal is blocked.
    let mut answers = None;
    match &agent {
        None => {
            if let Some(goal) = goals::active(c, mail.to)? {
                match goal.checkpoint.status {
                    GoalStatusKind::Paused if policy.paused_root == PausedRootMail::OneTurn => {
                        answers = Some(format!(
                            "{subject}'s goal is paused by the user; it answers in one turn."
                        ));
                    }
                    GoalStatusKind::Paused | GoalStatusKind::Blocked
                        if commands::session_has_unknown(c, mail.to)? =>
                    {
                        return Ok(held(
                            HoldReason::UnknownEffect,
                            format!("{name} is waiting for the user to reconcile a tool call."),
                        ));
                    }
                    GoalStatusKind::Paused => {
                        return Ok(held(
                            HoldReason::UserPaused,
                            format!(
                                "{name} is paused by the user. It sees this when the user resumes it."
                            ),
                        ));
                    }
                    GoalStatusKind::Blocked => {
                        answers = Some(
                            if find_agent(c, mail.from)?
                                .is_some_and(|sender| sender.parent_id == mail.to)
                            {
                                "Your parent will answer in one turn.".to_owned()
                            } else {
                                format!("{subject} is blocked and answers in one turn.")
                            },
                        );
                    }
                    _ => {}
                }
            } else if let Some(run) = &live {
                let resumes = run.state == RunState::Interrupted
                    && !run.pause_requested
                    && c.query_row(
                        "SELECT EXISTS(SELECT 1 FROM agent_turns WHERE run_id = ?1 AND settled = 0)",
                        [run.id.to_string()],
                        |row| row.get::<_, bool>(0),
                    )?;
                if !resumes {
                    match run.state {
                        _ if (run.pause_requested || run.state == RunState::Paused)
                            && policy.paused_root == PausedRootMail::OneTurn =>
                        {
                            answers = Some(format!(
                                "{subject} is paused by the user and answers in one turn."
                            ));
                        }
                        // A stop that left a call's outcome unknown, such as
                        // Esc during a command, cannot be resumed until the
                        // user reconciles that call, so the hold names it.
                        _ if commands::session_has_unknown(c, mail.to)? => {
                            return Ok(held(
                                HoldReason::UnknownEffect,
                                format!("{name} is waiting for the user to reconcile a tool call."),
                            ));
                        }
                        _ if run.pause_requested || run.state == RunState::Paused => {
                            return Ok(held(
                                HoldReason::UserPaused,
                                format!(
                                    "{name} is paused by the user. It sees this when the user resumes it."
                                ),
                            ));
                        }
                        RunState::Blocked => {
                            let reason = run
                                .reason
                                .clone()
                                .unwrap_or_else(|| "no reason recorded".into());
                            return Ok(held(
                                HoldReason::Blocked {
                                    reason: reason.clone(),
                                },
                                format!("{name} is blocked ({reason})."),
                            ));
                        }
                        _ => {
                            return Ok(held(
                                HoldReason::Interrupted,
                                format!(
                                    "{name} was interrupted and waits for the user to resume it."
                                ),
                            ));
                        }
                    }
                }
            }
        }
        Some(agent) => match agent.state {
            // It reads mail once its chat can run again and it resumes.
            AgentState::Paused if agent.paused_by() == Some(PauseCause::Environment) => {
                return Ok(queued(format!(
                    "{subject} is paused until its working directory and environment snapshot can be used, and reads this when it resumes."
                )));
            }
            AgentState::Paused
                if agent.paused_by() != Some(PauseCause::Ancestor)
                    || answers::paused_ancestor(c, agent.id)?.is_some() =>
            {
                answers = Some(format!("{subject} is paused and answers in one turn."));
            }
            AgentState::Complete | AgentState::Failed
                if context.reopened_assignment != Some(agent.assignment_event) =>
            {
                return Ok(queued(format!(
                    "{subject} finished. This message starts no turn. Only its parent can reopen it with agent_follow_up."
                )));
            }
            AgentState::Complete | AgentState::Failed => {
                answers = Some(format!(
                    "{subject} finished; it answers in one turn and its result stays as recorded."
                ));
            }
            _ if live.is_some() && agent.state != AgentState::Paused => {
                return Ok(queued(format!(
                    "{subject} is stopping; it reads this at its next turn."
                )));
            }
            AgentState::Pending | AgentState::Waiting
                if answers::paused_ancestor(c, agent.id)?.is_some() =>
            {
                answers = Some(format!(
                    "{subject} is paused while a chat above it is paused, and answers in one turn."
                ));
            }
            _ => {}
        },
    }
    if let Some(exchanged) = exchanged {
        return Ok(queued(format!(
            "{exchanged}; it reads this at its next turn. Send a question if you need a reply."
        )));
    }
    // Row 15 holds mail that an answer run would read; a work turn starts
    // regardless of the turn that could not read its mail.
    if answers.is_some()
        && let Some(reason) = answers::broken(c, mail.to)?
    {
        return Ok(held(
            HoldReason::RecipientBroken {
                reason: reason.clone(),
            },
            format!("{subject} could not take a turn ({reason}). It reads this at its next turn."),
        ));
    }
    if answers.is_some()
        && context
            .sent_from
            .is_some_and(|sent| sent.chain >= AnswerRun::CHAIN_LIMIT)
    {
        return Ok(held(
            HoldReason::ChainLimit,
            format!(
                "this exchange reached {} one-turn answers in a row, so it starts no other. {subject} reads it at its next turn.",
                AnswerRun::CHAIN_LIMIT
            ),
        ));
    }
    // A wait that this message resolves, or that is already resolved, starts
    // its turn at once: rate limits apply only to turns that mail starts.
    if context.origin != AgentMailOrigin::User
        && (answers.is_some()
            || (agent.is_none_or(|agent| agent.state == AgentState::Waiting)
                && goals::active_id(c, mail.to)?.is_none()
                && !turns::wait_resolved_by(c, mail)?))
        && let Some(until) = deferral(c, limits, mail.to, now)?
    {
        return Ok(delivery(
            DeliveryDecision::Deferred { until },
            format!(
                "Sent and deferred until {} (rate limit). {subject} reads it then.",
                crate::transfer::utc(until)
            ),
        ));
    }
    if let Some(text) = answers {
        return Ok(delivery(DeliveryDecision::Wake, format!("Sent. {text}")));
    }
    Ok(delivery(DeliveryDecision::Wake, "Sent.".into()))
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The scheduler's SQL and the step counter classify every kind of mail,
    /// origin and status event alike.
    #[test]
    fn chatter_mail_agrees_with_chatter_kind() {
        let connection = Connection::open_in_memory().unwrap();
        let id = MailId::new();
        let session = SessionId::new();
        let events = [
            None,
            Some(MailEvent::Completed {
                summary: "Done.".into(),
                result_mail: None,
            }),
            Some(MailEvent::Failed {
                reason: "Lost.".into(),
            }),
            Some(MailEvent::Cancelled {
                reason: "Stopped.".into(),
            }),
            Some(MailEvent::Undelivered {
                recipient: session,
                mail: vec![id],
                reason: "was cancelled".into(),
            }),
            Some(MailEvent::Resumed { by_user: true }),
            Some(MailEvent::Held {
                mail: vec![id],
                reason: HoldReason::UserPaused,
            }),
            Some(MailEvent::Reconciled {
                tool: ToolInvocationId::new(),
                name: "bash".into(),
                succeeded: true,
            }),
            Some(MailEvent::UserActed {
                mail: id,
                mail_kind: MailKind::Answer,
                peer: session,
            }),
            Some(MailEvent::WaitTimedOut {
                wait: AgentWait::Child {
                    agent_id: session,
                    timeout_seconds: Some(60),
                },
            }),
            Some(MailEvent::Cycle {
                question: id,
                path: vec![session, session],
                notice: 1,
            }),
            Some(MailEvent::JobRunning {
                job: JobId::new(),
                elapsed_minutes: 30,
            }),
            Some(MailEvent::Reminder {
                question: id,
                asked_at: 1,
                notice: 1,
            }),
        ]
        .into_iter()
        .chain(
            [
                PauseCause::User,
                PauseCause::Parent,
                PauseCause::Ancestor,
                PauseCause::System,
                PauseCause::Environment,
            ]
            .map(|cause| Some(MailEvent::Paused { cause })),
        );
        let mut checked = 0;
        for event in events {
            for kind in [
                MailKind::Update,
                MailKind::Question,
                MailKind::Answer,
                MailKind::Redirect,
                MailKind::Result,
                MailKind::Status,
            ] {
                for origin in [
                    AgentMailOrigin::User,
                    AgentMailOrigin::Agent,
                    AgentMailOrigin::System,
                    AgentMailOrigin::External,
                ] {
                    let mail = AgentMail {
                        id,
                        from: session,
                        to: session,
                        reply_to: None,
                        kind,
                        body: "Body.".into(),
                        attachments: Vec::new(),
                    };
                    let mut context = AgentMailContext::new(id, id, origin);
                    context.event = event.clone();
                    let sql: bool = connection
                        .query_row(
                            concat!(
                                "SELECT coalesce((",
                                chatter_mail!(),
                                "), 0) FROM (SELECT ?1 AS record) AS m, (SELECT ?2 AS record) AS a"
                            ),
                            params![
                                serde_json::json!({ "mail": &mail }).to_string(),
                                json(&context).unwrap()
                            ],
                            |row| row.get(0),
                        )
                        .unwrap();
                    assert_eq!(
                        sql,
                        chatter_kind(&mail, origin, event.as_ref()),
                        "{kind:?} {origin:?} {event:?}"
                    );
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 18 * 6 * 4);
    }
}
