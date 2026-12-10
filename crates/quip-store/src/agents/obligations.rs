//! Obligations, derived from mail rows, waits and timestamps: the questions
//! a session owes answers to and the questions it waits on.

use super::*;
use serde::Deserialize;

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

/// The unanswered questions anyone asked `owner`, including those the user
/// sent acting as the asker, whose asker can still read an answer: its chat
/// is not deleted and it is not a cancelled agent. Oldest first.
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
    " AND q.recipient = ?1
       AND NOT EXISTS(SELECT 1 FROM sessions qs WHERE qs.id = q.sender AND qs.archived = 1)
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

/// The format 2 envelope of a mail batch `id` is about to read at `now`.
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
    }))
}

/// Send every notice due at `now`, and return when the next one is due.
pub(super) fn send_due(
    c: &Connection,
    limits: &MailLimits,
    now: TimestampMs,
) -> Result<Option<TimestampMs>> {
    turns::time_out_waits(c, limits, now)
}
