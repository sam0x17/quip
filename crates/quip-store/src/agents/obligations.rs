//! Obligations, derived from mail rows, waits and timestamps: the questions
//! a session owes answers to and the questions it waits on.

use super::*;
use serde::Deserialize;
use std::fmt::Write;

/// A question someone asked and its recipient has not answered.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(super) struct OpenQuestion {
    pub id: MailId,
    pub asker: SessionId,
    pub owner: SessionId,
    /// When the question was accepted; absent on mail from before waking
    /// mail existed.
    #[serde(default)]
    pub asked_at: Option<TimestampMs>,
    pub body: String,
    /// The asker waits for the answer.
    pub waiting: bool,
}

/// Questions `owner` can still answer and whose askers can still read
/// the answer, including those the user sent as the asker. Oldest first.
pub(super) fn owed_questions(
    c: &Connection,
    owner: SessionId,
    limit: u32,
) -> Result<Vec<OpenQuestion>> {
    if !schema_available(c)? {
        return Ok(Vec::new());
    }
    page_records(c, OWED_QUESTIONS, params![owner.to_string(), limit])
}

/// The unanswered questions `asker` sent, including those the user sent
/// acting as it, whose recipient can still answer. Oldest first.
pub(super) fn asked_questions(
    c: &Connection,
    asker: SessionId,
    limit: u32,
) -> Result<Vec<OpenQuestion>> {
    if !schema_available(c)? {
        return Ok(Vec::new());
    }
    page_records(c, ASKED_QUESTIONS, params![asker.to_string(), limit])
}

