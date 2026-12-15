//! Where a status, warning, error or panel line stands among the entries.
//!
//! A notice follows whatever the chat shows when it arrives. That is the last
//! saved entry, unless a reply is streaming: the notice then follows the
//! streaming reply and the tool calls it already shows, and stays there once
//! the reply is saved, ahead of the calls that started streaming after it.

use super::{EntryKind, Kind, Notice, Transcript};
use quip_types::NodeId;
use ratatui::text::Line;
use std::ops::RangeBounds;

/// Where a notice stands relative to the entry it follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Place {
    /// After the entry and everything it draws.
    After,
    /// After the reply that was streaming below the entry when the notice
    /// arrived, and before that reply's tool call with this index, since
    /// only the calls before it had started. The notice moves into the reply
    /// once the reply is saved.
    Streaming(usize),
    /// Inside the entry, a saved reply, before its tool call with this index.
    BeforeCall(usize),
}

impl Transcript {
    /// Whether a reply is streaming below the window and how many tool calls
    /// it shows, or `None` when none is. Notices that arrive meanwhile follow
    /// the reply.
    pub(crate) fn set_streaming_reply(&mut self, calls: Option<usize>) {
        self.reply = calls;
    }

    /// The notices that follow the streaming reply, or a reply that streamed
    /// and is not saved yet, and stand before its tool calls in `calls`:
    /// `0..=0` before the first call, `n..` after a reply showing `n` calls.
    pub(crate) fn streaming_notice_rows(
        &self,
        width: u16,
        calls: impl RangeBounds<usize>,
    ) -> Vec<Line<'static>> {
        let latest = self.latest_id();
        let mut rows = self.new_rows();
        self.render_notices(&mut rows, width, |notice| {
            notice.after == latest
                && matches!(notice.place, Place::Streaming(call) if calls.contains(&call))
        });
        rows.finish(width)
    }

    /// Where a notice arriving now after `after` stands.
    pub(super) fn place(&self, after: Option<NodeId>) -> Place {
        if let Some(calls) = self.reply {
            return Place::Streaming(calls);
        }
        // A reply that streamed but is not saved yet still comes before a
        // later notice, as it does once saved.
        match self.notices.back() {
            Some(Notice {
                after: last,
                place: Place::Streaming(calls),
                ..
            }) if *last == after => Place::Streaming(*calls),
            _ => Place::After,
        }
    }

    /// Settles the notices that followed a reply streaming below `previous`
    /// now that the window's last entry was saved after it. When that entry
    /// is the reply, they move into it; when it is something else, the reply
    /// was never saved and they stay after `previous`. An entry that draws
    /// nothing passes them on to the next one.
    pub(super) fn settle_notices(&mut self, previous: Option<NodeId>) {
        let Some(entry) = self.entries.back() else {
            return;
        };
        let id = entry.id;
        // A failed attempt is the reply too, and draws its error line even
        // when it has nothing else.
        let drawn = !entry.sections.is_empty()
            || matches!(
                entry.kind,
                EntryKind::Tool { .. } | EntryKind::Shell(_) | EntryKind::Failed { .. }
            );
        let reply = drawn
            && matches!(
                entry.kind,
                EntryKind::Assistant | EntryKind::Diagnostic | EntryKind::Failed { .. }
            );
        let calls = entry
            .sections
            .iter()
            .filter(|section| matches!(section.kind, Kind::Tool(_)))
            .count();
        for notice in &mut self.notices {
            let Place::Streaming(call) = notice.place else {
                continue;
            };
            if notice.after != previous {
                continue;
            }
            if !drawn {
                notice.after = Some(id);
            } else if !reply {
                notice.place = Place::After;
            } else {
                notice.after = Some(id);
                notice.place = if call < calls {
                    Place::BeforeCall(call)
                } else {
                    Place::After
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Transcript;
    use quip_types::{
        AttemptFailure, BranchId, ContentBlock, ConversationNode, Message, NodeId, NodePayload,
        Role, RunId, SessionId, SystemPatch,
    };

    fn node(payload: NodePayload) -> ConversationNode {
        ConversationNode {
            step_ms: None,
            id: NodeId::new(),
            session_id: SessionId::new(),
            branch_id: BranchId::new(),
            parent: None,
            payload,
            created_at: 1,
        }
    }

    fn message(role: Role, text: &str) -> ConversationNode {
        node(NodePayload::Message(Message::text(role, text)))
    }

    /// A reply with its text and a `read` call per path.
    fn reply(text: &str, paths: &[&str]) -> ConversationNode {
        let mut message = Message::text(Role::Assistant, text);
        for path in paths {
            message.content.push(ContentBlock::ToolCall {
                call_id: format!("call-{path}"),
                name: "read".into(),
                arguments: serde_json::json!({ "path": path }),
                item: None,
            });
        }
        node(NodePayload::Message(message))
    }

    /// A failed model attempt with its partial text, if any, and the tool
    /// calls it had started, as the executor saves it.
    fn failed(text: &str, calls: &[&str], message: &str) -> ConversationNode {
        let calls: Vec<_> = calls
            .iter()
            .enumerate()
            .map(|(index, name)| serde_json::json!({"index": index, "name": name}))
            .collect();
        node(NodePayload::InterruptedAssistant {
            run_id: RunId::new(),
            content: if text.is_empty() {
                Vec::new()
            } else {
                vec![ContentBlock::text(text)]
            },
            model: None,
            usage: None,
            reason: format!("Backend: {message}"),
            partial_response: serde_json::json!({ "tool_calls": calls }),
            failure: Some(AttemptFailure {
                message: message.into(),
                cause: None,
                retry_attempt: None,
                ..Default::default()
            }),
        })
    }

    fn text(rows: &[ratatui::text::Line<'static>]) -> Vec<String> {
        rows.iter()
            .map(|row| row.to_string().trim_end().to_owned())
            .filter(|row| !row.is_empty())
            .collect()
    }

    /// The window's rows, then the rows the terminal draws below them for
    /// the streaming reply, without blank rows.
    fn screen(transcript: &mut Transcript, streaming: &[&str]) -> Vec<String> {
        let mut rows = text(transcript.rows(80));
        rows.extend(streaming.iter().map(|row| (*row).to_owned()));
        rows.extend(text(&transcript.streaming_notice_rows(80, ..)));
        rows
    }

    #[test]
    fn a_notice_during_a_streaming_reply_follows_it_while_it_streams_and_once_saved() {
        let mut transcript = Transcript::new();
        transcript.append(&message(Role::User, "Reply slowly."));
        transcript.add_warning("Before the reply.".into());
        transcript.set_streaming_reply(Some(0));
        transcript.add_warning("During the reply.".into());
        assert_eq!(
            screen(&mut transcript, &[" Streaming slowly."]),
            [
                " Reply slowly.",
                " Warning: Before the reply.",
                " Streaming slowly.",
                " Warning: During the reply.",
            ]
        );
        transcript.set_streaming_reply(None);
        transcript.append(&reply("Slow reply done.", &[]));
        transcript.add_notice("After the reply.".into(), true);
        assert!(transcript.streaming_notice_rows(80, ..).is_empty());
        assert_eq!(
            screen(&mut transcript, &[]),
            [
                " Reply slowly.",
                " Warning: Before the reply.",
                " Slow reply done.",
                " Warning: During the reply.",
                " After the reply.",
            ]
        );
    }

    #[test]
    fn a_notice_stands_before_the_tool_calls_that_started_streaming_after_it() {
        let mut transcript = Transcript::new();
        transcript.append(&message(Role::User, "Read both."));
        transcript.set_streaming_reply(Some(0));
        transcript.add_warning("Before any call.".into());
        transcript.set_streaming_reply(Some(1));
        transcript.add_warning("After the first call.".into());
        transcript.set_streaming_reply(Some(2));
        transcript.add_warning("After both calls.".into());
        assert_eq!(
            text(&transcript.streaming_notice_rows(80, 0..=0)),
            [" Warning: Before any call."]
        );
        assert_eq!(
            text(&transcript.streaming_notice_rows(80, 1..=1)),
            [" Warning: After the first call."]
        );
        assert_eq!(
            text(&transcript.streaming_notice_rows(80, 2..)),
            [" Warning: After both calls."]
        );
        transcript.set_streaming_reply(None);
        transcript.append(&reply("Reading.", &["a.txt", "b.txt"]));
        let rows = screen(&mut transcript, &[]);
        let position = |needle: &str| {
            rows.iter()
                .position(|row| row.contains(needle))
                .unwrap_or_else(|| panic!("{needle} in {rows:#?}"))
        };
        let order = [
            "Reading.",
            "Before any call.",
            "a.txt",
            "After the first call.",
            "b.txt",
            "After both calls.",
        ]
        .map(position);
        assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{rows:#?}");
    }

    #[test]
    fn a_notice_during_a_reply_that_fails_stays_after_the_failed_attempt() {
        let mut transcript = Transcript::new();
        transcript.append(&message(Role::User, "Reply slowly."));
        transcript.set_streaming_reply(Some(0));
        transcript.add_warning("During the reply.".into());
        transcript.set_streaming_reply(None);
        transcript.append(&failed("Partial reply.", &[], "gone"));
        assert_eq!(
            screen(&mut transcript, &[]),
            [
                " Reply slowly.",
                " Partial reply.",
                " Error: gone",
                " Warning: During the reply.",
            ]
        );

        // A failed attempt with no text still draws its error line, so the
        // notice stays with it rather than moving into the retry's reply.
        let mut transcript = Transcript::new();
        transcript.append(&message(Role::User, "Reply slowly."));
        transcript.set_streaming_reply(Some(0));
        transcript.add_warning("During the reply.".into());
        transcript.set_streaming_reply(None);
        transcript.append(&failed("", &[], "gone"));
        transcript.append(&reply("Retried reply.", &[]));
        assert_eq!(
            screen(&mut transcript, &[]),
            [
                " Reply slowly.",
                " Error: gone",
                " Warning: During the reply.",
                " Retried reply.",
            ]
        );
    }

    #[test]
    fn a_notice_stands_before_the_calls_a_failed_attempt_started_after_it() {
        let mut transcript = Transcript::new();
        transcript.append(&message(Role::User, "Read both."));
        transcript.set_streaming_reply(Some(0));
        transcript.add_warning("Before any call.".into());
        transcript.set_streaming_reply(Some(1));
        transcript.add_warning("After the first call.".into());
        transcript.set_streaming_reply(Some(2));
        transcript.add_warning("After both calls.".into());
        transcript.set_streaming_reply(None);
        transcript.append(&failed("Reading.", &["write", "read"], "gone"));
        let rows = screen(&mut transcript, &[]);
        let position = |needle: &str| {
            rows.iter()
                .position(|row| row.trim().trim_start_matches("Warning: ") == needle)
                .unwrap_or_else(|| panic!("{needle} in {rows:#?}"))
        };
        let order = [
            "Reading.",
            "Before any call.",
            "write",
            "After the first call.",
            "read",
            "After both calls.",
        ]
        .map(position);
        assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{rows:#?}");
    }

    #[test]
    fn a_notice_after_the_stream_ends_follows_the_reply_that_is_not_saved_yet() {
        let mut transcript = Transcript::new();
        transcript.append(&message(Role::User, "Reply slowly."));
        transcript.set_streaming_reply(Some(0));
        transcript.add_notice("Streaming.".into(), true);
        transcript.add_notice("Still streaming.".into(), true);
        transcript.set_streaming_reply(None);
        transcript.add_warning("Ended, not saved yet.".into());
        assert_eq!(
            screen(&mut transcript, &[]),
            [
                " Reply slowly.",
                " Still streaming.",
                " Warning: Ended, not saved yet.",
            ]
        );
        transcript.append(&reply("Slow reply done.", &[]));
        assert_eq!(
            screen(&mut transcript, &[]),
            [
                " Reply slowly.",
                " Slow reply done.",
                " Still streaming.",
                " Warning: Ended, not saved yet.",
            ]
        );
    }

    #[test]
    fn notices_stay_after_their_entry_when_the_reply_is_never_saved() {
        let mut transcript = Transcript::new();
        transcript.append(&message(Role::User, "First prompt"));
        transcript.set_streaming_reply(Some(0));
        transcript.add_warning("During the reply.".into());
        transcript.set_streaming_reply(None);
        // An entry that draws nothing does not take the notice.
        transcript.append(&node(NodePayload::SystemPatch(SystemPatch::default())));
        transcript.append(&message(Role::User, "Second prompt"));
        transcript.append(&reply("Second reply.", &[]));
        assert_eq!(
            screen(&mut transcript, &[]),
            [
                " First prompt",
                " Warning: During the reply.",
                " Second prompt",
                " Second reply.",
            ]
        );
    }

    #[test]
    fn a_status_after_a_saved_reply_replaces_the_one_that_followed_it_while_streaming() {
        let mut transcript = Transcript::new();
        let user = message(Role::User, "Reply slowly.");
        let answer = reply("Slow reply done.", &[]);
        transcript.append(&user);
        transcript.set_streaming_reply(Some(0));
        transcript.add_notice("First status".into(), true);
        transcript.set_streaming_reply(None);
        transcript.append(&answer);
        transcript.add_notice("Second status".into(), true);
        // A later history read rebuilds the window with the same placement.
        transcript.replace(&[user, answer]);
        assert_eq!(
            screen(&mut transcript, &[]),
            [" Reply slowly.", " Slow reply done.", " Second status"]
        );
    }
}
