//! Parent/child correspondence over the common durable session mailbox.

use super::*;

pub(super) struct AcceptedMail {
    pub envelope: AgentMailEnvelope,
    pub first_event: EventSequence,
    pub last_event: EventSequence,
    pub disposition: CommandDisposition,
}

impl Store {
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
                .map(|item| AgentInboxItem {
                    item,
                    context: None,
                })
                .collect())
        }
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

pub(super) fn send(
    c: &Connection,
    actor: AgentActor,
    policy: &AgentPolicy,
    blobs: &BlobStore,
    mail: &AgentMail,
    now: TimestampMs,
) -> Result<AcceptedMail> {
    require_sender(c, actor, mail.from)?;
    let origin = match actor {
        AgentActor::User => AgentMailOrigin::User,
        AgentActor::Session { .. } => AgentMailOrigin::Agent,
        AgentActor::Controller => unreachable!("require_sender rejects controller messages"),
    };
    if let Some(saved) = lookup(c, mail.id)? {
        if saved.envelope.item.mail != *mail || saved.envelope.context.origin != origin {
            return Err(StoreError::Conflict(
                "agent mail ID already used with another request".into(),
            ));
        }
        return Ok(saved);
    }
    let child_to_parent = find_agent(c, mail.from)?.is_some_and(|agent| agent.parent_id == mail.to);
    let parent_to_child = find_agent(c, mail.to)?.is_some_and(|agent| agent.parent_id == mail.from);
    if !child_to_parent && !parent_to_child {
        return Err(StoreError::Invalid(
            "coordinated mail requires a direct parent and child".into(),
        ));
    }
    match mail.kind {
        MailKind::Result if !child_to_parent || origin != AgentMailOrigin::Agent => {
            return Err(StoreError::Invalid(
                "only a child executor can send its result".into(),
            ));
        }
        MailKind::Redirect if !parent_to_child => {
            return Err(StoreError::Invalid(
                "only a parent can redirect a child".into(),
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
    let correlation_id = correlation(c, mail)?;
    let cursor = mailbox(c, mail.to)?;
    if cursor.accepted.saturating_sub(cursor.consumed) >= u64::from(policy.max_pending_mail.get()) {
        return Err(StoreError::Busy(
            "recipient's unconsumed agent mailbox is full".into(),
        ));
    }
    let first_event = increment(last_sequence(c)?)?;
    if parent_to_child && mail.kind == MailKind::Redirect {
        follow_up(c, policy, mail.to, now)?;
    }
    let item = commands::accept_mail(c, mail, now)?;
    let context = AgentMailContext {
        id: mail.id,
        correlation_id,
        origin,
    };
    let last_event = emit(c, mail.to, Event::AgentMailLinked(context.clone()), now)?;
    c.execute(
        "INSERT INTO agent_mail(id, correlation_id, first_event, last_event, record) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            mail.id.to_string(), correlation_id.to_string(),
            sql_integer(first_event)?, sql_integer(last_event)?, json(&context)?,
        ],
    )?;
    Ok(AcceptedMail {
        envelope: AgentMailEnvelope { item, context },
        first_event,
        last_event,
        disposition: CommandDisposition::Applied,
    })
}

fn follow_up(
    c: &Connection,
    policy: &AgentPolicy,
    child_id: AgentId,
    now: TimestampMs,
) -> Result<()> {
    let mut child = find_agent(c, child_id)?.ok_or_else(|| missing_agent(child_id))?;
    match child.state {
        AgentState::Cancelled => {
            return Err(StoreError::Conflict(
                "a cancelled assignment cannot be redirected".into(),
            ));
        }
        AgentState::Complete | AgentState::Failed => {}
        _ => return Ok(()),
    }
    require_agent_parent(c, &child)?;
    if commands::session_has_unknown(c, child_id)? || commands::live_run(c, child_id)?.is_some() {
        return Err(StoreError::Conflict(
            "resolve the child's previous run before following up".into(),
        ));
    }
    let active: u16 = c.query_row(
        "SELECT count(*) FROM agents WHERE parent_id = ?1
         AND state NOT IN ('complete','failed','cancelled')",
        [child.parent_id.to_string()],
        |row| row.get(0),
    )?;
    if active >= policy.max_fan_out.get() {
        return Err(StoreError::Busy(
            "the parent's active agent limit was reached".into(),
        ));
    }
    child.state = AgentState::Pending;
    child.reason = None;
    child.result = None;
    put_agent(c, &mut child, now)
}

fn correlation(c: &Connection, mail: &AgentMail) -> Result<MailId> {
    let Some(reply_to) = mail.reply_to else {
        if mail.kind == MailKind::Answer {
            return Err(StoreError::Invalid(
                "an answer requires a question to reply to".into(),
            ));
        }
        return Ok(mail.id);
    };
    let source = lookup(c, reply_to)?.ok_or_else(|| StoreError::NotFound {
        kind: "coordinated mail reply target",
        id: reply_to.to_string(),
    })?;
    let reply = source.envelope.item.mail;
    let reversed = reply.from == mail.to && reply.to == mail.from;
    if mail.kind == MailKind::Answer && (!reversed || reply.kind != MailKind::Question) {
        return Err(StoreError::Invalid(
            "an answer must reply to the other agent's question".into(),
        ));
    }
    if !reversed && (reply.from != mail.from || reply.to != mail.to) {
        return Err(StoreError::Invalid(
            "a reply cannot change the correlation participants".into(),
        ));
    }
    Ok(source.envelope.context.correlation_id)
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

fn lookup(c: &Connection, id: MailId) -> Result<Option<AcceptedMail>> {
    if !schema_available(c)? {
        return Ok(None);
    }
    let saved: Option<(String, String, EventSequence, EventSequence)> = c
        .query_row(
            "SELECT m.record, a.record, a.first_event, a.last_event
         FROM mail m JOIN agent_mail a ON a.id = m.id WHERE a.id = ?1",
            [id.to_string()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    read_u64(row, 2)?,
                    read_u64(row, 3)?,
                ))
            },
        )
        .optional()?;
    saved
        .map(|(item, context, first_event, last_event)| {
            check_record(&item)?;
            check_record(&context)?;
            Ok(AcceptedMail {
                envelope: AgentMailEnvelope {
                    item: serde_json::from_str(&item)?,
                    context: serde_json::from_str(&context)?,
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
