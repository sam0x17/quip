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

pub(super) const OWED_QUESTIONS: &str = concat!(
    "SELECT json_object('id', q.id, 'asker', q.sender, 'owner', q.recipient,
                        'asked_at', qa.accepted_at, 'body', json_extract(q.record, '$.mail.body'))
     FROM mail q JOIN agent_mail qa ON qa.id = q.id
     WHERE q.recipient = ?1 AND json_extract(q.record, '$.mail.kind') = 'question'
       AND NOT EXISTS(SELECT 1 FROM sessions qs WHERE qs.id = q.sender AND qs.archived = 1)
       AND NOT EXISTS(SELECT 1 FROM agents qr WHERE qr.id = q.sender AND qr.state = 'cancelled')
       AND ",
    unanswered!(),
    " ORDER BY qa.first_event LIMIT ?2"
);
