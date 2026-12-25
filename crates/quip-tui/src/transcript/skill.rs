//! The skill card and the recognition of a `/skill:` command's block in a user
//! message, after the reference agent 1.8.0's
//! (`components/skill-invocation-message.js`, and `parseSkillBlock` in
//! `interactive-mode.js`). The upstream MIT notice is the license file in
//! this crate's `src` directory.

use super::{
    Builder, ContentBlock, Item, Kind, MAX_BLOCKS, Rows, Section, TRUNCATED, TextBlobKind, Tone,
    fragment, sanitize,
};
use ratatui::{style::Modifier, text::Span};

/// What a skill card shows besides its title and body.
#[derive(Debug)]
pub(super) struct SkillCard {
    /// The body is a `/skill:` command's content, drawn as Markdown, rather
    /// than a `load_skill` result's metadata, drawn as plain lines.
    markdown: bool,
    /// The reference to a saved message's full text, or the truncation
    /// notice, drawn after the content. It stays out of the Markdown, where
    /// a code fence the cut left open would take it in.
    note: Option<String>,
    /// For a `/skill:` command's card, the start of the message's text as
    /// the chat's picker row gives it, which names an unnamed chat.
    prompt: Option<String>,
}

impl SkillCard {
    /// The card for a `load_skill` result.
    pub(super) fn loaded() -> Self {
        Self {
            markdown: false,
            note: None,
            prompt: None,
        }
    }

    /// The start of a `/skill:` command's message text, as the chat's picker
    /// row gives it.
    pub(super) fn prompt(&self) -> Option<&str> {
        self.prompt.as_deref()
    }
}

/// The start of a message's text as the store gives a picker row's first
/// prompt (`Store::session_card`): each text part or saved preview followed
/// by a space, up to 512 characters, trimmed. Sanitized like the
/// transcript's other text.
fn picker_prompt(blocks: &[ContentBlock]) -> String {
    let text: String = blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            ContentBlock::TextBlob { preview, .. } => Some(preview.as_str()),
            _ => None,
        })
        .flat_map(|text| text.chars().chain(std::iter::once(' ')))
        .take(512)
        .collect();
    let mut scan = text.len();
    sanitize(text.trim(), text.len(), &mut scan).0
}

/// The reference agent's `SkillInvocationMessageComponent`: a padded box with
/// the custom message background. Collapsed, one line: the bold `[skill]`
/// label, the name and the expand hint. Expanded, the label on its own line,
/// then the name in bold and the content. The name and the content take
/// `customMessageText` from the theme rather than from the card's rows, so they
/// keep it where `custom` holds only the background. A click on the card
/// toggles `item`, as on the reference agent's.
pub(super) fn skill_card(
    rows: &mut Rows,
    width: u16,
    section: &Section,
    card: &SkillCard,
    item: Item,
    expanded: bool,
) {
    let style = rows.theme.custom;
    let text = style.patch(rows.theme.custom_text);
    let label = rows.theme.custom_label;
    rows.blank(style);
    let start = rows.pushed;
    if !expanded {
        let spans = [
            Span::styled("[skill]", label),
            // The reference agent's bold ends before the space after the label.
            Span::styled(" ", label.remove_modifier(Modifier::BOLD)),
            Span::styled(section.title.as_str(), text),
            Span::styled(
                rows.hints
                    .instruction(crate::keymap::Action::AppToolsExpand, "expand"),
                rows.theme.dim,
            ),
        ];
        rows.styled(&spans, width, style, true);
    } else {
        rows.styled(&[Span::styled("[skill]", label)], width, style, true);
        if card.markdown {
            let markdown = format!("**{}**\n\n{}", section.title, section.body);
            rows.markdown(&markdown, width, text, false);
        } else {
            let bold = text.add_modifier(Modifier::BOLD);
            rows.styled(
                &[Span::styled(section.title.as_str(), bold)],
                width,
                style,
                true,
            );
            rows.blank(style);
            rows.padded(&section.body, width, text, style, true);
        }
        if let Some(note) = &card.note {
            rows.blank(style);
            rows.padded(note, width, text, style, true);
        }
    }
    rows.region(start..rows.pushed, true, item, expanded);
    rows.blank(style);
}

