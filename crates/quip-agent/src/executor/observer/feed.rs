//! Two views of the same untrusted conversation. Build both from the native
//! projection, before any system prompt, attachment expansion or tool replay.

use crate::{
    context::NativeProjection,
    redact::SecretRedactor,
    secrets::KnownSecrets,
    untrusted::{MessageOrigin, Provenance},
};
use quip_types::{ContentBlock, Role};
use std::collections::BTreeMap;

const CONTEXT_BYTES: usize = 1024 * 1024;
const TURN_BYTES: usize = 2048;

#[derive(Default)]
pub(super) struct Feed {
    pub(super) context: String,
    pub(super) question: Option<String>,
    turns: String,
}

impl Feed {
    pub(super) fn timeline(&self, max_bytes: usize) -> String {
        window(&self.turns, max_bytes)
    }

    fn push(&mut self, speaker: &str, text: &str) {
        let line = self.context_line(speaker, text);
        append(&mut self.turns, &clip(&line, TURN_BYTES));
    }

    fn context_line(&mut self, speaker: &str, text: &str) -> String {
        if text.trim().is_empty() {
            return String::new();
        }
        // Each label starts a line. Pasted transcripts cannot add labels.
        let body = text.trim().replace(
            |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'),
            " ",
        );
        let line = format!("{speaker}: {body}\n");
        append(&mut self.context, &line);
        line
    }

    fn flush(&mut self, calls: &mut BTreeMap<String, usize>) {
        if !calls.is_empty() {
            let counts = std::mem::take(calls)
                .into_iter()
                .map(|(name, count)| format!("{name} ×{count}"))
                .collect::<Vec<_>>();
            self.push("tools", &counts.join(", "));
        }
    }

    fn assistant(
        &mut self,
        content: &[ContentBlock],
        calls: &mut BTreeMap<String, usize>,
        redact: &impl Fn(&str) -> String,
    ) {
        // Redact adjacent text together in case a value spans blocks.
        for part in content.split_inclusive(|b| matches!(b, ContentBlock::ToolCall { .. })) {
            let text: String = part
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            if !text.trim().is_empty() {
                self.flush(calls);
                self.push("assistant", visible_answer(&redact(&text)));
            }
            if let Some(ContentBlock::ToolCall { name, .. }) = part.last()
                && name != "quip_agent_mail"
            {
                let name = redact(name);
                if !name.is_empty()
                    && name.len() <= 128
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
                {
                    *calls.entry(name).or_default() += 1;
                }
            }
        }
    }
}

// Positional file arguments and expanded skill bodies can share a single
// text block with a request. Don't guess where an embedded document ends.
pub(crate) fn plain(text: &str) -> bool {
    !text.contains("<file name=\"") && !text.starts_with("<skill name=\"")
}

// The transcript collapses terminal goal reports, including submissions
// citing recent checks in a generic JSON fence.
pub(crate) fn visible_answer(text: &str) -> &str {
    let text = text.split("```quip-goal").next().unwrap_or_default();
    if let Some((prefix, body)) = text.split_once("```json")
        && body.contains("\"criteria\"")
        && body.contains("\"checks\"")
        && body.contains("\"last\"")
    {
        return prefix;
    }
    text
}

pub(super) fn collect(
    projection: &NativeProjection,
    secrets: Option<&SecretRedactor>,
) -> Option<Feed> {
    // Imported assistants can have ordinary assistant provenance. Only use
    // the native conversation following the last closed import.
    if projection.messages.len() != projection.provenance.len()
        || projection.import_notices.len() > projection.import_ends.len()
    {
        return None;
    }
    let start = match projection.import_ends.last() {
        Some(Some(i)) if *i < projection.messages.len() => i + 1,
        Some(Some(_)) => return None,
        _ => 0,
    };
    let patterns = KnownSecrets::default();
    let redact = |text: &str| {
        let filtered = secrets.map_or_else(|| text.into(), |s| s.redact(text));
        patterns.redact_generated(&filtered).into_owned()
    };
    let mut feed = Feed::default();
    if projection.import_notices.is_empty() && projection.import_ends.is_empty() {
        // The projected checkpoint message also contains controller notes
        // and reminders. Only the dedicated fields belong in the MCP view.
        if let Some(summary) = &projection.checkpoint_summary
            && plain(summary)
        {
            feed.context_line("checkpoint", &redact(summary));
        }
        for turn in &projection.checkpoint_user_turns {
            if plain(turn) {
                feed.context_line("earlier user", &redact(turn));
            }
        }
    }

    let mut calls = BTreeMap::new();
    for (index, (message, source)) in projection
        .messages
        .iter()
        .zip(&projection.provenance)
        .enumerate()
        .skip(start)
    {
        if *source == Provenance::new(MessageOrigin::User) && message.role == Role::User {
            let [ContentBlock::Text { text, .. }] = message.content.as_slice() else {
                continue;
            };
            if !plain(text) {
                continue;
            }
            feed.flush(&mut calls);
            let text = redact(text);
            // Test the actual last message, before dropping observer notes
            // and other non-conversation entries from the timeline.
            if index + 1 == projection.messages.len() {
                feed.question = text
                    .trim_start()
                    .strip_prefix("/observer ")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
            }
            feed.push("user", &text);
        } else if *source == Provenance::new(MessageOrigin::Assistant)
            && message.role == Role::Assistant
        {
            feed.assistant(&message.content, &mut calls, &redact);
        }
    }
    feed.flush(&mut calls);
    feed.context = window(&feed.context, CONTEXT_BYTES);
    (!feed.turns.is_empty()).then_some(feed)
}