macro_rules! open_question {
    () => {
        concat!(
            "SELECT json_object('id', q.id, 'asker', q.sender, 'owner', q.recipient,
                                'asked_at', qa.accepted_at,
                                'body', json_extract(q.record, '$.mail.body'),
                                'waiting', json(CASE WHEN ",
            asker_waiting!(),
            " THEN 'true' ELSE 'false' END))
             FROM mail q JOIN agent_mail qa ON qa.id = q.id
             WHERE json_extract(q.record, '$.mail.kind') = 'question' AND ",
            unanswered!()
        )
    };
}

pub(super) const OWED_QUESTIONS: &str = concat!(
    open_question!(),
    " AND q.recipient = ?1 AND ",
    answerable!(),
    " AND NOT EXISTS(SELECT 1 FROM sessions qs WHERE qs.id = q.sender AND qs.archived = 1)
       AND NOT EXISTS(SELECT 1 FROM agents qr WHERE qr.id = q.sender AND qr.state = 'cancelled')
     ORDER BY qa.first_event LIMIT ?2"
);

pub(super) const ASKED_QUESTIONS: &str = concat!(
    open_question!(),
    " AND q.sender = ?1 AND ",
    answerable!(),
    " ORDER BY qa.first_event LIMIT ?2"
);

/// The most obligations of each kind an envelope lists.
const ENVELOPE_OBLIGATIONS: u32 = 8;

/// The envelope of a mail batch `id` is about to read at `now`.
pub(super) fn envelope(
    c: &Connection,
    id: SessionId,
    items: &[AgentInboxItem],
    now: TimestampMs,
) -> Result<Option<MailEnvelope>> {
    if !schema_available(c)? || items.is_empty() {
        return Ok(None);
    }
    let owed = owed_questions(c, id, ENVELOPE_OBLIGATIONS)?;
    let awaited = asked_questions(c, id, ENVELOPE_OBLIGATIONS)?;
    let mut named = Vec::new();
    let mut accepted = Vec::new();
    let mut answered = Vec::new();
    for item in items {
        let mail = &item.item.mail;
        named.extend([mail.from, mail.to]);
        if let Some(MailEvent::UserActed { peer, .. }) = item
            .context
            .as_ref()
            .and_then(|context| context.event.as_ref())
        {
            named.push(*peer);
        }
        let at: Option<i64> = c
            .query_row(
                "SELECT accepted_at FROM agent_mail WHERE id = ?1",
                [mail.id.to_string()],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if let Some(at) = at {
            accepted.push(MailTime {
                mail: mail.id,
                at: at.max(0) as u64,
                clock: None,
            });
        }
        if mail.kind == MailKind::Question
            && c.query_row(
                "SELECT EXISTS(SELECT 1 FROM mail WHERE reply_to = ?1
                     AND json_extract(record, '$.mail.kind') = 'answer')",
                [mail.id.to_string()],
                |row| row.get::<_, bool>(0),
            )?
        {
            answered.push(mail.id);
        }
    }
    named.extend(owed.iter().map(|q| q.asker));
    named.extend(awaited.iter().map(|q| q.owner));
    let agent = find_agent(c, id)?;
    let mut parties: Vec<MailParty> = Vec::new();
    for party in named {
        if parties.iter().any(|known| known.id == party) {
            continue;
        }
        let relation = if party == id {
            MailRelation::Own
        } else if agent.as_ref().is_some_and(|agent| agent.parent_id == party) {
            MailRelation::Parent
        } else if find_agent(c, party)?.is_some_and(|child| child.parent_id == id) {
            MailRelation::Child
        } else {
            MailRelation::Other
        };
        parties.push(MailParty {
            id: party,
            name: session_label(c, party)?,
            relation,
        });
    }
    let obligation = |question: &OpenQuestion, peer| MailObligation {
        question: question.id,
        peer,
        asked_at: question.asked_at,
        waiting: question.waiting,
    };
    Ok(Some(MailEnvelope {
        format: MailEnvelope::FORMAT,
        staged_at: now,
        parties,
        accepted,
        answered,
        owed: owed.iter().map(|q| obligation(q, q.asker)).collect(),
        awaited: awaited.iter().map(|q| obligation(q, q.owner)).collect(),
        // The executor that stages the batch says where.
        staging: None,
    }))
}

/// The most waited-for questions one notice pass considers.
const NOTICE_QUESTIONS: u32 = 256;

/// Questions whose asker waits for the answer and whose recipient has read
/// them, oldest first. Waiting askers are bounded by the agents a user has
/// started, so the search starts from them.
pub(super) const WAITED_QUESTIONS: &str = concat!(
    open_question!(),
    " AND q.sender IN (SELECT session_id FROM agent_waits WHERE retired = 0
                         AND json_extract(wait, '$.kind') = 'answer'
                       UNION SELECT id FROM agents WHERE state = 'waiting'
                         AND json_extract(record, '$.reason') = 'awaiting answer')
       AND ",
    asker_waiting!(),
    " AND ",
    answerable!(),
    " AND q.sequence <= (SELECT consumed FROM mailbox_cursors WHERE session_id = q.recipient)
     ORDER BY qa.first_event LIMIT ?1"
);

/// Send every notice due at `now`, and return when the next one is due.
pub(super) fn send_due(
    c: &Connection,
    limits: &MailLimits,
    now: TimestampMs,
) -> Result<Option<TimestampMs>> {
    let mut next = turns::time_out_waits(c, limits, now)?;
    if let Some(deadline) = wake_timers::mark_due(c, now)? {
        next = Some(next.map_or(deadline, |other| other.min(deadline)));
    }
    let waited: Vec<OpenQuestion> = page_records(c, WAITED_QUESTIONS, [NOTICE_QUESTIONS])?;
    for question in waited {
        let Some(state) = settled_idle(c, limits, question.owner)? else {
            continue;
        };
        if relayed(c, &question)? {
            continue;
        }
        // A finished or paused agent waits on nobody, and neither does a
        // root the user stopped.
        if matches!(state, None | Some(AgentState::Waiting))
            && commands::live_run(c, question.owner)?.is_none()
            && depends_on(c, question.owner, question.asker)?
        {
            cycle(c, limits, &question, now)?;
        } else if let Some(due) = remind(c, limits, &question, now)? {
            next = Some(next.map_or(due, |next| next.min(due)));
        }
    }
    Ok(next)
}

