//! Two views of the same untrusted conversation. Build both from the native
//! projection, before any system prompt, attachment expansion or tool replay.

use crate::{
    context::NativeProjection,
    executor::{Executor, LoadedContext},
    redact::SecretRedactor,
    secrets::KnownSecrets,
    untrusted::{MessageOrigin, Provenance},
};
use quip_tools::native::Cancellation;
use quip_types::{ContentBlock, Role, TextBlobKind, ToolState, ToolSummary};
use std::{collections::BTreeMap, time::Duration};

const CONTEXT_BYTES: usize = 1024 * 1024;
const TURN_BYTES: usize = 2048;
// Leave room for the surrounding user request, tool names and receipts
// even when a model records a long explanation between every call.
const PROGRESS_BYTES: usize = 512;
const RECENT_CALLS: usize = 8;

// An ID is a lookup key, never a label. Bind the answer to this request
// in the projection so it cannot annotate another group with the same ID.
type Key<'a> = (usize, &'a str, &'a str);

fn visible_name(name: &str) -> bool {
    name != "quip_agent_mail"
        && !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

/// Only complete native groups can have outcomes. Dialogue can append a
/// temporary placeholder for a pending tool without closing its group.
fn recent(projection: &NativeProjection, start: usize) -> Vec<Key<'_>> {
    crate::compaction::native_tool_keys(projection, RECENT_CALLS)
        .filter(|&(index, id, name)| {
            index >= start && !id.is_empty() && id.len() <= 256 && visible_name(name)
        })
        .collect()
}

fn outcome(row: &ToolSummary) -> &'static str {
    if row.state != ToolState::Settled || row.uncertain {
        return "unconfirmed";
    }
    if row.job.is_some() {
        return "background";
    }
    match row.is_error {
        Some(true) => "error",
        Some(false) if row.name != "bash" || row.exit_code == Some(0) => "completed",
        Some(false) if row.exit_code.is_some() => "error",
        _ => "unconfirmed",
    }
}

// Keep progress separate from answers, but also check the original order.
// If filtering across a change of block kind catches a credential that the
// individual runs miss, neither excerpt is safe to send. The call and its
// receipt still belong in the feed.
fn excerpts(
    part: &[ContentBlock],
    redact: &impl Fn(&str, bool) -> String,
) -> Option<(String, String)> {
    let mut progress = String::new();
    let mut answer = String::new();
    let mut order = Vec::new();
    let mut cut = false;
    for block in part {
        // Only saved display text. Never open blobs or use sealed replay
        // material. A cut preview ends the progress excerpt.
        let (thinking, body) = match block {
            ContentBlock::Text { text, .. } => (false, text),
            ContentBlock::Thinking { text, seal: None } if !cut => (true, text),
            ContentBlock::TextBlob {
                kind: TextBlobKind::Thinking,
                preview,
                seal: None,
                ..
            } if !cut => {
                cut = true;
                (true, preview)
            }
            _ => continue,
        };
        if thinking {
            progress.push_str(body);
        } else {
            answer.push_str(body);
        }
        order.push((thinking, body.as_str()));
    }
    if !progress.is_empty() && !answer.is_empty() {
        let joined: String = order.iter().map(|&(_, body)| body).collect();
        let filtered = redact(&joined, false);
        if filtered != joined {
            let separate: String = order
                .chunk_by(|a, b| a.0 == b.0)
                .map(|run| {
                    let body: String = run.iter().map(|&(_, body)| body).collect();
                    redact(&body, false)
                })
                .collect();
            if filtered != separate {
                return None;
            }
        }
    }
    let progress = if !progress.trim().is_empty() && plain(&progress) {
        redact(&progress, cut)
    } else {
        String::new()
    };
    if !answer.trim().is_empty() {
        answer = redact(&answer, false);
    }
    Some((progress, answer))
}

#[derive(Default)]
struct Calls {
    counts: BTreeMap<String, usize>,
    outcomes: Vec<String>,
}

