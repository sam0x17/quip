//! A reply belongs to a delivered prompt or visible observer feedback.
//! Classify the native projection before adding request-only instructions.

use super::{ContentBlock, MessageOrigin, NativeProjection, Provenance, Role, TextBlobKind};
use quip_types::ReplySource;

/// Return a delivery still waiting for a visible parent response.
/// Prefer a pending review to a user-role message. The latter may be a
/// scheduled goal objective that follows the review during handoff.
/// Only the executor knows whether this is a parent turn. Interrupted
/// attempts have no projected messages. Neither a mail pair nor a real
/// call without text can answer the user.
pub(crate) fn pending_text_reply(projection: &NativeProjection) -> Option<(usize, ReplySource)> {
    if projection.messages.len() != projection.provenance.len() {
        return None;
    }
    let mut user = None;
    for (index, (message, source)) in projection
        .messages
        .iter()
        .zip(&projection.provenance)
        .enumerate()
        .rev()
    {
        match (message.role, source.origin) {
            (Role::Assistant, MessageOrigin::Assistant) if text_before_tools(&message.content) => {
                break;
            }
            (Role::User, MessageOrigin::User)
                if *source == Provenance::new(MessageOrigin::User)
                    && !projection.asks_observer_at(index) =>
            {
                user.get_or_insert((index, ReplySource::User));
            }
            (_, MessageOrigin::Checkpoint) => {
                return match projection.reply_notices.checkpoint_reply_due {
                    Some(ReplySource::Observer) => Some((index, ReplySource::Observer)),
                    Some(ReplySource::User) => user.or(Some((index, ReplySource::User))),
                    None => user,
                };
            }
            (Role::User, MessageOrigin::Observer) => {
                let Some(text) = super::observer_text(projection, index) else {
                    continue;
                };
                if text.starts_with("Observer intervention: ")
                    || (text.starts_with("Observer: ")
                        && !(index > 0 && projection.asks_observer_at(index - 1)))
                {
                    return Some((index, ReplySource::Observer));
                }
            }
            _ => {}
        }
    }
    user
}

/// Inspect the ordered response as it will appear in chat history.
/// Count displayable Thinking and its saved preview as progress. Never
/// inspect a provider seal, open a blob or copy narration into the prompt.
pub(crate) fn text_before_tools(content: &[ContentBlock]) -> bool {
    for (index, block) in content.iter().enumerate() {
        let (text, clipped) = match block {
            ContentBlock::ToolCall { .. } => return false,
            ContentBlock::Thinking { text, seal: None }
            | ContentBlock::TextBlob {
                kind: TextBlobKind::Thinking,
                preview: text,
                seal: None,
                ..
            } => {
                if quip_types::has_visible_text(text) {
                    return true;
                }
                continue;
            }
            ContentBlock::Text { text, .. } => (text, false),
            ContentBlock::TextBlob {
                kind: TextBlobKind::Text,
                preview,
                source,
                ..
            } => (
                preview,
                quip_types::clipped_goal_report(preview, source.byte_length),
            ),
            _ => continue,
        };
        if quip_types::has_visible_text(text)
            && (index + 1 != content.len() || !reports_only(text, clipped))
        {
            return true;
        }
    }
    false
}