/// Whether `owner` settled with nothing left to run: no executing run or
/// unsettled turn, and nothing that would wake it. An agent must be waiting,
/// finished or paused; a paused agent reads a reminder in a one-turn answer
/// run, and a root the user stopped shows its reminders to the user. Returns
/// the agent's state, `None` inside for a root chat.
fn settled_idle(
    c: &Connection,
    limits: &MailLimits,
    owner: SessionId,
) -> Result<Option<Option<AgentState>>> {
    let state = find_agent(c, owner)?.map(|agent| agent.state);
    if commands::live_run(c, owner)?
        .is_some_and(|run| matches!(run.state, RunState::Running | RunState::Waiting))
        || c.query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_turns WHERE session_id = ?1 AND settled = 0)",
            [owner.to_string()],
            |row| row.get::<_, bool>(0),
        )?
        || state.is_some_and(|state| {
            !matches!(
                state,
                AgentState::Waiting
                    | AgentState::Paused
                    | AgentState::Complete
                    | AgentState::Failed
            )
        })
        || turns::wake_pending(c, limits, owner)?
    {
        return Ok(None);
    }
    Ok(Some(state))
}

/// The reminders of a question whose asker waits on its idle recipient: at
/// `reminder_ms` after it arrived and as long again later, and no third. An
/// agent's reminder wakes it; a root chat's is shown to the user, who has
/// usually been asked already, and starts no turn. Returns when the next
/// reminder is due.
fn remind(
    c: &Connection,
    limits: &MailLimits,
    question: &OpenQuestion,
    now: TimestampMs,
) -> Result<Option<TimestampMs>> {
    let Some(asked_at) = question.asked_at else {
        return Ok(None);
    };
    let (asker, owner) = (question.asker, question.owner);
    let root = find_agent(c, owner)?.is_none();
    for number in 1..=2u8 {
        let key = format!("reminder:{}:{number}", question.id);
        if !matches!(notice(c, (asker, owner), &key)?, Notice::Unsent) {
            continue;
        }
        let due = asked_at.saturating_add(limits.reminder_ms.saturating_mul(u64::from(number)));
        if due > now {
            return Ok(Some(due));
        }
        let name = session_label(c, asker)?;
        let short = short_id(question.id);
        let minutes = now.saturating_sub(asked_at) / 60_000;
        let event = MailEvent::Reminder {
            question: question.id,
            asked_at,
            notice: number,
        };
        let sent = if root {
            notices::send_quiet_notice(
                c,
                limits,
                DEFAULT_PENDING_MAIL,
                (asker, owner),
                event,
                &key,
                format!(
                    "{name} has waited {minutes} min for an answer to question {short}: '{}'. Answer it as this chat with kind answer.",
                    preview(&question.body, 200)
                ),
                now,
            )?
        } else {
            notices::send_notice(
                c,
                limits,
                DEFAULT_PENDING_MAIL,
                (asker, owner),
                event,
                &key,
                format!(
                    "Reminder: {name} has waited {minutes} min for your answer to question {short}. Reply with agent_send {}.",
                    mail::answer_call(asker, question.id)
                ),
                now,
            )?
        };
        // A full mailbox dropped it: it is tried again a reminder interval
        // later, not on every pass of the scheduler.
        if sent.is_none() {
            return Ok(Some(now.saturating_add(limits.reminder_ms.max(1))));
        }
        // The next reminder is due at its own time, and never before the next
        // pass. An agent's waits until it read this one; a root chat's starts
        // no turn and follows anyway.
        return Ok((number < 2).then(|| {
            asked_at
                .saturating_add(limits.reminder_ms.saturating_mul(2))
                .max(now.saturating_add(1))
        }));
    }
    Ok(None)
}

/// Whether the owner passed the question on: since it arrived the owner sent
/// mail on its correlation, or it has an open question of its own to someone
/// other than the asker, whose answer will wake it.
fn relayed(c: &Connection, question: &OpenQuestion) -> Result<bool> {
    let followed: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_mail q JOIN agent_mail a ON a.correlation_id = q.correlation_id
                 JOIN mail m ON m.id = a.id
             WHERE q.id = ?1 AND m.sender = ?2 AND a.first_event > q.first_event)",
        params![question.id.to_string(), question.owner.to_string()],
        |row| row.get(0),
    )?;
    Ok(followed
        || asked_questions(c, question.owner, NOTICE_QUESTIONS)?
            .iter()
            .any(|own| own.owner != question.asker))
}

