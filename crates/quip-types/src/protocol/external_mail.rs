//! External mail: one message from outside Quip, handed to one chat by
//! `quip deliver` (gent-host). The daemon accepts it as waking agent mail
//! from and to the chat itself, with the origin
//! [`AgentMailOrigin::External`](crate::AgentMailOrigin::External), and
//! answers with a durable receipt that a resend of the same message repeats.

use crate::*;
use serde::{Deserialize, Serialize};

/// The most bytes of an external sender's label.
pub const EXTERNAL_LABEL_BYTES: usize = 128;
/// The most bytes of an external message's body: the agent mail limit.
pub const EXTERNAL_BODY_BYTES: usize = 64 * 1024;

/// A label prints the same in the model's text, a wrapper attribute and the
/// terminal only when it holds none of these.
const LABEL_REFUSED: [char; 6] = ['"', '<', '>', '&', '\\', '`'];

/// Checks an external sender's label: 1 to [`EXTERNAL_LABEL_BYTES`] bytes,
/// no surrounding white space, and no control character, Unicode format
/// character (such as a bidirectional override or a zero-width character)
/// or any of `` " < > & \ ` ``. A refused label is never rewritten, so what
/// the sender named is what every surface shows.
pub fn check_external_label(label: &str) -> Result<(), String> {
    if label.is_empty() {
        return Err("the sender label is empty".into());
    }
    if label.len() > EXTERNAL_LABEL_BYTES {
        return Err(format!(
            "the sender label is longer than {EXTERNAL_LABEL_BYTES} bytes"
        ));
    }
    if label.trim() != label {
        return Err("the sender label starts or ends with white space".into());
    }
    if let Some(character) = label.chars().find(|character| {
        character.is_control()
            || crate::tool_target::is_format(*character)
            || LABEL_REFUSED.contains(character)
    }) {
        return Err(format!(
            "the sender label contains {:?}, which is not allowed",
            character.escape_unicode().to_string()
        ));
    }
    Ok(())
}

/// A recorded label as Quip shows it: refused characters become `?` and a
/// label past [`EXTERNAL_LABEL_BYTES`] is cut at a character boundary. A
/// label that [`check_external_label`] accepts shows as it is; this guards
/// records that did not pass through it, such as an imported chat's.
pub fn external_label_for_display(label: &str) -> String {
    let mut shown = String::with_capacity(label.len().min(EXTERNAL_LABEL_BYTES));
    for character in label.trim().chars() {
        let character = if character.is_control()
            || crate::tool_target::is_format(character)
            || LABEL_REFUSED.contains(&character)
        {
            '?'
        } else {
            character
        };
        if shown.len() + character.len_utf8() > EXTERNAL_LABEL_BYTES {
            break;
        }
        shown.push(character);
    }
    if shown.is_empty() {
        shown.push('?');
    }
    shown
}

/// Checks an external message's body: not empty or only white space, at
/// most [`EXTERNAL_BODY_BYTES`] bytes and no NUL. The body is kept byte for
/// byte; duplicate detection compares it exactly.
pub fn check_external_body(body: &str) -> Result<(), String> {
    if body.trim().is_empty() {
        return Err("the message body is empty".into());
    }
    if body.len() > EXTERNAL_BODY_BYTES {
        return Err(format!(
            "the message body is {} bytes; the limit is {EXTERNAL_BODY_BYTES}",
            body.len()
        ));
    }
    if body.contains('\0') {
        return Err("the message body contains NUL".into());
    }
    Ok(())
}

/// [`ClientAction::DeliverExternalMail`]: hand `body` from the sender
/// `sender` to the chat `session_id` as external waking mail.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalMailRequest {
    pub session_id: SessionId,
    /// The sender's label, checked by [`check_external_label`].
    pub sender: String,
    /// The sender's id for the message. With `session_id` it keys duplicate
    /// detection; the nil UUID is refused.
    pub message_id: uuid::Uuid,
    #[serde(default)]
    pub expects_reply: bool,
    pub body: String,
}