// A terminal completion report is folded by the client. Preserve ordinary
// JSON and code examples, and any prose outside the folded fences.
fn reports_only(mut text: &str, clipped: bool) -> bool {
    while !text.trim().is_empty() {
        let trimmed = text.trim_start();
        let generic = trimmed.starts_with("```json\n");
        let fence = if generic {
            "```json\n"
        } else {
            "```quip-goal\n"
        };
        let Some(body) = trimmed.strip_prefix(fence) else {
            return false;
        };
        let Some((body, rest)) = body.split_once("\n```") else {
            return clipped && !generic && body.trim_start().starts_with('{');
        };
        if quip_types::goal_report_label(body, generic).is_none() {
            return false;
        }
        text = rest;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::project_native;
    use quip_types::{
        BlobRef, BranchId, CheckpointNotes, ConversationNode, IMPORT_BOUNDARY_KIND,
        IMPORT_END_NOTICE, Message, NodeId, NodePayload, OBSERVER_KIND, SessionId,
    };

    fn project(payloads: impl IntoIterator<Item = NodePayload>) -> NativeProjection {
        let session_id = SessionId::new();
        let branch_id = BranchId::new();
        let mut parent = None;
        let path = payloads
            .into_iter()
            .map(|payload| {
                let id = NodeId::new();
                ConversationNode {
                    id,
                    session_id,
                    branch_id,
                    parent: parent.replace(id),
                    payload,
                    created_at: 1,
                    step_ms: None,
                }
            })
            .collect::<Vec<_>>();
        let projection = project_native(&path).unwrap();
        assert!(projection.issues.is_empty());
        projection
    }

    fn prompt(text: &str) -> NodePayload {
        NodePayload::Message(Message::text(Role::User, text))
    }

    fn custom(kind: &str, display: bool, text: &str) -> NodePayload {
        NodePayload::CustomMessage {
            kind: kind.into(),
            display,
            content: vec![ContentBlock::text(text)],
        }
    }

    fn call() -> ContentBlock {
        ContentBlock::tool_call("a", "read", serde_json::json!({}))
    }

    #[test]
    fn narration_before_the_first_call_counts_in_either_channel() {
        let saved = |kind| ContentBlock::TextBlob {
            source: BlobRef {
                sha256: "a".repeat(64),
                byte_length: 30_000,
                media_type: "text/plain".into(),
            },
            preview: "Checking.".into(),
            kind,
            seal: None,
            item: None,
        };
        assert!(!text_before_tools(&[]));
        assert!(!text_before_tools(&[ContentBlock::text(
            "\u{ad}\u{61c}\u{34f}\u{fe0f}"
        )]));
        let report = "```quip-goal\n{\"revision\":1,\"criteria\":{}}\n```";
        assert!(!text_before_tools(&[ContentBlock::text(report)]));
        assert!(text_before_tools(&[ContentBlock::text(format!(
            "Done.\n{report}"
        ))]));
        assert!(text_before_tools(&[ContentBlock::text(
            "```json\n{\"hello\":1}\n```"
        )]));
        assert!(text_before_tools(&[
            ContentBlock::thinking("Checking."),
            call()
        ]));
        assert!(text_before_tools(&[saved(TextBlobKind::Thinking), call()]));
        assert!(!text_before_tools(&[
            ContentBlock::thinking("  "),
            ContentBlock::text(" \n\t\u{a0}\u{200b}\u{2060}\u{feff}"),
            call(),
            ContentBlock::text("Too late."),
            call(),
        ]));
        assert!(text_before_tools(&[
            ContentBlock::thinking("Considering."),
            ContentBlock::text(" "),
            ContentBlock::text("確認します。"),
            call(),
        ]));
        assert!(text_before_tools(&[saved(TextBlobKind::Text), call()]));
        let mut clipped = saved(TextBlobKind::Text);
        let ContentBlock::TextBlob { preview, .. } = &mut clipped else {
            unreachable!()
        };
        *preview = "```quip-goal\n{\"revision\":1,\"criteria\":{".into();
        assert!(!text_before_tools(&[clipped]));
    }

    #[test]
    fn fresh_prompts_and_steering_survive_interrupted_attempts_and_silent_tools() {
        let mut path = vec![prompt("Check the numbers.")];
        assert_eq!(
            pending_text_reply(&project(path.clone())),
            Some((0, ReplySource::User))
        );
        let mut assistant = Message::text(Role::Assistant, " ");
        assistant.content.push(call());
        let mut result = Message::text(Role::Tool, "Found them.");
        result.tool_call_id = Some("a".into());
        path.extend([
            NodePayload::InterruptedAssistant {
                run_id: quip_types::RunId::new(),
                content: vec![ContentBlock::text("Discarded draft.")],
                model: None,
                usage: None,
                reason: "Interrupted.".into(),
                partial_response: serde_json::Value::Null,
                failure: None,
            },
            NodePayload::Message(assistant),
            NodePayload::Message(result),
        ]);
        assert_eq!(
            pending_text_reply(&project(path.clone())),
            Some((0, ReplySource::User))
        );
        path.push(NodePayload::Message(Message::text(
            Role::Assistant,
            "Done.",
        )));
        assert_eq!(pending_text_reply(&project(path.clone())), None);
        path.push(prompt("Check the dates too."));
        assert_eq!(
            pending_text_reply(&project(path)),
            Some((4, ReplySource::User))
        );
    }

    #[test]
    fn direct_observer_exchanges_neither_request_nor_replace_a_parent_reply() {
        let question = prompt(" /observer Any gaps?");
        let response = custom(OBSERVER_KIND, true, "Observer: Recheck the year.");
        let dialogue = [question, response.clone()];
        assert_eq!(pending_text_reply(&project(dialogue.clone())), None);
        for input in [
            prompt("Check the dates."),
            response,
            custom(
                OBSERVER_KIND,
                true,
                "Observer intervention: Check the year.",
            ),
        ] {
            let source = if matches!(input, NodePayload::Message(_)) {
                ReplySource::User
            } else {
                ReplySource::Observer
            };
            let path = std::iter::once(input).chain(dialogue.clone());
            assert_eq!(pending_text_reply(&project(path)), Some((0, source)));
        }
    }

    #[test]
    fn a_scheduled_objective_cannot_hide_pending_observer_feedback() {
        let advice = custom(OBSERVER_KIND, true, "Observer: Explain this result.");
        let checkpoint = NodePayload::Compaction {
            summary: "A check finished.".into(),
            first_kept: None,
            source_revision: 1,
            system_checkpoint: Default::default(),
            controller_notes: Some(CheckpointNotes {
                reply_due: Some(ReplySource::Observer),
                ..Default::default()
            }),
        };
        for note in [advice, checkpoint] {
            let mut path = vec![note, prompt("Check the next result.")];
            assert_eq!(
                pending_text_reply(&project(path.clone())),
                Some((0, ReplySource::Observer))
            );
            path.push(NodePayload::Message(Message::text(
                Role::Assistant,
                "Done.",
            )));
            assert_eq!(pending_text_reply(&project(path)), None);
        }
    }

    #[test]
    fn synthetic_context_and_imported_messages_do_not_request_a_reply() {
        let start = quip_types::import_start_notice(
            quip_types::ExternalAgent::ClaudeCode,
            "history.jsonl",
            "abc",
            "undated",
        );
        let advice = "Observer: Recheck the year.";
        let mut path = vec![
            NodePayload::Compaction {
                summary: advice.into(),
                first_kept: None,
                source_revision: 1,
                system_checkpoint: Default::default(),
                controller_notes: Some(CheckpointNotes {
                    user_turns: vec!["Earlier prompt.".into()],
                    pending_replies: "Deferred mail.".into(),
                    ..Default::default()
                }),
            },
            custom(IMPORT_BOUNDARY_KIND, true, &start),
            prompt("Copied question."),
            custom(OBSERVER_KIND, true, advice),
            custom(IMPORT_BOUNDARY_KIND, true, IMPORT_END_NOTICE),
            custom(
                crate::interchange::import::GOAL_CONTINUE_KIND,
                false,
                advice,
            ),
            custom(OBSERVER_KIND, false, advice),
            custom(
                OBSERVER_KIND,
                true,
                "Observer for compaction: Earlier work.",
            ),
            custom(OBSERVER_KIND, true, "Observer for memory: Earlier work."),
            custom(quip_store::TOOL_DIALOGUE_CONTINUE, false, advice),
            custom(crate::executor::EXTERNAL_REPLY, false, advice),
            NodePayload::AgentMail {
                items: Vec::new(),
                framing: Some(advice.into()),
                envelope: None,
            },
        ];
        assert_eq!(pending_text_reply(&project(path.clone())), None);
        path.insert(5, prompt("Check the year."));
        assert_eq!(
            pending_text_reply(&project(path)),
            Some((5, ReplySource::User))
        );
    }
}
