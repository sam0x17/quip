//! The pinned context lines (CT §4.3): the `environment`, `model` and
//! `date` attachment lines that open every session, with Claude Code's own
//! attachment objects and Quip's own frozen texts.
//!
//! Claude Code compares each object with the one it computes for the step:
//! the working directory, platform, shell and OS version, the model's
//! identity, and today's date. A difference makes it append its own line
//! and a change notice to the request, which the audit reports as a changed
//! conversation. So the objects are the ones calibration copied from the
//! Claude Code binary ([`Templates`]), and only the `date` field is patched
//! when a step is written. Each step runs with `TZ=UTC`
//! ([`super::control_variables`]), so the date Claude Code computes is the
//! UTC date Quip writes ([`utc_date`]); the model never sees it, only
//! Quip's own texts.
//!
//! The texts Claude Code joins into one system message right after the
//! first user message, with the `<system-reminder>` wrappers removed and
//! blank lines between them ([`pinned_message_text`]): a block list that
//! ends the request on the first round, a string on every later one.

use crate::{ErrorKind, ModelError, Result};
use quip_external_session::claude::write::AttachmentLine;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The environment line's text.
pub const HOST_TEXT: &str = "Conversation host: Quip.";

/// The attachment kinds Quip pins, in the order Claude Code writes them.
pub const PINNED_KINDS: [&str; 3] = ["environment", "model", "date"];

/// The attachment objects calibration copied for one binary and model:
/// the pinned kinds Claude Code wrote, in its order. A kind it didn't write
/// for the model isn't pinned either.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Templates {
    pub objects: Vec<Value>,
}

impl Templates {
    /// The pinned objects among Claude Code's own attachment lines, the
    /// first of each kind.
    pub fn from_attachments<'a>(attachments: impl IntoIterator<Item = &'a Value>) -> Self {
        let mut objects: Vec<Value> = Vec::new();
        for object in attachments {
            let Some(kind) = object["type"].as_str() else {
                continue;
            };
            if PINNED_KINDS.contains(&kind) && !objects.iter().any(|seen| seen["type"] == kind) {
                objects.push(object.clone());
            }
        }
        Self { objects }
    }

    fn get(&self, kind: &str) -> Option<&Value> {
        self.objects.iter().find(|object| object["type"] == kind)
    }

    /// Whether the templates hold the environment and date objects, the
    /// two Claude Code writes for every model, and a date in the shape
    /// [`utc_date`] patches.
    pub fn complete(&self) -> bool {
        self.get("environment").is_some_and(Value::is_object)
            && self
                .get("date")
                .and_then(|date| date["date"].as_str())
                .is_some_and(is_iso_date)
    }

    /// The model the `model` object names, if any.
    pub fn model_id(&self) -> Option<&str> {
        self.get("model")
            .and_then(|model| model["identity"]["modelId"].as_str())
    }
}

/// `YYYY-MM-DD`.
fn is_iso_date(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 10
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            4 | 7 => *byte == b'-',
            _ => byte.is_ascii_digit(),
        })
}

/// Quip's text for a pinned kind: the host, the model's wire id, and the
/// date the chat started, frozen for the life of the chat.
fn text(kind: &str, model: &str, started: &str) -> Option<String> {
    match kind {
        "environment" => Some(HOST_TEXT.to_owned()),
        "model" => Some(format!("Model: {model}")),
        "date" => Some(format!("Conversation started: {started}")),
        _ => None,
    }
}

/// The pinned lines for one step: the templates' objects, the date patched
/// to `today`, with Quip's texts for `model` and the chat's start date.
pub fn pinned_lines(
    templates: &Templates,
    model: &str,
    started: &str,
    today: &str,
) -> Result<Vec<AttachmentLine>> {
    let mut lines = Vec::with_capacity(templates.objects.len());
    for object in &templates.objects {
        let kind = object["type"].as_str().unwrap_or_default();
        let text = text(kind, model, started).ok_or_else(incomplete)?;
        let mut object = object.clone();
        if kind == "date" {
            if !object["date"].as_str().is_some_and(is_iso_date) {
                return Err(incomplete());
            }
            object["date"] = Value::String(today.to_owned());
        }
        lines.push(AttachmentLine::reminder(object, &text));
    }
    Ok(lines)
}

/// The date the pinned `date` line carries, if any.
pub fn pinned_date(lines: &[AttachmentLine]) -> Option<String> {
    lines
        .iter()
        .find(|line| line.object["type"] == "date")
        .and_then(|line| line.object["date"].as_str())
        .map(str::to_owned)
}

