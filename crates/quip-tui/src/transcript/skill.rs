//! Pi 1.8.0's skill card (`components/skill-invocation-message.js`) and its
//! recognition of a `/skill:` command's block in a user message
//! (`interactive-mode.js`, `parseSkillBlock`). See ../PI-LICENSE for the
//! upstream MIT notice.

use super::{
    Builder, ContentBlock, Kind, MAX_BLOCKS, Rows, Section, TRUNCATED, TextBlobKind, fragment,
};
use ratatui::{
    style::{Color, Modifier, Style},
    text::Span,
};

/// Pi's `SkillInvocationMessageComponent`: a padded box in the custom
/// message colors. Collapsed, one line: a bold `[skill]` label, the name and
/// the expand hint. Expanded, the label on its own line, then the name in
/// bold and the content.
pub(super) fn skill_card(
    rows: &mut Rows,
    width: u16,
    section: &Section,
    markdown: bool,
    expanded: bool,
) {
    let style = rows.theme.custom;
    let label = rows.theme.custom_label;
    rows.blank(style);
    if !expanded {
        let spans = [
            Span::styled("[skill]", label.add_modifier(Modifier::BOLD)),
            Span::styled(" ", label),
            Span::raw(section.title.as_str()),
            Span::styled(" (ctrl+o to expand)", rows.theme.dim),
        ];
        rows.styled(&spans, width, style, true);
    } else {
        let spans = [Span::styled("[skill]", label.add_modifier(Modifier::BOLD))];
        rows.styled(&spans, width, style, true);
        if markdown {
            let text = format!("**{}**\n\n{}", section.title, section.body);
            rows.markdown(&text, width, style, false);
        } else {
            let bold = Style::new().add_modifier(Modifier::BOLD);
            rows.styled(
                &[Span::styled(section.title.as_str(), bold)],
                width,
                style,
                true,
            );
            rows.blank(style);
            rows.padded(&section.body, width, style, style, true);
        }
    }
    rows.blank(style);
}

impl Builder {
    /// A user message that a `/skill:` command expanded, as Pi recognizes it
    /// with `parseSkillBlock` on the message's joined text: a skill card from
    /// the block, then the arguments and any attachments as the user's
    /// message. A message too long to keep inline has only its preview, so a
    /// preview that opens with a block's first line gives the card its name
    /// and shows the preview, without splitting out the arguments. Returns
    /// false, adding nothing, for any other message.
    pub(super) fn skill_invocation(&mut self, blocks: &[ContentBlock]) -> bool {
        let mut texts = blocks.iter().filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        });
        let text = match (texts.next(), texts.next()) {
            (Some(text), None) => std::borrow::Cow::Borrowed(text),
            (Some(first), Some(second)) => {
                let mut joined = format!("{first}{second}");
                joined.extend(texts);
                std::borrow::Cow::Owned(joined)
            }
            (None, _) => return self.saved_skill_invocation(blocks),
        };
        let Some(block) = quip_types::skill_block::parse_skill_block(&text) else {
            return false;
        };
        let attachments = || {
            blocks
                .iter()
                .take(MAX_BLOCKS)
                .filter(|block| !matches!(block, ContentBlock::Text { .. }))
        };
        // The arguments and attachment lines keep room after a long skill,
        // in the preview and in the bytes the sanitizer may scan. The card's
        // truncation notice and the least room a section needs come first.
        let args = block.args.map_or(0, str::len);
        let attachments_count = attachments().count().min(8);
        let reserved = TRUNCATED.len() + 2 + 64 + args.min(4 * 1024) + attachments_count * 256;
        let scan_reserved = args.min(16 * 1024) + attachments_count * 512;
        self.skill_section(
            block.name,
            block.content,
            (
                self.remaining().saturating_sub(reserved),
                self.scan_remaining.saturating_sub(scan_reserved),
            ),
            None,
        );
        if let Some(args) = block.args {
            self.section("", args, Kind::Markdown, Color::Reset);
        }
        for block in attachments() {
            self.content(std::slice::from_ref(block), true, Color::Reset, false);
        }
        self.omitted |= blocks.len() > MAX_BLOCKS;
        true
    }

    /// The card for a message saved as a text blob whose preview starts with
    /// a skill block's first line.
    fn saved_skill_invocation(&mut self, blocks: &[ContentBlock]) -> bool {
        let Some((
            ContentBlock::TextBlob {
                source,
                preview,
                kind: TextBlobKind::Text,
            },
            rest,
        )) = blocks.split_first()
        else {
            return false;
        };
        let Some(header) = quip_types::skill_block::parse_skill_header(preview) else {
            return false;
        };
        let content = preview.split_once('\n').map_or("", |(_, content)| content);
        let reference = format!(
            "[Full saved text: {} bytes; blob {}]",
            source.byte_length,
            fragment(&source.sha256)
        );
        let attachments_count = rest.len().min(8);
        let reserved = reference.len() + 2 + 64 + attachments_count * 256;
        self.skill_section(
            header.name,
            content,
            (
                self.remaining().saturating_sub(reserved),
                self.scan_remaining.saturating_sub(attachments_count * 512),
            ),
            Some(&reference),
        );
        self.content(rest, true, Color::Reset, false);
        true
    }

    /// Add a skill card within `limits`, the bytes of content it keeps and
    /// the bytes the sanitizer may scan. The card ends with `saved`, the
    /// reference to a saved message's full text, or else, when the content
    /// was cut short, with the truncation notice, so neither follows the
    /// arguments.
    fn skill_section(
        &mut self,
        name: &str,
        content: &str,
        limits: (usize, usize),
        saved: Option<&str>,
    ) {
        let omitted = std::mem::take(&mut self.omitted);
        self.limited_section(
            &fragment(name),
            content,
            Kind::Skill { markdown: true },
            Color::Reset,
            limits,
        );
        let marker = saved.or(self.omitted.then(|| TRUNCATED.trim_start_matches('\n')));
        if let Some(marker) = marker
            && let Some(section) = self
                .sections
                .last_mut()
                .filter(|section| matches!(section.kind, Kind::Skill { .. }))
        {
            section.body.push_str("\n\n");
            section.body.push_str(marker);
            self.bytes += marker.len() + 2;
        }
        self.omitted = omitted;
    }
}