impl Builder {
    /// A user message that a `/skill:` command expanded, as the reference agent
    /// recognizes it with `parseSkillBlock` on the message's joined text: a
    /// skill card from the block, then the arguments and any attachments as the
    /// user's message. A message too long to keep inline has only its preview,
    /// so a preview that opens with a block's first line gives the card its
    /// name and shows the preview, without splitting out the arguments. Returns
    /// false, adding nothing, for any other message.
    pub(super) fn skill_invocation(&mut self, blocks: &[ContentBlock]) -> bool {
        let mut texts = blocks.iter().filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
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
            picker_prompt(blocks),
        );
        if let Some(args) = block.args {
            self.section("", args, Kind::Markdown, Tone::Default);
        }
        for block in attachments() {
            self.content(std::slice::from_ref(block), true, Tone::Default, false);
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
                ..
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
            picker_prompt(blocks),
        );
        self.content(rest, true, Tone::Default, false);
        true
    }

    /// Add a skill card within `limits`, the bytes of content it keeps and
    /// the bytes the sanitizer may scan. The card's note is `saved`, the
    /// reference to a saved message's full text, or else, when the content
    /// was cut short, the truncation notice, so neither follows the
    /// arguments. The card keeps `prompt` to name the chat, in bytes taken
    /// from its content.
    fn skill_section(
        &mut self,
        name: &str,
        content: &str,
        limits: (usize, usize),
        saved: Option<&str>,
        prompt: String,
    ) {
        let omitted = std::mem::take(&mut self.omitted);
        let sections = self.sections.len();
        let prompt_bytes = prompt.len();
        let card = SkillCard {
            markdown: true,
            note: None,
            prompt: Some(prompt),
        };
        self.limited_section(
            &fragment(name),
            content,
            Kind::Skill(card),
            Tone::Default,
            (limits.0.saturating_sub(prompt_bytes), limits.1),
        );
        let added = self.sections.len() > sections;
        if added
            && let Some(Section {
                kind: Kind::Skill(card),
                ..
            }) = self.sections.last_mut()
        {
            self.bytes += prompt_bytes;
            let note = saved.or(self.omitted.then(|| TRUNCATED.trim_start_matches('\n')));
            if let Some(note) = note {
                card.note = Some(note.to_owned());
                self.bytes += note.len();
            }
        }
        // A card with no room at all leaves the entry's truncation notice.
        self.omitted = omitted || !added;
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
            step_ms: None,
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

    /// A theme whose `custom` holds only the card's background, so the card
    /// must take `customMessageText` from `custom_text`.
    fn theme() -> TranscriptTheme {
        TranscriptTheme {
            user: Style::new().bg(Color::Indexed(17)),
            custom: Style::new().bg(Color::Indexed(53)),
            custom_text: Style::new().fg(Color::Indexed(250)),
            custom_label: Style::new()
                .fg(Color::Indexed(141))
                .add_modifier(Modifier::BOLD),
            dim: Style::new().fg(Color::Indexed(244)),
            ..TranscriptTheme::default()
        }
    }

    fn transcript(nodes: &[ConversationNode]) -> Transcript {
        transcript_themed(nodes, theme())
    }

    fn transcript_themed(nodes: &[ConversationNode], theme: TranscriptTheme) -> Transcript {
        let mut transcript = Transcript::new();
        transcript.set_theme(theme);
        transcript.replace(nodes);
        transcript
    }

    fn text(rows: &[Line<'_>]) -> Vec<String> {
        rows.iter()
            .map(|row| row.to_string().trim_end().to_owned())
            .collect()
    }

    /// What a reader sees of each span, as skill_pty.py compares it: a
    /// glyph's foreground, background, bold and italic, and only the
    /// background of blank cells.
    type Visible = (String, Option<Color>, Option<Color>, bool, bool);

    fn visible(rows: &[Line<'_>]) -> Vec<Vec<Visible>> {
        rows.iter()
            .map(|row| {
                row.spans
                    .iter()
                    .map(|span| {
                        let style = row.style.patch(span.style);
                        let glyphs = !span.content.trim().is_empty();
                        let modifier = |modifier| glyphs && style.add_modifier.contains(modifier);
                        (
                            span.content.to_string(),
                            style.fg.filter(|_| glyphs),
                            style.bg,
                            modifier(Modifier::BOLD),
                            modifier(Modifier::ITALIC),
                        )
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn a_skill_command_shows_a_collapsed_card_and_its_arguments_as_a_user_message() {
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
                Span::styled("[skill]", theme.custom_label),
                Span::styled(" ", theme.custom_label.remove_modifier(Modifier::BOLD)),
                Span::styled("fixture", theme.custom.patch(theme.custom_text)),
                Span::styled(" (ctrl+o to expand)", theme.dim),
            ]
        );
        for row in [5, 6, 7] {
            assert_eq!(rows[row].style.bg, theme.user.bg, "row {row}");
        }
        // The reference agent marks the arguments' user message as a prompt,
        // not the card.
        assert_eq!(transcript.prompt_rows(), [5]);
        // The chat goes by the message's text, as its picker row does.
        assert_eq!(
            transcript.first_prompt(),
            Some(format!("{BLOCK}\n\n  hi there").as_str())
        );
    }

    #[test]
    fn only_user_arguments_share_padding_with_the_following_message() {
        let mut with_args = transcript(&[user(&format!("{BLOCK}\n\nFirst")), user("Second")]);
        let rows = with_args.rows(60);
        assert_eq!(text(rows)[6..], [" First", "", " Second", ""]);
        assert_eq!(rows[7].style, crate::palette::role("text"));
        assert_eq!(with_args.prompt_rows(), [5, 7]);

        let mut bare = transcript(&[user(BLOCK), user("Second")]);
        let rows = bare.rows(60);
        assert_eq!(rows[3].style, theme().custom);
        assert_eq!(text(rows)[4..], ["", "", " Second", ""]);
        assert_eq!(bare.prompt_rows(), [5]);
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
            Span::styled("[skill]", theme.custom_label)
        );
        let text_color = Some(Color::Indexed(250));
        let visible = visible(&rows);
        let span = |row: usize, content: &str| {
            visible[row]
                .iter()
                .find(|span| span.0 == content)
                .cloned()
                .unwrap()
        };
        let card = theme.custom.bg;
        assert_eq!(
            span(3, "fixture"),
            ("fixture".into(), text_color, card, true, false)
        );
        assert_eq!(
            span(7, "thing"),
            ("thing".into(), text_color, card, false, true)
        );
        // Every glyph of the content is in customMessageText.
        for row in [5, 7] {
            for span in &visible[row] {
                if !span.0.trim().is_empty() {
                    assert_eq!((span.1, span.2), (text_color, card), "{span:?}");
                }
            }
        }
        assert!(rows[1..].iter().all(|row| row.style.bg == theme.custom.bg));
        // Without arguments there is no user message and no prompt mark.
        assert!(transcript.prompt_rows().is_empty());
        assert_eq!(transcript.first_prompt(), Some(BLOCK));
    }

    #[test]
    fn a_skill_commands_chat_goes_by_the_text_its_picker_row_gives() {
        // The store's picker row: each text part or saved preview followed
        // by a space, up to 512 characters, trimmed.
        let image = ContentBlock::Image {
            source: BlobRef {
                sha256: "a".repeat(64),
                byte_length: 42,
                media_type: "image/png".into(),
            },
        };
        let (start, end) = BLOCK.split_at(30);
        let transcript = transcript_with(vec![
            ContentBlock::text(start),
            image,
            ContentBlock::text(format!("{end}\n\nlook\u{1b}[31m")),
        ]);
        assert_eq!(
            transcript.first_prompt(),
            Some(format!("{start} {end}\n\nlook").as_str())
        );
        // A saved message goes by its preview, cut at 512 characters.
        let preview = format!("{BLOCK}\n\n{}", "é".repeat(600));
        let transcript = transcript_with(vec![ContentBlock::TextBlob {
            source: BlobRef {
                sha256: "b".repeat(64),
                byte_length: 300_000,
                media_type: "text/plain".into(),
            },
            preview: preview.clone(),
            kind: TextBlobKind::Text,
            item: None,
            seal: None,
        }]);
        let expected: String = preview.chars().take(512).collect();
        assert_eq!(transcript.first_prompt(), Some(expected.as_str()));
    }

    #[test]
    fn text_that_does_not_match_the_block_stays_a_user_message() {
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
            assert_eq!(transcript.prompt_rows(), [0]);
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
            item: None,
            seal: None,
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
            item: None,
            seal: None,
        }]);
        let rows = text(transcript.rows(100));
        assert!(rows.contains(&" plain long text".to_owned()));
        assert!(!rows.iter().any(|row| row.contains("[skill]")));
    }

    #[test]
    fn a_saved_text_reference_or_truncation_notice_stays_out_of_a_code_block_left_open() {
        let saved = |preview: &str| {
            transcript_with(vec![ContentBlock::TextBlob {
                source: BlobRef {
                    sha256: "e".repeat(64),
                    byte_length: 300_000,
                    media_type: "text/plain".into(),
                },
                preview: preview.into(),
                kind: TextBlobKind::Text,
                item: None,
                seal: None,
            }])
        };
        // A preview that ends inside a code block.
        let mut open = saved(
            "<skill name=\"f\" location=\"/skills/f/SKILL.md\">\nintro\n\n```\ncode never closed",
        );
        open.set_visibility(true, true);
        let rows = text(open.rows(120));
        assert_eq!(
            rows[rows.len() - 6..],
            [
                " ```".to_owned(),
                "   code never closed".to_owned(),
                " ```".to_owned(),
                String::new(),
                format!(" [Full saved text: 300000 bytes; blob {}]", "e".repeat(64)),
                String::new(),
            ]
        );
        // An inline skill cut inside a code block.
        let code = "let x = 1;\n".repeat(4 * 1024);
        let raw = format!(
            "<skill name=\"big\" location=\"/skills/big/SKILL.md\">\nintro\n\n```\n{code}```\n</skill>\n\nargs"
        );
        let mut cut = transcript(&[user(&raw)]);
        cut.set_visibility(true, true);
        let rows = text(cut.rows(120));
        let notice = rows
            .iter()
            .position(|row| row == " [Preview truncated; full content remains in saved history.]")
            .unwrap();
        assert_eq!(rows[notice - 2..notice], [" ```", ""]);
        assert_eq!(rows[notice + 1..], ["", "", "", " args", ""]);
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
                Span::styled("[skill]", theme.custom_label),
                Span::styled(" ", theme.custom_label.remove_modifier(Modifier::BOLD)),
                Span::styled("fix-slop", theme.custom.patch(theme.custom_text)),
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
        let text_color = Some(Color::Indexed(250));
        let visible = visible(&rows);
        assert_eq!(
            visible[3][1],
            ("fix-slop".into(), text_color, theme.custom.bg, true, false)
        );
        assert_eq!(visible[5][1].1, text_color);
    }

    #[test]
    fn the_card_looks_the_same_whether_custom_carries_the_text_color_or_only_the_background() {
        // The application's theme on this branch patches customMessageText
        // into `custom`; themes-keybindings keeps only the background there.
        let background = theme();
        let both = TranscriptTheme {
            custom: background.custom.patch(background.custom_text),
            ..background
        };
        let nodes = [
            user(&format!("{BLOCK}\n\nhi")),
            message(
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
            ),
        ];
        for expanded in [false, true] {
            let [first, second] = [background, both].map(|theme| {
                let mut transcript = transcript_themed(&nodes, theme);
                transcript.set_visibility(true, expanded);
                visible(transcript.rows(80))
            });
            assert_eq!(first, second, "expanded: {expanded}");
        }
    }
}