/// Whether `owner` waits on `asker`: the asker is its child and it awaits
/// delegated work or waits on that child, or it awaits an answer from the
/// asker.
fn depends_on(c: &Connection, owner: SessionId, asker: SessionId) -> Result<bool> {
    if find_agent(c, asker)?.is_some_and(|agent| agent.parent_id == owner) {
        let delegated = find_agent(c, owner)?.is_some_and(|agent| {
            agent.state == AgentState::Waiting
                && agent.reason.as_deref() == Some("awaiting delegated work")
        });
        let child_wait = matches!(
            turns::wait_condition(c, owner)?,
            Some(AgentWait::Child { agent_id, .. }) if agent_id == asker
        );
        if delegated || child_wait {
            return Ok(true);
        }
    }
    Ok(asked_questions(c, owner, NOTICE_QUESTIONS)?
        .iter()
        .any(|own| own.owner == asker && own.waiting))
}

enum Notice {
    Unsent,
    Unread,
    Read,
}

fn notice(c: &Connection, (from, to): (SessionId, SessionId), key: &str) -> Result<Notice> {
    let id = notices::derived_id(from, to, key);
    let read: Option<bool> = c
        .query_row(
            "SELECT m.sequence <= b.consumed FROM mail m
             JOIN mailbox_cursors b ON b.session_id = m.recipient WHERE m.id = ?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match read {
        None => Notice::Unsent,
        Some(false) => Notice::Unread,
        Some(true) => Notice::Read,
    })
}

/// The cycle notices for a question nobody would answer: two to its owner,
/// each sent once the owner read the one before and settled again without
/// answering, then one to the owner's parent, or to the user when the owner
/// is a root chat. Their IDs derive from the question and the notice number,
/// so a retry sends nothing twice.
fn cycle(
    c: &Connection,
    limits: &MailLimits,
    question: &OpenQuestion,
    now: TimestampMs,
) -> Result<()> {
    let (asker, owner) = (question.asker, question.owner);
    let short = short_id(question.id);
    let name = session_label(c, asker)?;
    let call = mail::answer_call(asker, question.id);
    let event = |notice| MailEvent::Cycle {
        question: question.id,
        path: vec![asker, owner],
        notice,
    };
    let key = |notice| format!("cycle:{}:{notice}", question.id);
    let parent = find_agent(c, owner)?.map(|agent| agent.parent_id);
    for number in 1..=2 {
        match notice(c, (asker, owner), &key(number))? {
            Notice::Read => continue,
            Notice::Unread => return Ok(()),
            Notice::Unsent => {}
        }
        let text = if number == 1 {
            format!(
                "Question {short} from {name} is still unanswered. {name} is waiting for your answer, and you are waiting for {name}, so neither of you would run again. Reply with agent_send {call}."
            )
        } else {
            format!(
                "Second notice: question {short} from {name} is still unanswered, and {name} and you are each waiting for the other. Answer it with agent_send {call}; if you cannot, say why in the answer. Otherwise {} is told next.",
                if parent.is_some() {
                    "your parent"
                } else {
                    "the user"
                }
            )
        };
        notices::send_notice(
            c,
            limits,
            DEFAULT_PENDING_MAIL,
            (asker, owner),
            event(number),
            &key(number),
            text,
            now,
        )?;
        return Ok(());
    }
    let owner_name = session_label(c, owner)?;
    let asked = preview(&question.body, 200);
    match parent {
        Some(parent) => {
            notices::send_notice(
                c,
                limits,
                DEFAULT_PENDING_MAIL,
                (owner, parent),
                event(3),
                &key(3),
                format!(
                    "{owner_name} has not answered question {short} from {name} after two notices, and each of them is waiting for the other. {name} asked: '{asked}'. Help settle it: send {owner_name} what to answer, or redirect one of them."
                ),
                now,
            )?;
            let root = session(c, owner)?.root_id;
            if root != parent {
                notices::send_quiet_notice(
                    c,
                    limits,
                    DEFAULT_PENDING_MAIL,
                    (owner, root),
                    event(3),
                    &format!("cycle:{}:root", question.id),
                    format!(
                        "{owner_name} has not answered question {short} from {name} after two notices, and each of them is waiting for the other. {name} asked: '{asked}'. Its parent was told."
                    ),
                    now,
                )?;
            }
        }
        None => {
            notices::send_quiet_notice(
                c,
                limits,
                DEFAULT_PENDING_MAIL,
                (owner, owner),
                event(3),
                &key(3),
                format!(
                    "Question {short} from {name} is still unanswered after two notices, and {name} and this chat are each waiting for the other. {name} asked: '{asked}'. The user can answer it as this chat."
                ),
                now,
            )?;
        }
    }
    Ok(())
}

