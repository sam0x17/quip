//! Parent/child correspondence over the common durable session mailbox.

use super::*;

pub(super) struct AcceptedMail {
    pub envelope: AgentMailEnvelope,
    pub first_event: EventSequence,
    pub last_event: EventSequence,
    pub disposition: CommandDisposition,
}

impl Store {
    /// A delivered report can end the child's work turn. A question that
    /// woke an already reported child can end with its answer too. Never
    /// treat a mid-task clarification as the assignment's result.
    pub fn child_report_ends_turn(
        &self,
        lease: RunLease,
        invocation: ToolInvocationId,
    ) -> Result<bool> {
        let Some(turn) = self.agent_turn(lease.run_id)? else {
            return Ok(false);
        };
        let Some(child) = turn.agent else {
            return Ok(false);
        };
        if turn.run.lease() != lease || turn.answer.is_some() || child.state != AgentState::Running
        {
            return Ok(false);
        }
        let c = &self.connection;
        let Some(sent) = lookup(c, MailId(invocation.0))? else {
            return Ok(false);
        };
        let mail = &sent.envelope.item.mail;
        if mail.from != child.id
            || mail.to != child.parent_id
            || sent.first_event <= child.assignment_event
            || sent.envelope.context.origin != AgentMailOrigin::Agent
            || !obligations::owed_questions(c, child.id, 1)?.is_empty()
        {
            return Ok(false);
        }
        match (mail.kind, turn.trigger) {
            (MailKind::Result, _) => Ok(true),
            (
                MailKind::Answer,
                AgentTurnTrigger::Mailbox {
                    mail: Some(question),
                    sequence,
                },
            ) if mail.reply_to == Some(question)
                && self.mailbox_cursor(child.id)?.consumed == sequence =>
            {
                let Some(asked) = lookup(c, question)? else {
                    return Ok(false);
                };
                let Some(report) = self.latest_result_mail(child.id, child.assignment_event)?
                else {
                    return Ok(false);
                };
                Ok(
                    lookup(c, report.id)?
                        .is_some_and(|prior| prior.first_event < asked.first_event),
                )
            }
            _ => Ok(false),
        }
    }

    /// Read the mailbox in sequence order without marking anything delivered
    /// or consumed. Legacy positions remain visible with absent provenance.
    pub fn read_agent_inbox(
        &self,
        id: SessionId,
        after: MailSequence,
        limit: u32,
    ) -> Result<Vec<AgentInboxItem>> {
        query_limit(limit)?;
        let snapshot = self.connection.unchecked_transaction()?;
        session(&snapshot, id)?;
        if schema_available(&snapshot)? {
            read_context(&snapshot, id, after, limit)
        } else {
            Ok(read_mail(&snapshot, id, after, limit)?
                .into_iter()
                .map(|item| AgentInboxItem::new(item, None))
                .collect())
        }
    }