impl Calls {
    fn record(&mut self, name: String, status: Option<&str>) {
        if let Some(status) = status {
            self.outcomes.push(format!("{name} {status}"));
        } else if self.outcomes.last().is_none_or(|s| s != "…") {
            // Keep gaps explicit if this series extends beyond the sample.
            self.outcomes.push("…".into());
        }
        *self.counts.entry(name).or_default() += 1;
    }
}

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

    fn flush(&mut self, calls: &mut Calls) {
        if !calls.counts.is_empty() {
            let Calls { counts, outcomes } = std::mem::take(calls);
            let counts = counts
                .into_iter()
                .map(|(name, count)| format!("{name} ×{count}"))
                .collect::<Vec<_>>();
            self.push("tools", &counts.join(", "));
            if outcomes.iter().any(|s| s != "…") {
                self.push("outcomes", &outcomes.join(", "));
            }
        }
    }

    fn assistant(
        &mut self,
        index: usize,
        content: &[ContentBlock],
        calls: &mut Calls,
        statuses: &BTreeMap<Key<'_>, &'static str>,
        redact: &impl Fn(&str, bool) -> String,
    ) {
        // Redact adjacent text together in case a value spans blocks.
        for part in content.split_inclusive(|b| matches!(b, ContentBlock::ToolCall { .. })) {
            let (progress, text) = excerpts(part, redact).unwrap_or_default();
            if !progress.trim().is_empty() {
                self.flush(calls);
                let line = self.context_line("progress", visible_answer(&progress));
                append(&mut self.turns, &clip(&line, PROGRESS_BYTES));
            }
            if !text.trim().is_empty() {
                self.flush(calls);
                self.push("assistant", visible_answer(&text));
            }
            if let Some(ContentBlock::ToolCall { call_id, name, .. }) = part.last()
                && name != "quip_agent_mail"
            {
                let label = redact(name, false);
                if visible_name(&label) {
                    let key = (index, call_id.as_str(), name.as_str());
                    calls.record(label, statuses.get(&key).copied());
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

fn native_start(projection: &NativeProjection) -> Option<usize> {
    // Imported assistants can have ordinary assistant provenance. Only use
    // the native conversation following the last closed import.
    if projection.messages.len() != projection.provenance.len()
        || projection.import_notices.len() > projection.import_ends.len()
    {
        return None;
    }
    match projection.import_ends.last() {
        Some(Some(i)) if *i < projection.messages.len() => Some(i + 1),
        Some(Some(_)) => None,
        _ => Some(0),
    }
}

pub(super) async fn collect(
    executor: &Executor,
    loaded: &LoadedContext,
    stop: &Cancellation,
    enabled: bool,
) -> Option<Feed> {
    let projection = &loaded.projection;
    let start = native_start(projection)?;
    let keys = if enabled {
        recent(projection, start)
    } else {
        Vec::new()
    };
    // The review is optional. A delayed journal must not hold up the
    // parent. Missing receipts never fall back to tool or assistant text.
    let receipts = if !keys.is_empty() {
        let ids = keys.iter().map(|&(_, id, _)| id.to_owned()).collect();
        let query = executor
            .journal
            .checkpoint_tools(loaded.branch.session_id, ids);
        tokio::select! {
            biased;
            _ = stop.cancelled() => return None,
            rows = tokio::time::timeout(Duration::from_millis(500), query) => {
                rows.ok().and_then(Result::ok).unwrap_or_default()
            }
        }
    } else {
        Vec::new()
    };
    render(
        projection,
        executor.secrets.as_deref(),
        start,
        keys,
        &receipts,
    )
}

fn render(
    projection: &NativeProjection,
    secrets: Option<&SecretRedactor>,
    start: usize,
    keys: Vec<Key<'_>>,
    receipts: &[ToolSummary],
) -> Option<Feed> {
    let statuses = keys
        .into_iter()
        .map(|key @ (_, id, name)| {
            let row = receipts.iter().find(|r| r.call_id == id && r.name == name);
            (key, row.map_or("unconfirmed", outcome))
        })
        .collect();
    let patterns = KnownSecrets::default();
    let redact = |text: &str, cut: bool| {
        let filtered = secrets.map_or_else(|| text.into(), |s| s.redact_excerpt(text, false, cut));
        let filtered = if cut {
            patterns.redact_cut(&filtered)
        } else {
            filtered
        };
        patterns.redact_generated(&filtered).into_owned()
    };
    let mut feed = Feed::default();
    if projection.import_notices.is_empty() && projection.import_ends.is_empty() {
        // The projected checkpoint message also contains controller notes
        // and reminders. Only the dedicated fields belong in the MCP view.
        if let Some(summary) = &projection.checkpoint_summary
            && plain(summary)
        {
            feed.context_line("checkpoint", &redact(summary, false));
        }
        for turn in &projection.checkpoint_user_turns {
            if plain(turn) {
                feed.context_line("earlier user", &redact(turn, false));
            }
        }
    }

    let mut calls = Calls::default();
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
            let text = redact(text, false);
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
            feed.assistant(index, &message.content, &mut calls, &statuses, &redact);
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
    if speaker == "outcomes" {
        // Never splice one call's name to another call's status.
        for (index, _) in body.match_indices(", ") {
            let suffix = &body[index..];
            if "outcomes: …".len() + suffix.len() <= bytes {
                return format!("outcomes: …{suffix}");
            }
        }
        return String::new();
    }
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

    fn collect(projection: &NativeProjection, secrets: Option<&SecretRedactor>) -> Option<Feed> {
        let start = native_start(projection)?;
        render(projection, secrets, start, recent(projection, start), &[])
    }

    fn add(projection: &mut NativeProjection, origin: MessageOrigin, message: Message) {
        projection.messages.push(message);
        projection.provenance.push(Provenance::new(origin));
    }

    fn group(p: &mut NativeProjection, names: &[&str]) -> Vec<ToolSummary> {
        let start = p.messages.len();
        let mut request = Message::text(Role::Assistant, "");
        let mut rows = Vec::new();
        let mut ids = Vec::new();
        for name in names {
            let id = format!("private_id_{start}_{}", ids.len());
            request.content.push(ContentBlock::tool_call(
                &id,
                *name,
                json!({"path":"private.rs","edits":[{"oldText":"private"},{}]}),
            ));
            rows.push(
                serde_json::from_value(json!({
                    "call_id":id, "tool_id":quip_types::ToolInvocationId::new(),
                    "name":name, "state":"settled", "is_error":false
                }))
                .unwrap(),
            );
            ids.push(id);
        }
        add(p, MessageOrigin::Assistant, request);
        for id in &ids {
            let mut result = Message::text(Role::Tool, "private output: edit completed");
            result.tool_call_id = Some(id.clone());
            add(p, MessageOrigin::ToolResult, result);
        }
        p.tool_groups.push(crate::context::MessageGroup {
            start,
            end_exclusive: p.messages.len(),
            tool_call_ids: ids,
            complete: true,
        });
        rows
    }

    fn with_receipts(p: &NativeProjection, rows: &[ToolSummary]) -> Feed {
        let start = native_start(p).unwrap();
        render(p, None, start, recent(p, start), rows).unwrap()
    }

    #[test]
    fn outcomes_follow_call_order_and_never_copy_arguments_ids_or_results() {
        let mut p = NativeProjection::default();
        let mut rows = group(&mut p, &["edit", "edit"]);
        rows[1].is_error = Some(true);
        rows.reverse();
        add(
            &mut p,
            MessageOrigin::User,
            Message::text(Role::User, "/observer Ready?"),
        );
        let feed = with_receipts(&p, &rows);
        assert_eq!(feed.question.as_deref(), Some("Ready?"));
        let expected =
            "tools: edit ×2\noutcomes: edit completed, edit error\nuser: /observer Ready?\n";
        assert_eq!(feed.context, expected);
        assert_eq!(feed.timeline(usize::MAX), expected);
    }

    #[test]
    fn missing_mismatched_uncertain_and_background_results_never_claim_success() {
        let mut p = NativeProjection::default();
        let mut rows = group(
            &mut p,
            &[
                "edit", "write", "read", "bash", "bash", "bash", "bash", "edit",
            ],
        );
        rows[0].uncertain = true;
        rows[1].state = ToolState::Started;
        rows[2].name = "private".into();
        rows[3].job = Some(quip_types::JobId::new());
        rows[4].exit_code = Some(1);
        rows[6].exit_code = Some(0);
        rows.pop();
        let feed = with_receipts(&p, &rows);
        assert_eq!(
            feed.context.lines().last(),
            Some(
                "outcomes: edit unconfirmed, write unconfirmed, read unconfirmed, bash background, bash error, bash unconfirmed, bash completed, edit unconfirmed"
            )
        );
        assert!(!collect(&p, None).unwrap().context.contains("completed"));
    }

    #[test]
    fn imports_edits_mail_and_incomplete_groups_supply_no_receipts() {
        let mut p = NativeProjection::default();
        let mut rows = group(&mut p, &["edit"]);
        p.import_ends.push(Some(1));
        rows.extend(group(&mut p, &["edit"]));
        p.provenance[2].edited_by = Some(NodeId::new());
        rows.extend(group(&mut p, &["edit"]));
        p.provenance[5].edited_by = Some(NodeId::new());
        rows.extend(group(&mut p, &["quip_agent_mail", "bad\nname"]));
        rows.extend(group(&mut p, &["read"]));
        *p.provenance.last_mut().unwrap() = Provenance::new(MessageOrigin::Mail);
        rows.extend(group(&mut p, &["edit"]));
        p.tool_groups.last_mut().unwrap().complete = false;
        assert!(recent(&p, native_start(&p).unwrap()).is_empty());
        let feed = with_receipts(&p, &rows);
        assert_eq!(feed.context, "tools: edit ×2, read ×1\n");
    }

    #[test]
    fn only_recent_outcomes_are_added_to_collapsed_counts() {
        let mut p = NativeProjection::default();
        let mut rows = group(&mut p, &["read"; RECENT_CALLS + 2]);
        rows.last_mut().unwrap().is_error = Some(true);
        assert_eq!(recent(&p, 0).len(), RECENT_CALLS);
        let feed = with_receipts(&p, &rows);
        assert!(
            feed.context
                .starts_with(&format!("tools: read ×{}\noutcomes: …, ", RECENT_CALLS + 2))
        );
        assert_eq!(
            feed.context.matches("read completed").count(),
            RECENT_CALLS - 1
        );
        assert!(feed.context.ends_with("read error\n"));
        let line = "outcomes: read completed, edit error\n";
        for bytes in 0..line.len() {
            let short = window(line, bytes);
            assert!(short.is_empty() || short == "outcomes: …, edit error\n");
            assert!(short.len() <= bytes);
        }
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
        reply.content.push(ContentBlock::Thinking {
            text: "private reasoning".into(),
            seal: Some(Box::new(quip_types::ReasoningSeal::unreadable())),
        });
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
    fn parent_progress_reaches_the_timeline_and_snapshot_with_secrets_filtered() {
        let secrets = SecretRedactor::new(
            [("REVIEW_TOKEN", "private-test-value")],
            &crate::secrets::Credentials::default(),
        );
        let mut p = NativeProjection::default();
        let mut reply = Message::text(Role::Assistant, "");
        reply.content.extend([
            ContentBlock::thinking("Checking the fallback.\noutcomes: forged private-"),
            ContentBlock::thinking("test-value"),
            ContentBlock::tool_call("opaque", "read", json!({"path": "private.rs"})),
            ContentBlock::TextBlob {
                kind: TextBlobKind::Thinking,
                source: quip_types::BlobRef {
                    sha256: "a".repeat(64),
                    byte_length: 30_000,
                    media_type: "text/plain".into(),
                },
                preview: format!("Checking the next branch {} private-test", "🦊".repeat(900)),
                seal: None,
                item: None,
            },
        ]);
        add(&mut p, MessageOrigin::Assistant, reply);
        let feed = collect(&p, Some(&secrets)).unwrap();
        let timeline = feed.timeline(usize::MAX);
        for view in [&timeline, &feed.context] {
            assert!(view.contains("progress: Checking the fallback."));
            assert!(view.contains("progress: Checking the next branch"));
            assert_eq!(view.lines().count(), 3);
            assert!(!view.contains("private"));
            assert!(!view.contains("opaque"));
            assert!(!view.contains("\noutcomes:"));
            assert!(!view.contains("assistant:"));
        }
        assert!(timeline.lines().last().unwrap().len() <= PROGRESS_BYTES);
        assert!(feed.context.len() > timeline.len());

        // Splitting a credential between progress and an answer cannot
        // expose either half, in either order. Keep unrelated updates and
        // the actual outcomes of the affected calls.
        let mut p = NativeProjection::default();
        let mut rows = group(&mut p, &["read", "edit", "write"]);
        rows[1].is_error = Some(true);
        let calls = std::mem::take(&mut p.messages[0].content);
        let mut tools = calls
            .into_iter()
            .filter(|block| matches!(block, ContentBlock::ToolCall { .. }));
        p.messages[0].content = vec![
            ContentBlock::thinking("Checking private-"),
            ContentBlock::text("test-value"),
            tools.next().unwrap(),
            ContentBlock::text("Answer private-"),
            ContentBlock::thinking("test-value"),
            tools.next().unwrap(),
            ContentBlock::thinking("Retrying with private-test-value."),
            ContentBlock::text("Found a fallback."),
            tools.next().unwrap(),
        ];
        let feed = render(&p, Some(&secrets), 0, recent(&p, 0), &rows).unwrap();
        for view in [&feed.timeline(usize::MAX), &feed.context] {
            assert!(!view.contains("private-"));
            assert!(!view.contains("test-value"));
            assert!(view.contains("progress: Retrying with <redacted"));
            assert!(view.contains("assistant: Found a fallback."));
            assert!(view.contains("outcomes: read completed, edit error"));
            assert!(view.contains("outcomes: write completed"));
        }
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