/// A final response Quip may send as an answer: the one that ended an answer
/// run, or a segment that replied to the parent. The runtime reads it from
/// the branch with what the segment it ends read and sent.
#[derive(Clone, Debug, PartialEq)]
pub struct FinalReply {
    /// The final response's node.
    pub node: NodeId,
    /// Its text, cut after `TEXT_BYTES` bytes.
    pub text: String,
    /// The length of its whole text in bytes, which is more than `text`
    /// holds when the text was cut.
    pub bytes: u64,
    /// The mail the segment read.
    pub read: Vec<MailId>,
    /// The arguments of each `agent_send` the segment called.
    pub sends: Vec<serde_json::Value>,
}

impl FinalReply {
    /// The most text of a final response Quip sends as an answer, in bytes:
    /// what one message carries.
    pub const TEXT_BYTES: usize = 64 * 1024;

    /// The final response `node` with its whole `text`, before the scan of
    /// its segment adds what it read and sent.
    pub fn new(node: NodeId, text: String) -> Self {
        Self {
            node,
            bytes: text.len() as u64,
            text,
            read: Vec::new(),
            sends: Vec::new(),
        }
    }
}

/// The parent or a user asking on its behalf can request one reply
/// from a finished child without registering a wait.
/// Match only the exact question that started this one-turn answer. The
/// ordinary question rules still exclude an earlier assignment, a reply
/// the parent read another way and a timed-out wait.
fn requested_reply(c: &Connection, run: RunId, question: MailId) -> Result<bool> {
    Ok(c.query_row(
        concat!(
            "SELECT EXISTS(SELECT 1 FROM agent_turns t
             JOIN agents child ON child.id = t.session_id
             JOIN mail q ON q.recipient = child.id AND q.sender = child.parent_id
             JOIN agent_mail qa ON qa.id = q.id
             WHERE t.run_id = ?1 AND t.kind = 'answer' AND t.settled = 0
               AND child.state IN ('complete','failed')
               AND json_extract(t.cause, '$.kind') = 'mailbox'
               AND json_extract(t.cause, '$.mail') = q.id AND q.id = ?2
               AND json_extract(q.record, '$.mail.kind') = 'question'
               AND json_extract(qa.record, '$.origin') IN ('agent', 'user')
               AND ",
            reply_outstanding!(),
            ")"
        ),
        params![run.to_string(), question.to_string()],
        |row| row.get(0),
    )?)
}