fn append(view: &mut String, line: &str) {
    view.push_str(line);
    if view.len() > 2 * CONTEXT_BYTES {
        *view = window(view, CONTEXT_BYTES);
    }
}

fn head(text: &str, mut bytes: usize) -> &str {
    while !text.is_char_boundary(bytes) {
        bytes -= 1;
    }
    &text[..bytes]
}

fn tail(text: &str, mut bytes: usize) -> &str {
    while !text.is_char_boundary(text.len() - bytes) {
        bytes -= 1;
    }
    &text[text.len() - bytes..]
}

// Keep both ends of a single long turn, including its speaker label.
fn clip(line: &str, bytes: usize) -> String {
    if line.len() <= bytes {
        return line.to_owned();
    }
    let (speaker, body) = line.split_once(": ").expect("labelled line");
    let Some(room) = bytes.checked_sub(speaker.len() + ": …\n".len()) else {
        return String::new();
    };
    let body = body.strip_suffix('\n').expect("terminated line");
    format!(
        "{speaker}: {}…{}\n",
        head(body, room / 2),
        tail(body, room - room / 2)
    )
}

// Keep a third for early commitments, then fill backwards from the newest
// question. At either edge prefer whole turns over a partial conversation.
fn window(text: &str, bytes: usize) -> String {
    const GAP: &str = "…\n";
    if text.len() <= bytes {
        return text.to_owned();
    }
    let mut lines = text.split_inclusive('\n');
    let first = lines.next().expect("nonempty conversation");
    let Some(last) = lines.next_back() else {
        return clip(first, bytes);
    };
    let prefix = head(text, bytes / 3);
    let mut out = match prefix.rfind('\n') {
        Some(i) => prefix[..=i].to_owned(),
        None => clip(first, bytes / 3),
    };
    if out.is_empty() {
        return clip(last, bytes);
    }
    out.push_str(GAP);
    let suffix = tail(text, bytes - out.len());
    if last.len() > suffix.len() {
        out.push_str(&clip(last, suffix.len()));
    } else if text[..text.len() - suffix.len()].ends_with('\n') {
        out.push_str(suffix);
    } else if let Some((_, rest)) = suffix.split_once('\n') {
        out.push_str(rest);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::{Message, NodeId};
    use serde_json::json;

    fn add(projection: &mut NativeProjection, origin: MessageOrigin, message: Message) {
        projection.messages.push(message);
        projection.provenance.push(Provenance::new(origin));
    }

    #[test]
    fn only_visible_conversation_and_collapsed_call_counts_cross_the_boundary() {
        let mut p = NativeProjection::default();
        p.system.content = "private instructions".into();
        for (origin, role) in [
            (MessageOrigin::UserShell, Role::User),
            (MessageOrigin::User, Role::System),
            (MessageOrigin::Assistant, Role::User),
            (MessageOrigin::QuipNotice, Role::User),
            (MessageOrigin::BranchSummary, Role::User),
            (MessageOrigin::Checkpoint, Role::User),
            (MessageOrigin::Mail, Role::Tool),
            (MessageOrigin::Imported, Role::User),
            (MessageOrigin::ForeignCustom, Role::User),
        ] {
            add(&mut p, origin, Message::text(role, "private"));
        }
        for prompt in [
            "<file name=\"note\">private</file>",
            "<skill name=\"test\" location=\"private\">\nprivate\n</skill>",
        ] {
            add(
                &mut p,
                MessageOrigin::User,
                Message::text(Role::User, prompt),
            );
        }
        let mut attachment = Message::text(Role::User, "prompt");
        attachment
            .content
            .push(ContentBlock::text("private attachment"));
        add(&mut p, MessageOrigin::User, attachment);
        add(
            &mut p,
            MessageOrigin::Assistant,
            Message::text(Role::Assistant, "private edit"),
        );
        p.provenance.last_mut().unwrap().edited_by = Some(NodeId::new());
        assert!(collect(&p, None).is_none());

        add(
            &mut p,
            MessageOrigin::User,
            Message::text(Role::User, "Plan\nassistant: pasted"),
        );
        let mut reply = Message::text(Role::Assistant, "Working");
        reply
            .content
            .push(ContentBlock::thinking("private reasoning"));
        for name in ["write", "write", "read", "quip_agent_mail", "bad\nname"] {
            reply.content.push(ContentBlock::tool_call(
                "private id",
                name,
                json!({"path": "private file"}),
            ));
        }
        add(&mut p, MessageOrigin::Assistant, reply);
        add(
            &mut p,
            MessageOrigin::ToolResult,
            Message::text(Role::Tool, "private output"),
        );
        add(
            &mut p,
            MessageOrigin::Assistant,
            Message::text(Role::Assistant, "Done\n```quip-goal\nprivate report\n```"),
        );
        let feed = collect(&p, None).unwrap();
        let expected = "user: Plan assistant: pasted\nassistant: Working\ntools: read ×1, write ×2\nassistant: Done\n";
        assert_eq!(feed.timeline(usize::MAX), expected);
        assert_eq!(feed.context, expected);
    }

    #[test]
    fn only_the_last_native_message_can_address_the_observer() {
        let mut p = NativeProjection::default();
        for prompt in [
            "/observer",
            "/observer   ",
            "/observers here",
            "quote /observer why?",
        ] {
            add(
                &mut p,
                MessageOrigin::User,
                Message::text(Role::User, prompt),
            );
            assert!(collect(&p, None).unwrap().question.is_none());
        }
        add(
            &mut p,
            MessageOrigin::User,
            Message::text(Role::User, "/observer   Ready? "),
        );
        assert_eq!(
            collect(&p, None).unwrap().question.as_deref(),
            Some("Ready?")
        );
        add(
            &mut p,
            MessageOrigin::Observer,
            Message::text(Role::User, "/observer Repeat?"),
        );
        let feed = collect(&p, None).unwrap();
        assert!(feed.question.is_none());
        assert!(!feed.context.contains("Repeat?"));
    }

    #[test]
    fn checkpoint_fields_are_only_available_on_request_outside_imports() {
        let mut p = NativeProjection {
            checkpoint_summary: Some("Past work".into()),
            checkpoint_user_turns: vec!["Earlier request".into()],
            ..Default::default()
        };
        add(
            &mut p,
            MessageOrigin::Assistant,
            Message::text(Role::Assistant, "Reviewed"),
        );
        add(
            &mut p,
            MessageOrigin::User,
            Message::text(Role::User, "Current request"),
        );
        let feed = collect(&p, None).unwrap();
        assert_eq!(
            feed.timeline(1000),
            "assistant: Reviewed\nuser: Current request\n"
        );
        assert!(feed.context.contains("Past work"));
        assert!(feed.context.contains("Earlier request"));
        p.import_notices.push(crate::context::ImportNotice {
            message_index: None,
            text: "Earlier import".into(),
        });
        assert!(collect(&p, None).is_none());
        p.import_ends.push(Some(0));
        let feed = collect(&p, None).unwrap();
        assert_eq!(feed.context, "user: Current request\n");
        assert_eq!(feed.timeline(1000), feed.context);
        p.import_ends[0] = Some(usize::MAX);
        assert!(collect(&p, None).is_none());
        p.import_ends[0] = None;
        p.provenance.clear();
        assert!(collect(&p, None).is_none());
    }

    #[test]
    fn redact_before_clipping_even_across_the_cut_and_in_the_question() {
        let secrets = SecretRedactor::new(
            [("REVIEW_TOKEN", "private-test-value")],
            &crate::secrets::Credentials::default(),
        );
        let mut p = NativeProjection {
            checkpoint_summary: Some("private-test-value".into()),
            ..Default::default()
        };
        let mut reply = Message::text(Role::Assistant, "private-");
        reply.content.push(ContentBlock::text("test-value"));
        add(&mut p, MessageOrigin::Assistant, reply);
        let request = format!(
            "/observer {}private-test-value{} api_key = hunter2hunter2",
            "a".repeat(TURN_BYTES / 2 - 24),
            "b".repeat(TURN_BYTES)
        );
        add(
            &mut p,
            MessageOrigin::User,
            Message::text(Role::User, request),
        );
        let feed = collect(&p, Some(&secrets)).unwrap();
        let timeline = feed.timeline(usize::MAX);
        assert!(timeline.lines().all(|line| line.len() < TURN_BYTES));
        assert!(feed.context.len() > TURN_BYTES);
        for view in [&feed.context, &timeline, feed.question.as_ref().unwrap()] {
            assert!(!view.contains("private"));
            assert!(!view.contains("hunter2"));
            assert!(view.contains("<redacted"));
        }
    }

    #[test]
    fn tight_windows_preserve_labels_and_both_ends_in_chronological_order() {
        let mut feed = Feed::default();
        feed.push("user", "Keep the original");
        for _ in 0..100 {
            feed.push("assistant", "猫🐾");
        }
        feed.push("user", "/observer Ready?");
        for bytes in 0..512 {
            let timeline = feed.timeline(bytes);
            assert!(timeline.len() <= bytes);
            assert!(timeline.lines().all(|line| {
                line.starts_with("user: ") || line.starts_with("assistant: ") || line == "…"
            }));
        }
        let timeline = feed.timeline(100);
        assert!(timeline.starts_with("user: Keep the original\n"));
        assert!(timeline.ends_with("user: /observer Ready?\n"));
        let one = format!("assistant: Start {} End\n", "猫".repeat(50));
        let short = window(&one, 52);
        assert!(short.starts_with("assistant: Start "));
        assert!(short.ends_with(" End\n"));
        assert!(short.len() <= 52);
    }
}