/// [`ServerResult::ExternalMail`]: the receipt, or why the daemon refused
/// the message and changed nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ExternalMailOutcome {
    Accepted(ExternalMailReceipt),
    Refused {
        refusal: ExternalMailRefusal,
        message: String,
    },
    /// An outcome this build does not know.
    #[serde(other)]
    Unknown,
}

/// What accepting an external message decided. A resend of the same message
/// answers the original receipt with `duplicate` set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalMailReceipt {
    pub session_id: SessionId,
    pub message_id: uuid::Uuid,
    /// The mail the message became, derived from `session_id` and
    /// `message_id`.
    pub mail_id: MailId,
    pub disposition: ExternalDisposition,
    /// For `held`: why the mail waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<HoldReason>,
    /// For `queued`: when a rate limit lets the mail start a turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred_until: Option<TimestampMs>,
    /// The run the mail started or reaches, when the daemon knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    pub accepted_at: TimestampMs,
    /// The message was accepted before, with the same content; nothing was
    /// written and nothing woke.
    #[serde(default)]
    pub duplicate: bool,
    /// One sentence on what happens next.
    pub text: String,
}

/// What an accepted external message does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalDisposition {
    /// The idle chat starts a turn that begins with the message.
    StartedTurn,
    /// The chat reads it before its next model request, at its next turn, or
    /// when a rate limit allows.
    Queued,
    /// It is kept for later: the chat is paused, blocked or interrupted, or
    /// the engine is stopped. `reason` says which.
    Held,
    #[serde(other)]
    Unknown,
}

impl ExternalDisposition {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StartedTurn => "started_turn",
            Self::Queued => "queued",
            Self::Held => "held",
            Self::Unknown => "unknown",
        }
    }

    /// The disposition of a delivery decision.
    pub fn of(decision: &DeliveryDecision) -> Self {
        match decision {
            DeliveryDecision::Wake => Self::StartedTurn,
            DeliveryDecision::Held { .. } => Self::Held,
            DeliveryDecision::Boundary
            | DeliveryDecision::Deferred { .. }
            | DeliveryDecision::Queued
            | DeliveryDecision::Unknown => Self::Queued,
        }
    }
}

/// Why the daemon refused an external message. Nothing changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalMailRefusal {
    /// No chat with this id in this state directory.
    NotFound,
    /// The message id was already delivered to this chat with another
    /// sender, body or `expects_reply`.
    Conflict,
    /// The chat is archived (deleted).
    Archived,
    /// The chat is a cancelled agent.
    Cancelled,
    /// The chat cannot receive external mail: a child chat with no agent,
    /// or an ephemeral chat.
    NotDeliverable,
    /// The chat has as much unread mail as it may hold.
    MailboxFull,
    /// The label or body breaks the rules [`check_external_label`] and
    /// [`check_external_body`] state.
    Invalid,
    #[serde(other)]
    Unknown,
}