/// Send `reply` to one waiting asker or to a parent that explicitly
/// requested this reply. The segment must have read the question or a
/// notice about it and sent the asker nothing. The answer's ID derives
/// from the final response, so a retry sends nothing twice.
pub(super) fn capture(
    c: &Connection,
    limits: &MailLimits,
    policy: &AgentPolicy,
    (session, run): (SessionId, RunId),
    reply: &FinalReply,
    now: TimestampMs,
) -> Result<Option<MailId>> {
    let text = reply.text.trim();
    if !schema_available(c)? || text.is_empty() {
        return Ok(None);
    }
    let mut owed = owed_questions(c, session, NOTICE_QUESTIONS)?;
    // Preserve the single waiting asker's precedence. Without a wait,
    // only an unambiguous parent follow-up can receive this prose.
    if owed.len() != 1 {
        owed.retain(|question| question.waiting);
    }
    let [question] = owed.as_slice() else {
        return Ok(None);
    };
    if !question.waiting
        && (reply.read != [question.id]
            || !reply.sends.is_empty()
            || !requested_reply(c, run, question.id)?)
    {
        return Ok(None);
    }
    let asker = question.asker;
    let read = reply.read.contains(&question.id)
        || reply.read.iter().try_fold(false, |found, id| {
            Ok::<_, StoreError>(
                found
                    || c.query_row(
                        "SELECT EXISTS(SELECT 1 FROM agent_mail WHERE id = ?1
                             AND json_extract(record, '$.event.question') = ?2)",
                        params![id.to_string(), question.id.to_string()],
                        |row| row.get::<_, bool>(0),
                    )?,
            )
        })?;
    if !read {
        return Ok(None);
    }
    // Anything the segment sent the asker says what it meant to; a send
    // whose recipient cannot be told counts as one.
    for send in &reply.sends {
        let recipient = match send.get("recipient").and_then(serde_json::Value::as_str) {
            Some(recipient) => recipient.parse::<SessionId>().ok(),
            None => send
                .get("reply_to")
                .and_then(serde_json::Value::as_str)
                .and_then(|reply_to| reply_to.parse::<MailId>().ok())
                .and_then(|reply_to| mail::reply_recipient(c, session, reply_to).ok()),
        };
        if recipient.is_none_or(|recipient| recipient == asker) {
            return Ok(None);
        }
    }
    let unread = mail::waking_unread(c, asker)?;
    if unread >= u64::from(policy.max_pending_mail.get()) + u64::from(limits.system_headroom) {
        return Ok(None);
    }
    let id = notices::derived_id(session, asker, &format!("captured:{}", reply.node));
    let mut body = text.replace('\0', "");
    // A cut answer says so, and how to get the rest.
    let whole = reply.bytes.max(reply.text.len() as u64);
    if body.len() > FinalReply::TEXT_BYTES || (reply.text.len() as u64) < whole {
        let name = session_label(c, session)?;
        let marker = |kept: usize| {
            format!(
                "\n\n[Quip cut this answer after {kept} of its {whole} bytes, the most one message carries. Ask {name} for the rest.]"
            )
        };
        let mut end = FinalReply::TEXT_BYTES
            .saturating_sub(marker(FinalReply::TEXT_BYTES).len())
            .min(body.len());
        while !body.is_char_boundary(end) {
            end -= 1;
        }
        body.truncate(end);
        body.truncate(body.trim_end().len());
        body.push_str(&marker(body.len()));
    }
    let mail = AgentMail {
        id,
        from: session,
        to: asker,
        reply_to: Some(question.id),
        kind: MailKind::Answer,
        body,
        attachments: Vec::new(),
    };
    let correlation: String = c.query_row(
        "SELECT correlation_id FROM agent_mail WHERE id = ?1",
        [question.id.to_string()],
        |row| row.get(0),
    )?;
    let correlation = correlation
        .parse::<MailId>()
        .map_err(|_| StoreError::Corrupt("invalid mail correlation".into()))?;
    let mut context = AgentMailContext::new(id, correlation, AgentMailOrigin::Agent);
    context.captured = true;
    context.captured_node = Some(reply.node);
    if let Some(record) = answer_record(c, run)? {
        context.sent_from = Some(SentFrom {
            answer_run: run,
            chain: record.chain,
        });
    }
    if delivery::ends_chatter(&mail, context.origin, None) {
        delivery::reset_chatter(c, mail.from, mail.to)?;
    }
    let decided = delivery::decide(c, limits, policy, &mail, &context, now)?;
    mail::insert(
        c,
        &mail,
        context,
        Some(&decided),
        increment(last_sequence(c)?)?,
        now,
    )?;
    Ok(Some(id))
}

/// The most entries of each kind checkpoint notes list.
const NOTE_ENTRIES: u32 = 16;

