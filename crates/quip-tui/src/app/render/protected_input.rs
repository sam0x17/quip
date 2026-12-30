//! Only the input owner's public state and the draft's live ranges and syntax
//! reach this view. The mask, line count and cursor never follow the value.

use super::{App, DocumentView, Screen, Surface, render_rows, rule};
use crate::app::protected::Recovery;
use crate::terminal::input::{Feedback, Syntax};
use ratatui::{
    Frame,
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use std::ops::Range;

impl App {
    pub(in crate::app) fn approval_visible(&self, width: u16, height: u16) -> bool {
        self.fullscreen
            && self.protected.focused
            && !self.terminal_unfocused
            && self
                .protected
                .review()
                .is_some_and(|rows| Self::approval_fits(rows, width, height))
    }

    pub(in crate::app) fn approval_fits(rows: &[String], width: u16, height: u16) -> bool {
        !rows.is_empty()
            && rows.len() <= usize::from(height)
            && rows.iter().all(|line| {
                line.len() < usize::from(width)
                    && line.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
            })
    }

    /// Approval owns the whole screen. In particular no transcript rows,
    /// inline images, floating dialogs or selection styles can cover it.
    pub(super) fn draw_approval(&mut self, frame: &mut Frame) {
        let area = frame.area();
        self.history_cells = Default::default();
        self.composer_pointer = Default::default();
        self.view = Default::default();
        frame.render_widget(ratatui::widgets::Clear, area);
        if !self.approval_visible(area.width, area.height) {
            return;
        }
        if let Some(rows) = self.protected.review() {
            Self::paint_approval(frame, rows);
        }
    }

    pub(in crate::app) fn paint_approval(frame: &mut Frame, rows: &[String]) {
        let area = frame.area();
        for (index, row) in rows.iter().enumerate() {
            let style = if index == 0 {
                Style::new().fg(Color::Red).add_modifier(Modifier::BOLD)
            } else {
                Style::reset()
            };
            frame
                .buffer_mut()
                .set_string(area.x, area.y + index as u16, row, style);
        }
    }

    pub(super) fn protected_surface(
        &mut self,
        width: u16,
        height: u16,
        feedback: Feedback,
    ) -> Surface {
        self.composer_pointer = Default::default();
        self.view.notice_start = None;
        self.view.removal_start = None;
        self.view.restart_start = None;
        self.view.reduction_start = None;
        let standalone = self.dock_only();
        self.view.editor_keys = !standalone
            && self.screen == Screen::Chat
            && !self.dialog_open()
            && self.search.is_none()
            && self.focus.is_none()
            && self.agent_panel.focus.is_none();
        let (document, prompts) = if standalone {
            self.view.sources = DocumentView::default();
            (DocumentView::default(), Vec::new())
        } else {
            self.document_view(width)
        };

        // Use all columns for the cue before sacrificing the mask or the
        // dismissal key to padding. Regular mode reserves one terminal row.
        let columns = self.editor_columns(width);
        let mut line = cue(feedback, self.protected.recovery, usize::from(width));
        if line.width() <= usize::from(columns.content) {
            line = columns.indent(line);
        }
        let rows = height.saturating_sub(u16::from(!self.fullscreen));
        let mut dock = Vec::new();
        if rows >= 3 {
            dock.push(rule(width, feedback.border()));
        }
        dock.push(line);
        if rows >= 3 {
            dock.push(rule(width, feedback.border()));
        }
        if rows >= 5 && !standalone {
            dock.extend(self.footer(width));
        }
        Surface {
            document,
            prompts,
            dock,
            cursor: None,
        }
    }

    // An incoming dialog or a transient overlay must never cover the
    // dismissal cue, accept a click or clear the suspended draft selection.
    pub(super) fn draw_protected(&mut self, frame: &mut Frame) {
        let area = frame.area();
        let surface = self.surface(area.width, area.height);
        let height = area.height.saturating_sub(surface.dock.len() as u16);
        let rows = surface.document.len();
        self.scroll.layout(rows, usize::from(height));
        let top = self.scroll.top();
        self.visible_document(frame, &surface.document, usize::from(height), top, false);
        self.view.area = Default::default();
        self.view.jump_button = None;
        self.view.shown = top.min(rows)..(top + usize::from(height)).min(rows);
        self.view.document = surface.document;
        self.view.prompts = surface.prompts;
        render_rows(frame, area, height, surface.dock);
        self.place_images(frame.buffer_mut(), (area.width, area.height), Some(area));
    }
}

fn cue(feedback: Feedback, recovery: Recovery, width: usize) -> Line<'static> {
    if !feedback.blocked() {
        return feedback.line(width);
    }
    if recovery == Recovery::Draining {
        let message = "Discarding pending secret input";
        return Line::styled(&message[..width.min(message.len())], feedback.border());
    }
    let unavailable = recovery == Recovery::Unavailable;
    let text = [
        if unavailable {
            "Secret input discarded  Review unavailable  Ctrl+G"
        } else {
            "Secret input discarded  Press Ctrl+G to continue"
        },
        if unavailable {
            "Secrets unavailable  Ctrl+G"
        } else {
            "Secret input discarded  Ctrl+G"
        },
        "Discarded  Ctrl+G",
        "Ctrl+G",
        "^G",
        "!",
    ]
    .into_iter()
    .find(|text| text.len() <= width)
    .unwrap_or_default();
    Line::styled(text, feedback.border())
}