/// The system message Claude Code builds from the pinned lines: their texts,
/// in order, joined by blank lines. `None` without pinned lines.
pub fn pinned_message_text(templates: &Templates, model: &str, started: &str) -> Option<String> {
    let texts: Vec<String> = templates
        .objects
        .iter()
        .filter_map(|object| text(object["type"].as_str()?, model, started))
        .collect();
    (!texts.is_empty()).then(|| texts.join("\n\n"))
}

/// The same text from written lines, the wrappers removed.
pub fn lines_text(lines: &[AttachmentLine]) -> Option<String> {
    let texts: Vec<&str> = lines
        .iter()
        .map(|line| {
            line.rendered
                .strip_prefix("<system-reminder>\n")
                .and_then(|rest| rest.strip_suffix("\n</system-reminder>"))
                .unwrap_or(&line.rendered)
        })
        .collect();
    (!texts.is_empty()).then(|| texts.join("\n\n"))
}

fn incomplete() -> ModelError {
    ModelError::new(
        ErrorKind::Protocol,
        "the calibrated context lines hold an attachment Quip can't pin",
    )
}

/// The UTC date of `ms` after the Unix epoch, `YYYY-MM-DD`.
pub fn utc_date(ms: u64) -> String {
    let days = i64::try_from(ms / 86_400_000).unwrap_or(i64::MAX / 2);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

/// The proleptic Gregorian date `days` after 1970-01-01 (Howard Hinnant's
/// `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = u32::try_from(doy - (153 * mp + 2) / 5 + 1).unwrap_or(1);
    let month = u32::try_from(if mp < 10 { mp + 3 } else { mp - 9 }).unwrap_or(1);
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn templates() -> Templates {
        Templates::from_attachments(&[
            json!({"type": "environment", "snapshot": {"workingDirectory": "/w", "platform": "darwin"}}),
            json!({"type": "model", "identity": {"modelId": "claude-opus-5-5"}, "text": "You are"}),
            json!({"type": "session_context", "context": {}}),
            json!({"type": "date", "date": "2026-12-01"}),
            json!({"type": "date", "date": "2026-12-02"}),
        ])
    }

    #[test]
    fn utc_dates_follow_the_calendar() {
        assert_eq!(utc_date(0), "1970-01-01");
        assert_eq!(utc_date(951_782_400_000), "2000-02-29");
        assert_eq!(utc_date(1_796_947_199_999), "2026-12-10");
        assert_eq!(utc_date(1_796_947_200_000), "2026-12-11");
        assert_eq!(utc_date(4_107_542_400_000), "2100-03-01");
    }

    /// The first object of each pinned kind is kept in Claude Code's order;
    /// the date is patched and the texts are Quip's.
    #[test]
    fn templates_become_the_pinned_lines() {
        let templates = templates();
        assert_eq!(templates.objects.len(), 3);
        assert!(templates.complete());
        assert_eq!(templates.model_id(), Some("claude-opus-5-5"));
        let lines =
            pinned_lines(&templates, "claude-opus-5-5", "2026-11-30", "2026-12-11").unwrap();
        assert_eq!(lines[0].object["snapshot"]["workingDirectory"], "/w");
        assert_eq!(
            lines[2].object,
            json!({"type": "date", "date": "2026-12-11"})
        );
        assert_eq!(
            lines[1].rendered,
            "<system-reminder>\nModel: claude-opus-5-5\n</system-reminder>"
        );
        let text = "Conversation host: Quip.\n\nModel: claude-opus-5-5\n\nConversation started: 2026-11-30";
        assert_eq!(
            pinned_message_text(&templates, "claude-opus-5-5", "2026-11-30").as_deref(),
            Some(text)
        );
        assert_eq!(lines_text(&lines).as_deref(), Some(text));
        assert_eq!(pinned_date(&lines).as_deref(), Some("2026-12-11"));
        assert_eq!(pinned_date(&[]), None);
        assert_eq!(pinned_message_text(&Templates::default(), "m", "d"), None);
    }

    #[test]
    fn a_date_in_another_shape_is_refused() {
        let templates = Templates::from_attachments(&[
            json!({"type": "environment", "snapshot": {}}),
            json!({"type": "date", "date": "Thursday"}),
        ]);
        assert!(!templates.complete());
        assert!(pinned_lines(&templates, "m", "d", "2026-12-11").is_err());
    }
}