/// What a compaction checkpoint of `id` restates after the model's summary,
/// read from the journal rather than the conversation: the questions `id`
/// owes and awaits, its child agents, and how much of the mail it sent is
/// held. `None` when there is nothing to say.
pub(super) fn checkpoint_notes(c: &Connection, id: SessionId) -> Result<Option<String>> {
    if !schema_available(c)? {
        return Ok(None);
    }
    let agent = find_agent(c, id)?;
    let describe = |peer: SessionId| -> Result<String> {
        let name = session_label(c, peer)?;
        Ok(
            if agent.as_ref().is_some_and(|agent| agent.parent_id == peer) {
                format!("your parent, {name}")
            } else if find_agent(c, peer)?.is_some_and(|child| child.parent_id == id) {
                format!("{name} (your child agent)")
            } else {
                name
            },
        )
    };
    let more = |shown: usize, text: &mut String| {
        if shown > NOTE_ENTRIES as usize {
            text.push_str("- and more, which are not shown.\n");
        }
    };
    let mut sections = Vec::new();
    let owed = owed_questions(c, id, NOTE_ENTRIES + 1)?;
    if !owed.is_empty() {
        let mut text = String::from("Questions you owe answers to:\n");
        for question in owed.iter().take(NOTE_ENTRIES as usize) {
            let _ = writeln!(
                text,
                "- {} from {}{}: \"{}\". Answer with agent_send {}.",
                question.id,
                describe(question.asker)?,
                if question.waiting {
                    ", who is waiting"
                } else {
                    ""
                },
                preview(&question.body, 200),
                mail::answer_call(question.asker, question.id)
            );
        }
        more(owed.len(), &mut text);
        sections.push(text);
    }
    let awaited = asked_questions(c, id, NOTE_ENTRIES + 1)?;
    if !awaited.is_empty() {
        let mut text = String::from(
            "Questions you are waiting for answers to; each answer arrives automatically:\n",
        );
        for question in awaited.iter().take(NOTE_ENTRIES as usize) {
            let _ = writeln!(
                text,
                "- {} to {}: \"{}\"",
                question.id,
                describe(question.owner)?,
                preview(&question.body, 200)
            );
        }
        more(awaited.len(), &mut text);
        sections.push(text);
    }
    let children: Vec<AgentRecord> = page_records(
        c,
        "SELECT record FROM agents WHERE parent_id = ?1
         ORDER BY state IN ('complete','failed','cancelled'), id LIMIT ?2",
        params![id.to_string(), NOTE_ENTRIES + 1],
    )?;
    if !children.is_empty() {
        let mut text = String::from("Your child agents:\n");
        for child in children.iter().take(NOTE_ENTRIES as usize) {
            let state = serde_json::to_value(child.state)?;
            let _ = write!(
                text,
                "- {} ({}): {}",
                session_label(c, child.id)?,
                child.id,
                state.as_str().unwrap_or("unknown")
            );
            if let Some(reason) = child.reason.as_deref().filter(|reason| !reason.is_empty()) {
                let _ = write!(text, " ({})", preview(reason, 120));
            }
            text.push('\n');
        }
        if children.len() > NOTE_ENTRIES as usize {
            text.push_str("- and more; agent_list lists them all.\n");
        }
        if children.iter().any(|child| {
            matches!(
                child.state,
                AgentState::Pending | AgentState::Running | AgentState::Waiting
            )
        }) {
            text.push_str(
                "Child results arrive automatically. Answer outstanding questions first. \
                 If blocked on a child, use agent_wait kind=child with its agent_id when available. \
                 Do not poll or use shell sleep.\n",
            );
        }
        sections.push(text);
    }
    let held: Vec<(String, i64)> = {
        let mut statement = c.prepare(HELD_MAIL)?;
        statement
            .query_map([id.to_string()], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    if !held.is_empty() {
        let mut text = String::from("Held mail, which its recipient reads when that changes:\n");
        for (recipient, count) in held {
            let recipient: SessionId = recipient
                .parse()
                .map_err(|_| StoreError::Corrupt("invalid mail recipient".into()))?;
            let _ = writeln!(
                text,
                "- {count} {} you sent to {}",
                if count == 1 { "message" } else { "messages" },
                describe(recipient)?
            );
        }
        sections.push(text);
    }
    // gent-host: replies to mail from outside Quip go through the sender's
    // own tools, so Quip cannot tell whether they were sent. Keep both
    // the external reply ID and the local ID for agent_mail_read. The body
    // stays in the mail because these notes are not wrapped as data.
    let since = consumed_at_last_checkpoint(c, id)?;
    let external: Vec<(String, String, String)> = {
        let mut statement = c.prepare(EXTERNAL_REPLIES)?;
        statement
            .query_map(
                params![id.to_string(), sql_integer(since)?, EXTERNAL_ENTRIES],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?
            .collect::<rusqlite::Result<_>>()?
    };
    if !external.is_empty() {
        let mut text = String::from(
            "External messages you read since the last checkpoint that expected a reply. Quip cannot see whether you replied. Check with the delivering service before replying. Use message_id for replies through that service and the call below each entry to reread it.\n",
        );
        for (label, message, mail) in &external {
            let _ = writeln!(
                text,
                "- message_id {message} from external sender \"{}\"\n  agent_mail_read {{\"mail\":[\"{mail}\"]}}",
                external_label_for_display(label),
            );
        }
        sections.push(text);
    }
    if sections.is_empty() {
        return Ok(None);
    }
    Ok(Some(format!(
        "Quip's notes at this checkpoint, from its records:\n\n{}",
        sections.join("\n").trim_end()
    )))
}

/// The most external messages a checkpoint's notes restate.
const EXTERNAL_ENTRIES: u32 = 4;

/// External mail to `?1` that expected a reply and that its model was shown
/// after the mailbox position `?2`, newest first. Return the sender's label,
/// external message ID and local mail ID.
const EXTERNAL_REPLIES: &str = "
    SELECT json_extract(a.record, '$.external.label'),
           json_extract(a.record, '$.external.message_id'), m.id
    FROM mail m JOIN agent_mail a ON a.id = m.id
        JOIN mailbox_cursors b ON b.session_id = m.recipient
    WHERE m.recipient = ?1 AND m.sequence > ?2 AND m.sequence <= b.consumed
      AND json_extract(a.record, '$.origin') = 'external'
      AND json_extract(a.record, '$.external.expects_reply') = 1
    ORDER BY m.sequence DESC LIMIT ?3";

/// How much of `id`'s mailbox its model had been shown when its latest
/// compaction checkpoint was written: 0 before the first.
fn consumed_at_last_checkpoint(c: &Connection, id: SessionId) -> Result<MailSequence> {
    let checkpoint: Option<i64> = c
        .query_row(
            "SELECT sequence FROM events
             WHERE session_id = ?1 AND json_extract(event, '$.type') = 'node_appended'
               AND json_extract(event, '$.data.node.payload.type') = 'compaction'
             ORDER BY sequence DESC LIMIT 1",
            [id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    let Some(checkpoint) = checkpoint else {
        return Ok(0);
    };
    let through: Option<i64> = c
        .query_row(
            "SELECT json_extract(event, '$.data.through') FROM events
             WHERE session_id = ?1 AND sequence < ?2
               AND json_extract(event, '$.type') = 'mail_consumed'
             ORDER BY sequence DESC LIMIT 1",
            params![id.to_string(), checkpoint],
            |row| row.get(0),
        )
        .optional()?;
    Ok(through.map_or(0, |through| through.max(0) as u64))
}

/// Unread agent mail a session sent that is held, by recipient: held when
/// it was accepted, or later reported held to the sender.
const HELD_MAIL: &str = "
    SELECT m.recipient, count(*) FROM mail m JOIN agent_mail a ON a.id = m.id
        JOIN mailbox_cursors b ON b.session_id = m.recipient
    WHERE m.sender = ?1 AND m.recipient != m.sender AND m.sequence > b.consumed
      AND json_extract(a.record, '$.origin') = 'agent'
      AND (json_extract(a.delivery, '$.decision.kind') = 'held'
           OR EXISTS(SELECT 1 FROM mail n JOIN agent_mail na ON na.id = n.id,
                         json_each(na.record, '$.event.mail') e
                     WHERE n.recipient = m.sender AND n.sender = m.recipient
                       AND json_extract(na.record, '$.event.kind') = 'held'
                       AND e.value = m.id))
    GROUP BY m.recipient ORDER BY min(m.sequence) LIMIT 16";
