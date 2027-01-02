//! A completion report is a proposal for the goal controller. It can be
//! rejected, so the transcript never presents the report as a success.
use super::{
    Builder, ContentBlock, Kind, MAX_BLOCKS, MAX_SCAN_BYTES, TextBlobKind, Tone, Transcript,
};
use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag};
use quip_types::goal_report_label;

const FENCE: &str = "```quip-goal";
const JSON_FENCE: &str = "```json";

/// Only fold consecutive, terminal report fences. A marker inside a
/// Markdown example is part of that outer code block. While streaming,
/// withhold an unfinished report until we can validate its closing fence.
fn split<'a>(text: &'a str, partial: Option<&str>) -> Option<(&'a str, &'a str, String)> {
    if text.len() > MAX_SCAN_BYTES || !(text.contains(FENCE) || text.contains(JSON_FENCE)) {
        return None;
    }
    let mut start = None;
    let mut end = 0;
    let mut count = 0;
    let mut label = String::new();
    for (event, range) in Parser::new(text).into_offset_iter() {
        let Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(language))) = event else {
            continue;
        };
        if range.start > 0 && !text[..range.start].ends_with('\n') {
            continue;
        }
        let fence = match language.as_ref() {
            "quip-goal" => FENCE,
            "json" => JSON_FENCE,
            _ => continue,
        };
        let Some(content) = text[range.clone()].strip_prefix(fence) else {
            continue;
        };
        let content = content.trim_end();
        let candidate = if let Some(body) = content
            .strip_prefix('\n')
            .and_then(|body| body.strip_suffix("\n```"))
        {
            goal_report_label(body, fence == JSON_FENCE)
        } else if fence == FENCE
            && !content.contains("\n```")
            && (content.is_empty() || content.trim_start().starts_with('{'))
        {
            partial.map(str::to_owned)
        } else {
            None
        };
        let Some(candidate) = candidate else { continue };
        if start.is_none() || !text[end..range.start].trim().is_empty() {
            start = Some(range.start);
            count = 0;
        }
        end = range.end;
        count += 1;
        label = candidate;
    }
    let start = start?;
    if !text[end..].trim().is_empty() {
        return None;
    }
    if count > 1 {
        label = format!("Goal reports ({count})");
    }
    Some((&text[..start], text[start..].trim_end(), label))
}

impl Builder {
    pub(super) fn assistant_content(&mut self, blocks: &[ContentBlock], interrupted: bool) {
        if blocks.len() <= MAX_BLOCKS
            && !blocks
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolCall { .. }))
            && let Some((last, prefix)) = blocks.split_last()
        {
            let report = match last {
                ContentBlock::Text { text, .. } => split(text, None),
                ContentBlock::TextBlob {
                    preview,
                    source,
                    kind: TextBlobKind::Text,
                    ..
                } => {
                    let clipped = quip_types::clipped_goal_report(preview, source.byte_length);
                    split(preview, clipped.then_some("Goal report preview"))
                }
                _ => None,
            };
            if let Some((answer, raw, label)) = report {
                self.content(prefix, true, Tone::Default, interrupted);
                if !answer.trim().is_empty() {
                    self.section("", answer, Kind::Markdown, Tone::Default);
                }
                let reference = if let ContentBlock::TextBlob { source, .. } = last {
                    Some(format!(
                        "[Full saved text: {} bytes; blob {}]",
                        source.byte_length,
                        super::fragment(&source.sha256)
                    ))
                } else {
                    None
                };
                let reserved = reference.as_ref().map_or(0, |text| text.len().max(64));
                self.limited_section(
                    &label,
                    raw,
                    Kind::Disclosure,
                    Tone::Dim,
                    (
                        self.remaining().saturating_sub(reserved + label.len()),
                        self.scan_remaining.saturating_sub(reserved),
                    ),
                );
                if let Some(text) = reference {
                    self.section("", &text, Kind::Plain, Tone::Default);
                }
                return;
            }
        }
        self.content(blocks, true, Tone::Default, interrupted);
    }

    pub(super) fn streaming_text(&mut self, text: &str) {
        if let Some((answer, _, label)) = split(text, Some("Preparing goal report…")) {
            if !answer.trim().is_empty() {
                self.section("", answer, Kind::Markdown, Tone::Default);
            }
            self.section("", &label, Kind::Plain, Tone::Dim);
        } else {
            self.section("", text, Kind::Markdown, Tone::Default);
        }
    }
}

impl Transcript {
    /// A restart can leave just the live preview in a local notice.
    pub(crate) fn interrupted_preview(&mut self, text: &str) {
        if let Some((answer, _, _)) = split(text, Some("Preparing goal report…")) {
            self.add_notice(
                format!("{}\nGoal report interrupted", answer.trim_end()),
                false,
            );
        } else {
            self.add_notice(text.to_owned(), false);
        }
    }
}