#[cfg(test)]
mod tests {
    use super::super::{MAX_NODE_BYTES, Transcript, TranscriptTheme};
    use quip_types::{
        BlobRef, BranchId, ContentBlock, ConversationNode, Message, NodeId, NodePayload, Role,
        SessionId, TextBlobKind,
    };
    use ratatui::{
        style::{Color, Modifier, Style},
        text::{Line, Span},
    };

    const BLOCK: &str = "<skill name=\"fixture\" location=\"/skills/fixture/SKILL.md\">\nReferences are relative to /skills/fixture.\n\nDo the *thing* now.\n</skill>";

    fn message(role: Role, content: Vec<ContentBlock>) -> ConversationNode {
        ConversationNode {
            id: NodeId::new(),
            session_id: SessionId::new(),
            branch_id: BranchId::new(),
            parent: None,
            payload: NodePayload::Message(Message {
                content,
                ..Message::text(role, "")
            }),
            created_at: 1,
        }
    }

    fn user(text: &str) -> ConversationNode {
        message(Role::User, vec![ContentBlock::text(text)])
    }

    fn theme() -> TranscriptTheme {
        TranscriptTheme {
            user: Style::new().bg(Color::Indexed(17)),
            custom: Style::new().bg(Color::Indexed(53)).fg(Color::Indexed(250)),
            custom_label: Style::new().fg(Color::Indexed(141)),
            dim: Style::new().fg(Color::Indexed(244)),
            ..TranscriptTheme::default()
        }
    }

    fn transcript(nodes: &[ConversationNode]) -> Transcript {
        let mut transcript = Transcript::new();
        transcript.set_theme(theme());
        transcript.replace(nodes);
        transcript
    }