/// Keep the label itself intact for selection, wrapping and review. Place
/// the masks in the existing rule, in draft order. If they cannot all fit,
/// show the one nearest the caret and its position in that order.
pub(super) fn sealed_rule(
    width: u16,
    border: Style,
    cursor: usize,
    marks: &[(Range<usize>, Syntax)],
) -> Line<'static> {
    let Some((index, (_, syntax))) = marks.iter().enumerate().min_by_key(|(_, (span, _))| {
        span.start.saturating_sub(cursor) + cursor.saturating_sub(span.end)
    }) else {
        return rule(width, border);
    };
    let style = Style::new().fg(Color::Red).add_modifier(Modifier::BOLD);
    let mut caption = String::from("Sealed");
    for (_, kind) in marks {
        caption.push_str("  ");
        caption.push_str(&kind.masked());
    }
    // Four leading strokes and a space on either side of the caption.
    let room = usize::from(width).saturating_sub(6);
    if caption.len() > room {
        let count = marks.len();
        let position = format!("{}/{count}", index + 1);
        let name = match syntax {
            Syntax::Command => "Command",
            Syntax::Inline => "Inline",
            Syntax::Fence => "Fence",
        };
        caption = [
            format!("{position} {}", syntax.masked()),
            format!("{position} {name}"),
            name.to_owned(),
        ]
        .into_iter()
        .find(|s| s.len() <= room)
        .unwrap_or_default();
    }
    if caption.is_empty() {
        return rule(width, style);
    }
    let tail = "─".repeat(room - caption.len());
    Line::from(vec![
        Span::styled("──── ", border),
        Span::styled(caption, style),
        Span::styled(format!(" {tail}"), border),
    ])
}

/// The editor maps each rendered fragment back to the original grapheme.
/// Intersect that map with the sorted bindings, including partial rows of
/// wrapped references. Copied or restored text has no binding.
pub(super) fn highlight(
    text: String,
    source: &[(usize, Range<usize>)],
    references: &[(Range<usize>, Syntax)],
) -> Line<'static> {
    let style = Style::new().fg(Color::Red).add_modifier(Modifier::BOLD);
    let mut spans = Vec::new();
    let mut next = 0;
    for (reference, _) in references {
        let start = source.partition_point(|(byte, _)| *byte < reference.start);
        let end = source.partition_point(|(byte, _)| *byte < reference.end);
        if start >= end {
            continue;
        }
        let from = source[start].1.start;
        let to = source[end - 1].1.end;
        if from > next {
            spans.push(Span::raw(text[next..from].to_owned()));
        }
        spans.push(Span::styled(text[from..to].to_owned(), style));
        next = to;
    }
    if spans.is_empty() {
        return Line::raw(text);
    }
    if next < text.len() {
        spans.push(Span::raw(text[next..].to_owned()));
    }
    Line::from(spans)
}