    /// Read the exact public response identified by the agent report scan.
    pub fn agent_response(&self, child: &AgentRecord, id: NodeId) -> Result<Message> {
        let item = crate::node(&self.connection, id)?;
        if item.session_id == child.id
            && item.branch_id == child.branch_id
            && let NodePayload::Message(message) = item.payload
            && message.role == Role::Assistant
            && !message
                .content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolCall { .. }))
        {
            return Ok(message);
        }
        Err(StoreError::Invalid(
            "The child response is no longer available".into(),
        ))
    }

    /// Only an answer sent by this direct child to this parent on its
    /// current assignment. An external message must never supply it.
    pub fn latest_agent_answer(
        &self,
        child: &AgentRecord,
    ) -> Result<Option<(AgentMail, Option<Message>)>> {
        if !schema_available(&self.connection)? {
            return Ok(None);
        }
        let value: Option<(String, String)> = self
            .connection
            .query_row(
                "SELECT json_extract(m.record, '$.mail'), a.record FROM mail m
             JOIN agent_mail a ON a.id = m.id
             WHERE m.sender = ?1 AND m.recipient = ?2 AND a.first_event > ?3
               AND json_extract(m.record, '$.mail.kind') = 'answer'
               AND json_extract(a.record, '$.origin') = 'agent'
             ORDER BY a.first_event DESC LIMIT 1",
                params![
                    child.id.to_string(),
                    child.parent_id.to_string(),
                    sql_integer(child.assignment_event)?
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((mail, context)) = value else {
            return Ok(None);
        };
        check_record(&mail)?;
        check_record(&context)?;
        let mail: AgentMail = serde_json::from_str(&mail)?;
        let context: AgentMailContext = serde_json::from_str(&context)?;
        if !context.captured {
            return Ok(Some((mail, None)));
        }
        let matches = |id: NodeId| {
            notices::derived_id(child.id, child.parent_id, &format!("captured:{id}")) == mail.id
        };
        let id = if let Some(id) = context.captured_node {
            matches(id).then_some(id)
        } else {
            // Old journals have no node pointer. Only a matching capture
            // receipt can identify the original answer, never its wording.
            let mut query = self.connection.prepare_cached(
                "SELECT id FROM nodes WHERE session_id=?1 ORDER BY ordinal DESC LIMIT 512",
            )?;
            let mut found = None;
            for row in query.query_map([child.id.to_string()], |row| row.get::<_, String>(0))? {
                if let Ok(id) = row?.parse::<NodeId>()
                    && matches(id)
                {
                    found = Some(id);
                    break;
                }
            }
            found
        };
        let response = id.map(|id| self.agent_response(child, id)).transpose()?;
        Ok(Some((mail, response)))
    }

    /// The latest `result` mail `child` sent after event `after`, which is
    /// where its current assignment began.
    pub fn latest_result_mail(
        &self,
        child: SessionId,
        after: EventSequence,
    ) -> Result<Option<AgentMail>> {
        if !schema_available(&self.connection)? {
            return Ok(None);
        }
        let value: Option<String> = self
            .connection
            .query_row(
                "SELECT json_extract(m.record, '$.mail') FROM mail m
                 JOIN agent_mail a ON a.id = m.id
                 WHERE m.sender = ?1 AND a.first_event > ?2
                   AND json_extract(m.record, '$.mail.kind') = 'result'
                 ORDER BY a.first_event DESC LIMIT 1",
                params![child.to_string(), sql_integer(after)?],
                |row| row.get(0),
            )
            .optional()?;
        value
            .map(|value| {
                check_record(&value)?;
                Ok(serde_json::from_str(&value)?)
            })
            .transpose()
    }

    /// Where its recipient sent each question that `mail` replies to. An
    /// answer replies to the question it names. An update replies to every
    /// question its recipient asked the sender since the sender last sent
    /// anything but a question. Other kinds reply to nothing. Each entry is the
    /// node that recorded the result of the `agent_send` call that asked, or
    /// `None` when no call of the asker's own turn sent the question. A reply
    /// ends the asker's wait, so the turn that reads it carries on with
    /// whatever the asker was doing when it asked.
    pub fn replied_questions(&self, mail: MailId) -> Result<Vec<Option<NodeId>>> {
        if !schema_available(&self.connection)? {
            return Ok(Vec::new());
        }
        page_records(&self.connection, REPLIED_QUESTIONS, [mail.to_string()])
    }

    /// Capture the unread prefix and its cursor in the same read transaction.
    pub fn pending_agent_context(
        &self,
        id: SessionId,
        limit: u32,
    ) -> Result<(MailboxCursor, Vec<AgentInboxItem>)> {
        query_limit(limit)?;
        let snapshot = self.connection.unchecked_transaction()?;
        if !schema_available(&snapshot)? {
            return Ok((MailboxCursor::default(), Vec::new()));
        }
        let cursor = mailbox(&snapshot, id)?;
        let items = if cursor.accepted == cursor.consumed {
            Vec::new()
        } else {
            read_context(&snapshot, id, cursor.consumed, limit)?
        };
        Ok((cursor, items))
    }
}

/// See `Store::replied_questions`. A model's `agent_send` call and the mail
/// it sends share one ID.
const REPLIED_QUESTIONS: &str = "
    SELECT json_quote(json_extract(t.record, '$.result_node_id'))
    FROM mail m JOIN mail q ON q.id = m.reply_to
        LEFT JOIN tools t ON t.id = q.id AND t.session_id = q.sender
    WHERE m.id = ?1 AND json_extract(m.record, '$.mail.kind') = 'answer'
      AND q.sender = m.recipient AND json_extract(q.record, '$.mail.kind') = 'question'
    UNION ALL
    SELECT json_quote(json_extract(t.record, '$.result_node_id'))
    FROM mail m JOIN agent_mail am ON am.id = m.id
        JOIN mail q ON q.sender = m.recipient AND q.recipient = m.sender
        JOIN agent_mail aq ON aq.id = q.id
        LEFT JOIN tools t ON t.id = q.id AND t.session_id = q.sender
    WHERE m.id = ?1 AND json_extract(m.record, '$.mail.kind') = 'update'
      AND aq.first_event < am.first_event
      AND json_extract(q.record, '$.mail.kind') = 'question'
      AND NOT EXISTS(
          SELECT 1 FROM mail r JOIN agent_mail ar ON ar.id = r.id
          WHERE r.sender = m.sender AND r.recipient = m.recipient
            AND ar.first_event > aq.first_event AND ar.first_event < am.first_event
            AND json_extract(r.record, '$.mail.kind') NOT IN ('question','status'))";

fn read_context(
    c: &Connection,
    id: SessionId,
    after: MailSequence,
    limit: u32,
) -> Result<Vec<AgentInboxItem>> {
    page_records(
        c,
        "SELECT json_object('item', json(m.record), 'context', json(a.record))
         FROM mail m LEFT JOIN agent_mail a ON a.id = m.id
         WHERE m.recipient = ?1 AND m.sequence > ?2 ORDER BY m.sequence LIMIT ?3",
        params![id.to_string(), sql_integer(after)?, limit],
    )
}

pub(crate) fn validate_context(
    c: &Connection,
    id: SessionId,
    items: &[AgentInboxItem],
    consumption: Option<MailConsumption>,
) -> Result<()> {
    let Some(consumption) = consumption else {
        return Err(StoreError::Invalid(
            "mail context requires consumption".into(),
        ));
    };
    let count = u32::try_from(items.len())
        .ok()
        .filter(|count| (1..=MAX_QUERY_ITEMS).contains(count))
        .ok_or_else(|| StoreError::Invalid("invalid mail context size".into()))?;
    if !schema_available(c)?
        || consumption.expected_consumed.checked_add(u64::from(count)) != Some(consumption.through)
        || read_context(c, id, consumption.expected_consumed, count)? != items
    {
        return Err(StoreError::Invalid(
            "mail context must match the persisted mailbox prefix".into(),
        ));
    }
    Ok(())
}

fn only_quiet_status(c: &Connection, id: SessionId, consumption: MailConsumption) -> Result<bool> {
    let count = consumption.through - consumption.expected_consumed;
    if count > u64::from(MAX_QUERY_ITEMS) {
        return Ok(false);
    }
    let items = read_context(c, id, consumption.expected_consumed, count as u32)?;
    // This includes a quiet reminder about a child's unanswered question.
    // Its sender is the child, so it is not a self-addressed status.
    Ok(items.len() as u64 == count
        && items.iter().all(|item| {
            item.item.mail.kind == MailKind::Status
                && item.context.as_ref().is_some_and(|context| {
                    context.quiet && context.origin == AgentMailOrigin::System
                })
        }))
}

/// Bookkeeping for mail that session `id` has just read, in the transaction
/// that consumes it. An answer wait whose answer it read is over. A child
/// that read a redirect from its parent starts a new assignment here, so
/// `result` mail it sent before reading the redirect no longer reports.
pub(crate) fn consumed(
    c: &Connection,
    id: SessionId,
    run: RunId,
    consumption: MailConsumption,
    now: TimestampMs,
) -> Result<()> {
    if !schema_available(c)? {
        return Ok(());
    }
    turns::retire_read_answer(c, id)?;
    // Only a full work turn can supersede a timer. A one-turn answer
    // under a paused ancestor cannot resume the waiting assignment.
    if consumption.through > consumption.expected_consumed
        && answer_record(c, run)?.is_none()
        && !(turns::timer_during_wait(c, id, run)? && only_quiet_status(c, id, consumption)?)
    {
        turns::retire_timer(c, id)?;
    }
    let Some(mut child) = find_agent(c, id)? else {
        return Ok(());
    };
    let redirected: Option<String> = c
        .query_row(
            "SELECT json_extract(m.record, '$.mail.body') FROM mail m
         WHERE m.recipient = ?1 AND m.sender = ?2 AND m.sequence > ?3 AND m.sequence <= ?4
           AND json_extract(m.record, '$.mail.kind') = 'redirect'
         ORDER BY m.sequence DESC LIMIT 1",
            params![
                id.to_string(),
                child.parent_id.to_string(),
                sql_integer(consumption.expected_consumed)?,
                sql_integer(consumption.through)?,
            ],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(objective) = redirected {
        child.objective = objective;
        child.assignment_event = last_sequence(c)?;
        put_agent(c, &mut child, now)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn send(
    c: &Connection,
    limits: &MailLimits,
    actor: AgentActor,
    policy: &AgentPolicy,
    blobs: &BlobStore,
    mail: &AgentMail,
    now: TimestampMs,
    follow_up_question: bool,
) -> Result<AcceptedMail> {
    require_sender(c, actor, mail.from, Purpose::Send)?;
    let origin = match actor {
        AgentActor::User => AgentMailOrigin::User,
        AgentActor::Session { .. } => AgentMailOrigin::Agent,
        AgentActor::Controller => unreachable!("require_sender rejects controller messages"),
    };
    if matches!(mail.kind, MailKind::Status | MailKind::Unknown) {
        return Err(StoreError::Invalid(
            "Not sent: status messages come only from Quip. Send an update instead.".into(),
        ));
    }
    if let Some(saved) = lookup(c, mail.id)? {
        // An answer that named no question was bound to one when accepted.
        let saved_mail = &saved.envelope.item.mail;
        let same = *saved_mail == *mail
            || (mail.kind == MailKind::Answer
                && mail.reply_to.is_none()
                && *saved_mail
                    == AgentMail {
                        reply_to: saved_mail.reply_to,
                        ..mail.clone()
                    });
        if !same || saved.envelope.context.origin != origin {
            return Err(StoreError::Conflict(
                "agent mail ID already used with another request".into(),
            ));
        }
        return Ok(saved);
    }
    let recipient = find_agent(c, mail.to)?;
    let target = session(c, mail.to)?;
    let refused = if target.archived {
        Some(("deleted", target.updated_at))
    } else {
        recipient
            .as_ref()
            .filter(|agent| agent.state == AgentState::Cancelled)
            .map(|agent| ("cancelled", agent.updated_at))
    };
    if let Some((ended, at)) = refused {
        return Err(StoreError::Conflict(format!(
            "Not sent: {} was {ended} at {} and cannot receive mail. Use agent_spawn for new work.",
            session_label(c, mail.to)?,
            crate::transfer::utc(at)
        )));
    }
    let child_to_parent = find_agent(c, mail.from)?.is_some_and(|agent| agent.parent_id == mail.to);
    let parent_to_child = recipient
        .as_ref()
        .is_some_and(|agent| agent.parent_id == mail.from);
    if !child_to_parent && !parent_to_child {
        return Err(StoreError::Invalid(format!(
            "Not sent: {} is not your parent or direct child. Mail goes one level at a time.",
            session_label(c, mail.to)?
        )));
    }
    match mail.kind {
        MailKind::Result if !child_to_parent || origin != AgentMailOrigin::Agent => {
            return Err(StoreError::Invalid(
                "Not sent: only a child's own turn can send its result, and only to its parent."
                    .into(),
            ));
        }
        MailKind::Redirect if !parent_to_child => {
            return Err(StoreError::Invalid(
                "Not sent: only a parent can redirect its child.".into(),
            ));
        }
        _ => {}
    }
    if c.query_row(
        "SELECT EXISTS(SELECT 1 FROM mail WHERE id = ?1)",
        [mail.id.to_string()],
        |row| row.get::<_, bool>(0),
    )? {
        return Err(StoreError::Conflict(
            "mail ID belongs to an earlier untyped message".into(),
        ));
    }
    validate_text(&mail.body, 64 * 1024, "agent message")?;
    validate_attachments(blobs, &mail.attachments)?;
    // An answer that names no question answers the single open question
    // its recipient asked the sender.
    let bound;
    let mail = if mail.kind == MailKind::Answer && mail.reply_to.is_none() {
        bound = AgentMail {
            reply_to: Some(implicit_question(c, mail.from, mail.to)?),
            ..mail.clone()
        };
        &bound
    } else {
        mail
    };
    let correlation_id = correlation(c, mail, now)?;
    let finished = recipient
        .as_ref()
        .filter(|child| matches!(child.state, AgentState::Complete | AgentState::Failed));
    // A human asking directly on the parent’s behalf is also an explicit
    // request. Only a work turn can use the model's follow-up command.
    let reopened_assignment = if let Some(child) = finished
        && mail.kind == MailKind::Question
    {
        if !parent_to_child || !(follow_up_question || origin == AgentMailOrigin::User) {
            return Err(StoreError::Conflict(format!(
                "Not sent: {} has finished its assignment. Only its parent can explicitly reopen it with agent_follow_up and question.",
                session_label(c, mail.to)?
            )));
        }
        Some(child.assignment_event)
    } else {
        None
    };
    let unread = waking_unread(c, mail.to)?;
    let limit = policy.max_pending_mail.get();
    // Reserve a single slot to reopen a finished assignment even when
    // accumulated notes or a final status filled its ordinary mailbox.
    let reopening = finished.is_some()
        && parent_to_child
        && (mail.kind == MailKind::Redirect || reopened_assignment.is_some());
    if unread >= u64::from(limit) && (!reopening || turns::wake_pending(c, limits, mail.to)?) {
        return Err(StoreError::Busy(format!(
            "Not sent: {} has {unread} unread messages (limit {limit}). They are delivered at its next turn. Send again after it reads them.",
            peer_label(c, mail.from, mail.to)?
        )));
    }
    let first_event = increment(last_sequence(c)?)?;
    if parent_to_child && mail.kind == MailKind::Redirect {
        follow_up(c, policy, mail, now)?;
    }
    let mut context = AgentMailContext::new(mail.id, correlation_id, origin);
    context.reopened_assignment = reopened_assignment;
    // Mail sent from an answer run carries its chain, which bounds the
    // answer runs one exchange starts.
    if let AgentActor::Session { lease, .. } = actor
        && let Some(record) = answer_record(c, lease.run_id)?
    {
        context.sent_from = Some(SentFrom {
            answer_run: lease.run_id,
            chain: record.chain,
        });
    }
    if delivery::ends_chatter(mail, origin, None) {
        delivery::reset_chatter(c, mail.from, mail.to)?;
    }
    let delivery = delivery::decide(c, limits, policy, mail, &context, now)?;
    let (item, mut last_event) =
        insert(c, mail, context.clone(), Some(&delivery), first_event, now)?;
    // The side the user acted as reads a copy at its next turn.
    if origin == AgentMailOrigin::User
        && notices::user_acted(c, limits, policy.max_pending_mail.get(), mail, now)?.is_some()
    {
        last_event = last_sequence(c)?;
    }
    Ok(AcceptedMail {
        envelope: AgentMailEnvelope {
            item,
            context,
            delivery: Some(delivery),
        },
        first_event,
        last_event,
        disposition: CommandDisposition::Applied,
    })
}

/// Accept `mail` into its recipient's mailbox with its provenance. Returns
/// the accepted item and the last event the acceptance published.
/// The unread mail that holds `id`'s next turn: everything it has not read
/// but quiet notes, such as copies of what the user sent as it, which it
/// reads at a turn that starts for another reason. Agents' mail and Quip's
/// waking notices are bounded by this count, so quiet notes never cut a
/// child off from its parent.
pub(super) fn waking_unread(c: &Connection, id: SessionId) -> Result<u64> {
    let consumed = mailbox(c, id)?.consumed;
    let count: i64 = c.query_row(
        WAKING_UNREAD,
        params![id.to_string(), sql_integer(consumed)?],
        |row| row.get(0),
    )?;
    Ok(count.max(0) as u64)
}

pub(super) const WAKING_UNREAD: &str =
    "SELECT count(*) FROM mail m LEFT JOIN agent_mail a ON a.id = m.id
     WHERE m.recipient = ?1 AND m.sequence > ?2
       AND coalesce(json_extract(a.record, '$.quiet'), 0) = 0";

pub(super) fn insert(
    c: &Connection,
    mail: &AgentMail,
    context: AgentMailContext,
    delivery: Option<&MailDelivery>,
    first_event: EventSequence,
    now: TimestampMs,
) -> Result<(MailItem, EventSequence)> {
    let item = commands::accept_mail(c, mail, now)?;
    let last_event = emit(c, mail.to, Event::AgentMailLinked(context.clone()), now)?;
    c.execute(
        "INSERT INTO agent_mail(id, correlation_id, first_event, last_event, accepted_at, delivery, record)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            mail.id.to_string(),
            context.correlation_id.to_string(),
            sql_integer(first_event)?,
            sql_integer(last_event)?,
            sql_integer(now)?,
            delivery.map(json).transpose()?,
            json(&context)?,
        ],
    )?;
    Ok((item, last_event))
}

/// The other participant of `reply_to`, as seen by `sender`: where a reply
/// that names no recipient goes.
pub(super) fn reply_recipient(
    c: &Connection,
    sender: SessionId,
    reply_to: MailId,
) -> Result<SessionId> {
    let original = lookup(c, reply_to)?.map(|saved| saved.envelope.item.mail);
    match original {
        Some(mail) if mail.from == sender && mail.to != sender => Ok(mail.to),
        Some(mail) if mail.to == sender && mail.from != sender => Ok(mail.from),
        _ => Err(StoreError::Invalid(format!(
            "Not sent: {} is not a message to or from you. Set recipient, or set reply_to to a message you sent or received.",
            short_id(reply_to)
        ))),
    }
}

fn follow_up(
    c: &Connection,
    policy: &AgentPolicy,
    redirect: &AgentMail,
    now: TimestampMs,
) -> Result<()> {
    let child_id = redirect.to;
    let mut child = find_agent(c, child_id)?.ok_or_else(|| missing_agent(child_id))?;
    match child.state {
        AgentState::Cancelled => {
            return Err(StoreError::Conflict(format!(
                "Not sent: {} was cancelled and cannot receive a new objective. Use agent_spawn for new work.",
                session_label(c, child_id)?
            )));
        }
        AgentState::Complete | AgentState::Failed => {}
        _ => return Ok(()),
    }
    require_agent_parent(c, &child)?;
    if commands::session_has_unknown(c, child_id)? || commands::live_run(c, child_id)?.is_some() {
        return Err(StoreError::Conflict(format!(
            "Not sent: {}'s previous run must be resolved before it can be reopened.",
            session_label(c, child_id)?
        )));
    }
    if let ChildCapacity::Full(reason) =
        policy.child_capacity(Some(c), child.parent_id, child.root_id, None)?
    {
        return Err(StoreError::Busy(format!(
            "Not sent: reopening {} needs a free agent slot, and {reason}.",
            session_label(c, child_id)?
        )));
    }
    child.state = AgentState::Pending;
    child.objective.clone_from(&redirect.body);
    child.reason = None;
    child.result = None;
    child.assignment_event = last_sequence(c)?;
    put_agent(c, &mut child, now)
}

fn correlation(c: &Connection, mail: &AgentMail, now: TimestampMs) -> Result<MailId> {
    let Some(reply_to) = mail.reply_to else {
        return Ok(mail.id);
    };
    let Some(source) = lookup(c, reply_to)? else {
        return Err(bad_reply(c, mail, reply_to)?);
    };
    let reply = source.envelope.item.mail;
    let reversed = reply.from == mail.to && reply.to == mail.from;
    if mail.kind == MailKind::Answer && (!reversed || reply.kind != MailKind::Question) {
        return Err(bad_reply(c, mail, reply_to)?);
    }
    if mail.kind == MailKind::Answer
        && let Some(refusal) = answered(c, reply_to, now)?
    {
        return Err(StoreError::Conflict(refusal));
    }
    if !reversed && (reply.from != mail.from || reply.to != mail.to) {
        return Err(bad_reply(c, mail, reply_to)?);
    }
    Ok(source.envelope.context.correlation_id)
}

/// The question `owner` answers when its answer to `asker` names none: the
/// only open question `asker` sent it. Otherwise the answer is refused with
/// the open questions it could name.
fn implicit_question(c: &Connection, owner: SessionId, asker: SessionId) -> Result<MailId> {
    let open = open_questions(c, asker, Some(owner), 9)?;
    match open.as_slice() {
        [question] => Ok(*question),
        [] => Err(StoreError::Invalid(format!(
            "Not sent: {} has no open question for you to answer. Send an update, or set reply_to to the message you are replying to.",
            peer_label(c, owner, asker)?
        ))),
        _ => Err(StoreError::Invalid(format!(
            "Not sent: {} has more than one open question for you; set reply_to to the one this answers. {}",
            peer_label(c, owner, asker)?,
            question_list("Open questions", &open)?
        ))),
    }
}

/// The recipient and question of an answer from `owner` that names neither:
/// the only open question anyone asked `owner`. A retry of an answer already
/// sent as `mail` gets what that answer was bound to.
pub(super) fn implicit_answer(
    c: &Connection,
    owner: SessionId,
    mail: MailId,
) -> Result<(SessionId, MailId)> {
    if let Some(saved) = lookup(c, mail)?
        && let Some(question) = saved.envelope.item.mail.reply_to
    {
        return Ok((saved.envelope.item.mail.to, question));
    }
    let owed = obligations::owed_questions(c, owner, 9)?;
    match owed.as_slice() {
        [question] => Ok((question.asker, question.id)),
        [] => Err(StoreError::Invalid(
            "Not sent: you have no open question to answer. Set recipient and send an update, or set reply_to to the message you are replying to."
                .into(),
        )),
        _ => {
            let ids = owed.iter().map(|q| q.id).collect::<Vec<_>>();
            Err(StoreError::Invalid(format!(
                "Not sent: you have more than one open question to answer; set reply_to to the one this answers. {}",
                question_list("Open questions", &ids)?
            )))
        }
    }
}

/// Why a second answer to `question` is refused, if it has an answer: who
/// sent the first, when, and how it began.
fn answered(c: &Connection, question: MailId, now: TimestampMs) -> Result<Option<String>> {
    let first: Option<(String, String, Option<i64>)> = c
        .query_row(
            "SELECT m.record, a.record, a.accepted_at FROM mail m
             JOIN agent_mail a ON a.id = m.id
             WHERE m.reply_to = ?1 AND json_extract(m.record, '$.mail.kind') = 'answer'
             ORDER BY a.first_event LIMIT 1",
            [question.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((item, context, accepted_at)) = first else {
        return Ok(None);
    };
    check_record(&item)?;
    check_record(&context)?;
    let item: MailItem = serde_json::from_str(&item)?;
    let context: AgentMailContext = serde_json::from_str(&context)?;
    let by = match context.origin {
        AgentMailOrigin::User => "the user acting as you",
        _ if context.captured => "your final message, which Quip sent as the answer,",
        _ => "you",
    };
    let when = accepted_at
        .and_then(|at| now.checked_sub(u64::try_from(at).ok()?))
        .map(|age| match age / 1_000 {
            0 => " just now".into(),
            seconds => format!(" {} ago", quip_types::models::human_duration(seconds)),
        })
        .unwrap_or_default();
    Ok(Some(format!(
        "Not sent: {} was already answered by {by}{when}: '{}'. Send an update with reply_to to add to it.",
        short_id(question),
        preview(&item.mail.body, 120)
    )))
}

/// A reply must name a message on the same edge; an answer must name the
/// other side's question. The refusal lists what the sender can answer.
fn bad_reply(c: &Connection, mail: &AgentMail, reply_to: MailId) -> Result<StoreError> {
    let peer = peer_label(c, mail.from, mail.to)?;
    Ok(StoreError::Invalid(if mail.kind == MailKind::Answer {
        format!(
            "Not sent: {} is not an open question from {peer} to you. {}",
            short_id(reply_to),
            open_question_list(c, mail.to, mail.from)?
        )
    } else {
        format!(
            "Not sent: {} is not a message between you and {peer}. A reply goes to the other participant of the message it names.",
            short_id(reply_to)
        )
    }))
}

fn open_question_list(c: &Connection, asker: SessionId, owner: SessionId) -> Result<String> {
    question_list("Open questions", &open_questions(c, asker, Some(owner), 8)?)
}

/// The open questions `asker` sent to anyone, for a refused answer wait.
pub(super) fn own_question_list(c: &Connection, asker: SessionId) -> Result<String> {
    question_list("Your open questions", &open_questions(c, asker, None, 8)?)
}

fn question_list(label: &str, open: &[MailId]) -> Result<String> {
    Ok(if open.is_empty() {
        format!("{label}: none.")
    } else {
        let ids = open.iter().map(MailId::to_string).collect::<Vec<_>>();
        format!("{label}: {}.", ids.join(", "))
    })
}

/// Questions `asker` sent (to `owner`, if given), including those the user
/// sent acting as `asker`, that have no answer and whose recipient can still
/// answer: its chat is not deleted and it is not a finished or cancelled agent.
/// A question stays open for an answer after the asker read a reply in another
/// form; only the asker's implicit wait ends then.
fn open_questions(
    c: &Connection,
    asker: SessionId,
    owner: Option<SessionId>,
    limit: u32,
) -> Result<Vec<MailId>> {
    if !schema_available(c)? {
        return Ok(Vec::new());
    }
    page_records(
        c,
        concat!(
            "SELECT json_quote(q.id) FROM mail q JOIN agent_mail qa ON qa.id = q.id
             WHERE q.sender = ?1 AND (?2 IS NULL OR q.recipient = ?2)
               AND json_extract(q.record, '$.mail.kind') = 'question'
               AND ",
            answerable!(),
            " AND ",
            unanswered!(),
            " ORDER BY qa.first_event LIMIT ?3"
        ),
        params![asker.to_string(), owner.map(|id| id.to_string()), limit],
    )
}

/// The questions `asker`'s own turns sent and still wait for, oldest first.
pub(super) const AWAITED_QUESTIONS: &str = concat!(
    "SELECT json_quote(q.id) FROM mail q JOIN agent_mail qa ON qa.id = q.id
     WHERE q.sender = ?1 AND ",
    awaited!(),
    " ORDER BY qa.first_event LIMIT ?2"
);

pub(super) fn awaited_questions(
    c: &Connection,
    asker: SessionId,
    limit: u32,
) -> Result<Vec<MailId>> {
    if !schema_available(c)? {
        return Ok(Vec::new());
    }
    page_records(c, AWAITED_QUESTIONS, params![asker.to_string(), limit])
}

/// The most messages one `agent_mail_read` call returns.
pub(super) const MAIL_READ_LIMIT: usize = 16;

/// See `Store::read_agent_mail`.
pub(super) fn read_whole(
    c: &Connection,
    id: SessionId,
    ids: &[MailId],
) -> Result<Vec<AgentInboxItem>> {
    if ids.is_empty() || ids.len() > MAIL_READ_LIMIT {
        return Err(StoreError::Invalid(format!(
            "Not read: name between 1 and {MAIL_READ_LIMIT} messages."
        )));
    }
    session(c, id)?;
    if !schema_available(c)? {
        return Err(StoreError::Invalid(
            "Not read: this chat has no agent mail.".into(),
        ));
    }
    let snapshot = c.unchecked_transaction()?;
    let consumed = mailbox(&snapshot, id)?.consumed;
    let mut items = Vec::new();
    for mail in ids {
        let found: Option<(String, String, i64, String)> = snapshot
            .query_row(
                "SELECT m.sender, m.recipient, m.sequence,
                        json_object('item', json(m.record), 'context', json(a.record))
                 FROM mail m LEFT JOIN agent_mail a ON a.id = m.id WHERE m.id = ?1",
                [mail.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let refused = |why: &str| {
            StoreError::Invalid(format!(
                "Not read: {} {why}. Nothing was read.",
                short_id(mail)
            ))
        };
        let Some((sender, recipient, sequence, record)) = found else {
            return Err(refused("is not a message you sent or received"));
        };
        if sender != id.to_string() {
            if recipient != id.to_string() {
                return Err(refused("is not a message you sent or received"));
            }
            if u64::try_from(sequence).unwrap_or(u64::MAX) > consumed {
                return Err(refused("has not reached you yet; it arrives automatically"));
            }
        }
        if items
            .iter()
            .any(|item: &AgentInboxItem| item.item.mail.id == *mail)
        {
            continue;
        }
        check_record(&record)?;
        items.push(serde_json::from_str(&record)?);
    }
    Ok(items)
}

/// The JSON arguments of the `agent_send` call that answers `question` from
/// `asker`, for texts that tell a model exactly how to reply.
pub(super) fn answer_call(asker: SessionId, question: MailId) -> String {
    format!(
        r#"{{"recipient": "{asker}", "kind": "answer", "reply_to": "{question}", "body": "..."}}"#
    )
}

fn validate_attachments(blobs: &BlobStore, attachments: &[BlobRef]) -> Result<()> {
    if attachments.len() > 32 {
        return Err(StoreError::Invalid(
            "agent messages accept at most 32 attachments".into(),
        ));
    }
    let total = attachments.iter().fold(0u64, |bytes, reference| {
        bytes.saturating_add(reference.byte_length)
    });
    if total > MAX_ATTACHMENT_BYTES {
        return Err(StoreError::Invalid(
            "agent message attachments exceed 64MiB".into(),
        ));
    }
    for reference in attachments {
        blobs.open_reader(reference)?;
    }
    Ok(())
}

pub(super) fn lookup(c: &Connection, id: MailId) -> Result<Option<AcceptedMail>> {
    if !schema_available(c)? {
        return Ok(None);
    }
    let saved: Option<(String, String, EventSequence, EventSequence, Option<String>)> = c
        .query_row(
            "SELECT m.record, a.record, a.first_event, a.last_event, a.delivery
         FROM mail m JOIN agent_mail a ON a.id = m.id WHERE a.id = ?1",
            [id.to_string()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    read_u64(row, 2)?,
                    read_u64(row, 3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    saved
        .map(|(item, context, first_event, last_event, delivery)| {
            check_record(&item)?;
            check_record(&context)?;
            Ok(AcceptedMail {
                envelope: AgentMailEnvelope {
                    item: serde_json::from_str(&item)?,
                    context: serde_json::from_str(&context)?,
                    delivery: delivery
                        .map(|delivery| serde_json::from_str(&delivery))
                        .transpose()?,
                },
                first_event,
                last_event,
                disposition: CommandDisposition::Replayed,
            })
        })
        .transpose()
}

pub(crate) fn typed_mail_required(
    c: &Connection,
    sender: SessionId,
    recipient: SessionId,
) -> Result<bool> {
    if !schema_available(c)? {
        return Ok(false);
    }
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM agents WHERE id IN (?1, ?2))",
        params![sender.to_string(), recipient.to_string()],
        |row| row.get(0),
    )?)
}