    fn text(rows: &[Line<'_>]) -> Vec<String> {
        rows.iter()
            .map(|row| row.to_string().trim_end().to_owned())
            .collect()
    }

    #[test]
    fn a_skill_command_shows_pis_collapsed_card_and_its_arguments_as_a_user_message() {
        let mut transcript = transcript(&[user(&format!("{BLOCK}\n\n  hi there\n"))]);
        let rows = transcript.rows(60).to_vec();
        assert_eq!(
            text(&rows),
            [
                "",
                "",
                " [skill] fixture (ctrl+o to expand)",
                "",
                "",
                "",
                " hi there",
                "",
            ]
        );
        let theme = theme();
        for row in [1, 2, 3] {
            assert_eq!(rows[row].style, theme.custom, "row {row}");
        }
        assert_eq!(
            rows[2].spans,
            [
                Span::raw(" "),
                Span::styled("[skill]", theme.custom_label.add_modifier(Modifier::BOLD)),
                Span::styled(" ", theme.custom_label),
                Span::raw("fixture"),
                Span::styled(" (ctrl+o to expand)", theme.dim),
            ]
        );
        for row in [5, 6, 7] {
            assert_eq!(rows[row].style.bg, theme.user.bg, "row {row}");
        }
        // Pi marks the arguments' user message as a prompt, not the card.
        assert_eq!(transcript.prompt_rows(), [5]);
        assert_eq!(transcript.first_prompt(), Some("hi there"));
    }

    #[test]
    fn an_expanded_card_shows_the_label_then_the_bold_name_and_the_content_as_markdown() {
        let mut transcript = transcript(&[user(BLOCK)]);
        transcript.set_visibility(true, true);
        let rows = transcript.rows(60).to_vec();
        assert_eq!(
            text(&rows),
            [
                "",
                "",
                " [skill]",
                " fixture",
                "",
                " References are relative to /skills/fixture.",
                "",
                " Do the thing now.",
                "",
            ]
        );
        let theme = theme();
        assert_eq!(
            rows[2].spans[1],
            Span::styled("[skill]", theme.custom_label.add_modifier(Modifier::BOLD))
        );
        let name = rows[3]
            .spans
            .iter()
            .find(|span| span.content == "fixture")
            .unwrap();
        assert!(name.style.add_modifier.contains(Modifier::BOLD));
        let emphasis = rows[7]
            .spans
            .iter()
            .find(|span| span.content == "thing")
            .unwrap();
        assert!(emphasis.style.add_modifier.contains(Modifier::ITALIC));
        assert!(rows[1..].iter().all(|row| row.style.bg == theme.custom.bg));
        // Without arguments there is no user message and no prompt mark.
        assert!(transcript.prompt_rows().is_empty());
        assert_eq!(transcript.first_prompt(), None);
    }

    #[test]
    fn text_that_does_not_match_pis_block_stays_a_user_message() {
        for raw in [
            BLOCK.trim_end_matches("</skill>"),
            &format!("{BLOCK}\nafter"),
            &format!(" {BLOCK}"),
            "<skill name=\"\" location=\"x\">\nbody\n</skill>",
        ] {
            let mut transcript = transcript(&[user(raw)]);
            let rows = text(transcript.rows(200));
            assert!(!rows.iter().any(|row| row.contains("[skill]")), "{raw:?}");
            assert!(
                rows.iter()
                    .any(|row| row.contains("Do the") || row.contains("body"))
            );
            assert_eq!(transcript.prompt_rows(), [1]);
        }
    }

    #[test]
    fn joined_text_blocks_form_the_block_and_attachments_join_the_arguments() {
        let image = ContentBlock::Image {
            source: BlobRef {
                sha256: "a".repeat(64),
                byte_length: 42,
                media_type: "image/png".into(),
            },
        };
        let (start, end) = BLOCK.split_at(30);
        let mut transcript = transcript(&[message(
            Role::User,
            vec![
                ContentBlock::text(start),
                image.clone(),
                ContentBlock::text(format!("{end}\n\nlook")),
            ],
        )]);
        let rows = text(transcript.rows(120));
        assert_eq!(rows[2], " [skill] fixture (ctrl+o to expand)");
        assert_eq!(rows[6], " look");
        assert!(rows[7].starts_with(" [Image: image/png, 42 bytes, blob aaaa"));
        // An attachment alone still gets the user message.
        let mut transcript = transcript_with(vec![ContentBlock::text(BLOCK), image]);
        let rows = text(transcript.rows(120));
        assert!(rows[6].starts_with(" [Image: image/png"), "{rows:?}");
        assert_eq!(transcript.prompt_rows(), [5]);
    }

    fn transcript_with(content: Vec<ContentBlock>) -> Transcript {
        transcript(&[message(Role::User, content)])
    }

    #[test]
    fn a_long_skill_keeps_its_arguments_and_cuts_its_content_inside_the_card() {
        let body = "word ".repeat(40 * 1024);
        let raw = format!(
            "<skill name=\"big\" location=\"/skills/big/SKILL.md\">\n{body}\n</skill>\n\nthe arguments"
        );
        let mut transcript = transcript(&[user(&raw)]);
        assert!(transcript.entries[0].bytes <= MAX_NODE_BYTES);
        let rows = text(transcript.rows(80));
        assert_eq!(rows[2], " [skill] big (ctrl+o to expand)");
        assert_eq!(rows[6], " the arguments");
        transcript.set_visibility(true, true);
        let rows = text(transcript.rows(80));
        let notice = rows
            .iter()
            .position(|row| {
                row.contains("[Preview truncated; full content remains in saved history.]")
            })
            .unwrap();
        let arguments = rows.iter().position(|row| row == " the arguments").unwrap();
        assert!(notice < arguments);
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("Preview truncated"))
                .count(),
            1
        );
    }

    #[test]
    fn a_saved_message_whose_preview_opens_a_block_shows_the_card_from_its_first_line() {
        let preview = format!("{BLOCK}\n\nhi");
        let mut transcript = transcript_with(vec![ContentBlock::TextBlob {
            source: BlobRef {
                sha256: "b".repeat(64),
                byte_length: 300_000,
                media_type: "text/plain".into(),
            },
            preview,
            kind: TextBlobKind::Text,
        }]);
        let rows = text(transcript.rows(100));
        assert_eq!(rows, ["", "", " [skill] fixture (ctrl+o to expand)", ""]);
        transcript.set_visibility(true, true);
        let rows = text(transcript.rows(120));
        assert_eq!(rows[2], " [skill]");
        assert_eq!(rows[3], " fixture");
        assert_eq!(rows[5], " References are relative to /skills/fixture.");
        assert!(
            rows.iter()
                .any(|row| row.contains("[Full saved text: 300000 bytes; blob bbbb")),
            "{rows:?}"
        );
        assert!(!rows.iter().any(|row| row.contains("Preview truncated")));
        // The arguments stay in the preview, which is cut where it was saved.
        assert!(rows.contains(&" hi".to_owned()));
        assert!(transcript.prompt_rows().is_empty());
        // A preview that does not open with a block stays a user message.
        let mut transcript = transcript_with(vec![ContentBlock::TextBlob {
            source: BlobRef {
                sha256: "b".repeat(64),
                byte_length: 300_000,
                media_type: "text/plain".into(),
            },
            preview: "plain long text".into(),
            kind: TextBlobKind::Text,
        }]);
        let rows = text(transcript.rows(100));
        assert!(rows.contains(&" plain long text".to_owned()));
        assert!(!rows.iter().any(|row| row.contains("[skill]")));
    }

    #[test]
    fn a_loaded_skill_uses_the_same_card_colors() {
        let mut transcript = transcript(&[message(
            Role::Assistant,
            vec![ContentBlock::Skill {
                name: "fix-slop".into(),
                source_path: "/skills/fix_slop/SKILL.md".into(),
                source: BlobRef {
                    sha256: "c".repeat(64),
                    byte_length: 120,
                    media_type: "text/markdown".into(),
                },
            }],
        )]);
        let theme = theme();
        let rows = transcript.rows(80).to_vec();
        assert_eq!(text(&rows)[2], " [skill] fix-slop (ctrl+o to expand)");
        assert_eq!(
            rows[2].spans[1..],
            [
                Span::styled("[skill]", theme.custom_label.add_modifier(Modifier::BOLD)),
                Span::styled(" ", theme.custom_label),
                Span::raw("fix-slop"),
                Span::styled(" (ctrl+o to expand)", theme.dim),
            ]
        );
        transcript.set_visibility(true, true);
        let rows = transcript.rows(120).to_vec();
        assert_eq!(
            text(&rows),
            [
                "",
                "",
                " [skill]",
                " fix-slop",
                "",
                // A path is not Markdown, so its underscores stay.
                " Source: /skills/fix_slop/SKILL.md",
                &format!(" [Saved body: 120 bytes; blob {}]", "c".repeat(64)),
                "",
            ]
        );
        assert!(rows[3].spans[1].style.add_modifier.contains(Modifier::BOLD));
    }
}