#[test]
fn masked_syntax_stays_in_the_rule_and_follows_the_caret_when_space_is_tight() {
    let marks = [
        (1..10, Syntax::Command),
        (10..19, Syntax::Inline),
        (22..31, Syntax::Fence),
    ];
    let style = Style::default();
    for width in 0..=100 {
        assert_eq!(sealed_rule(width, style, 0, &[]), rule(width, style));
        for (cursor, number, mask) in [
            (0, 1, "/secret ******"),
            (19, 2, "secret`******`"),
            (31, 3, "secret```******```"),
        ] {
            let line = sealed_rule(width, style, cursor, &marks);
            assert_eq!(line.width(), usize::from(width));
            if width == 32 {
                assert!(line.to_string().contains(&format!("{number}/3 {mask}")));
            }
            if width == 100 {
                assert!(
                    line.to_string()
                        .contains("Sealed  /secret ******  secret`******`  secret```******```")
                );
            }
            if width >= 32 {
                assert!(
                    line.spans.iter().any(
                        |span| span.content.contains(mask) && span.style.fg == Some(Color::Red)
                    )
                );
            }
        }
    }
}

#[test]
fn paste_cue_fits_both_layouts_and_preserves_the_suspended_selection() {
    let mut app = crate::app::tests::attached();
    app.editor.set_text("draft").unwrap();
    app.editor.select(1, 4);
    for fullscreen in [false, true] {
        app.fullscreen = fullscreen;
        for width in [32, 100] {
            for feedback in [
                Feedback::Paste,
                Feedback::Capturing(Syntax::Command),
                Feedback::Capturing(Syntax::Inline),
                Feedback::Capturing(Syntax::Fence),
            ] {
                let surface = app.protected_surface(width, 16, feedback);
                assert!(surface.cursor.is_none());
                assert_eq!(surface.dock[0].style.fg, Some(Color::Red));
                assert_eq!(surface.dock[2].style.fg, Some(Color::Red));
                let cue = &surface.dock[1];
                assert!(cue.width() <= usize::from(width));
                assert!(cue.to_string().contains("******"));
                assert!(
                    cue.spans
                        .iter()
                        .any(|span| span.content.starts_with("Secret")
                            && span.style.fg == Some(Color::Red))
                );
                assert_eq!(app.editor.selection(), Some(1..4));
            }
        }
    }
}

#[test]
fn discard_keeps_the_dismissal_key_visible() {
    for width in 0..=80 {
        let draining = cue(Feedback::Blocked, Recovery::Draining, width);
        assert!(draining.width() <= width);
        assert!(!draining.to_string().contains("Ctrl+G"));
        for state in [Recovery::Dismiss, Recovery::Unavailable] {
            let line = cue(Feedback::Blocked, state, width);
            assert!(line.width() <= width);
            assert_eq!(line.style.fg, Some(Color::Red));
            if width >= 6 {
                assert!(line.to_string().contains("Ctrl+G"));
            } else if width >= 2 {
                assert_eq!(line.to_string(), "^G");
            }
        }
    }
}

#[test]
fn typing_after_a_large_plain_paste_skips_the_fragment_map() {
    let mut app = crate::app::tests::attached();
    let line = format!("{}\n", "x".repeat(63));
    let size = 1 << 20;
    app.editor.insert(&line.repeat(size / line.len())).unwrap();
    app.editor.type_character('z').unwrap();
    let columns = app.editor_columns(109);
    let plain = app.draft_view(columns, 12);
    assert_eq!(plain.source.capacity(), 0);
    assert!(plain.selected.is_empty());
    assert_eq!(plain.cursor, (1, 11));
    let mapped = app
        .editor
        .display_with_source(columns.layout, 12, columns.cursor_column());
    assert_eq!(mapped.lines, plain.lines);
    assert_eq!(mapped.cursor, plain.cursor);
    assert_eq!(
        mapped.source.iter().map(Vec::len).sum::<usize>(),
        11 * 63 + 1
    );
    assert_eq!(mapped.source[11], [(size, 0..1)]);
}

#[test]
fn only_live_fragments_are_marked_after_tabs_wide_text_and_wrapping() {
    use crate::editor::Editor;

    let label = "{{SECRET_ID=1}}";
    let prefix = format!("{label} 🌱\t");
    let draft = format!("{prefix}{label} {label}");
    let live = prefix.len()..prefix.len() + label.len();
    let mut editor = Editor::new();
    editor.set_text(&draft).unwrap();
    for width in [1, 4, 7, 80] {
        let view = editor.display_with_source(width, 80, false);
        let mut marked = String::new();
        for (text, source) in view.lines.into_iter().zip(view.source) {
            let line = highlight(text.clone(), &source, &[(live.clone(), Syntax::Inline)]);
            assert_eq!(line.to_string(), text);
            for span in line.spans {
                if span.style.fg == Some(Color::Red) {
                    marked.push_str(&span.content);
                }
            }
        }
        assert_eq!(marked, label);
    }
}