impl ExternalMailRefusal {
    /// The stable code `quip deliver` prints.
    pub const fn code(self) -> &'static str {
        match self {
            Self::NotFound => "session_not_found",
            Self::Conflict => "conflict",
            Self::Archived => "archived",
            Self::Cancelled => "cancelled",
            Self::NotDeliverable => "not_deliverable",
            Self::MailboxFull => "mailbox_full",
            Self::Invalid => "invalid_arguments",
            Self::Unknown => "refused",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn labels_are_refused_rather_than_rewritten() {
        for good in ["gent:alice@anza", "a", "Ünïcode label", &"x".repeat(128)] {
            assert_eq!(check_external_label(good), Ok(()), "{good}");
        }
        for bad in [
            "",
            " padded",
            "padded ",
            &"x".repeat(129),
            "line\nbreak",
            "tab\there",
            "bell\u{7}",
            "bidi\u{202e}txt",
            "zero\u{200b}width",
            "quote\"",
            "angle<",
            "angle>",
            "amp&",
            "back\\slash",
            "back`tick",
        ] {
            assert!(check_external_label(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn recorded_labels_show_without_refused_characters() {
        assert_eq!(external_label_for_display("gent:alice"), "gent:alice");
        assert_eq!(external_label_for_display(" a\u{202e}\"<b>\n"), "a???b?");
        assert_eq!(external_label_for_display(""), "?");
        assert_eq!(external_label_for_display(&"é".repeat(100)).len(), 128);
    }

    #[test]
    fn bodies_are_bounded_and_kept_exactly() {
        assert_eq!(check_external_body("  hello\n"), Ok(()));
        assert_eq!(
            check_external_body(&"x".repeat(EXTERNAL_BODY_BYTES)),
            Ok(())
        );
        assert!(check_external_body(&"x".repeat(EXTERNAL_BODY_BYTES + 1)).is_err());
        assert!(check_external_body(" \n\t").is_err());
        assert!(check_external_body("nul\0").is_err());
    }

    #[test]
    fn receipts_and_refusals_have_stable_shapes() {
        let session_id: SessionId = "019b0f6e-0000-7000-8000-000000000001".parse().unwrap();
        let mail_id: MailId = "019b0f6e-0000-7000-8000-000000000002".parse().unwrap();
        let message_id: uuid::Uuid = "0193f1c2-7a4b-7c3d-9e8f-0a1b2c3d4e5f".parse().unwrap();
        let accepted = ExternalMailOutcome::Accepted(ExternalMailReceipt {
            session_id,
            message_id,
            mail_id,
            disposition: ExternalDisposition::Held,
            reason: Some(HoldReason::EngineStopped),
            deferred_until: None,
            run_id: None,
            accepted_at: 1_765_470_000_000,
            duplicate: false,
            text: "Held.".into(),
        });
        assert_eq!(
            serde_json::to_value(&accepted).unwrap(),
            json!({
                "outcome": "accepted",
                "session_id": session_id,
                "message_id": message_id,
                "mail_id": mail_id,
                "disposition": "held",
                "reason": {"kind": "engine_stopped"},
                "accepted_at": 1_765_470_000_000u64,
                "duplicate": false,
                "text": "Held.",
            })
        );
        let refused = ExternalMailOutcome::Refused {
            refusal: ExternalMailRefusal::Conflict,
            message: "Other content.".into(),
        };
        assert_eq!(
            serde_json::to_value(&refused).unwrap(),
            json!({"outcome": "refused", "refusal": "conflict", "message": "Other content."})
        );
        let request = ClientAction::DeliverExternalMail(Box::new(ExternalMailRequest {
            session_id,
            sender: "gent:alice".into(),
            message_id,
            expects_reply: true,
            body: "Hello.".into(),
        }));
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            json!({"type": "deliver_external_mail", "data": {
                "session_id": session_id,
                "sender": "gent:alice",
                "message_id": message_id,
                "expects_reply": true,
                "body": "Hello.",
            }})
        );
    }

    #[test]
    fn values_from_a_newer_daemon_read_as_unknown() {
        let outcome: ExternalMailOutcome =
            serde_json::from_value(json!({"outcome": "redirected", "to": "elsewhere"})).unwrap();
        assert_eq!(outcome, ExternalMailOutcome::Unknown);
        let disposition: ExternalDisposition = serde_json::from_value(json!("bounced")).unwrap();
        assert_eq!(disposition, ExternalDisposition::Unknown);
        let refusal: ExternalMailRefusal = serde_json::from_value(json!("quota")).unwrap();
        assert_eq!(refusal, ExternalMailRefusal::Unknown);
        assert_eq!(refusal.code(), "refused");
    }

    #[test]
    fn decisions_map_to_dispositions() {
        assert_eq!(
            ExternalDisposition::of(&DeliveryDecision::Wake),
            ExternalDisposition::StartedTurn
        );
        for queued in [
            DeliveryDecision::Boundary,
            DeliveryDecision::Queued,
            DeliveryDecision::Deferred { until: 5 },
            DeliveryDecision::Unknown,
        ] {
            assert_eq!(
                ExternalDisposition::of(&queued),
                ExternalDisposition::Queued
            );
        }
        assert_eq!(
            ExternalDisposition::of(&DeliveryDecision::Held {
                reason: HoldReason::Interrupted
            }),
            ExternalDisposition::Held
        );
    }
}
